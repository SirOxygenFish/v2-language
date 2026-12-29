//! Compiled blocks: the build bridge (INTERNALS ch. 15).
//!
//! `@c`, `@cpp`, `@rust`, `@zig` and `@go` blocks: a definition block is built into a native library, cached under `~/.v2/cache/build`, loaded and its exports called through
//! `ffi/call`; a block without `@export` is built into a program and run (15.5). The pipeline is
//! 15.1's: body, signatures (no toolchain), generation, the cache, and only on a miss the
//! toolchain and the build; then load and bind, or run.

pub mod c;
pub mod cache;
#[allow(unsafe_code)] // The boundary to the C runtime: each calls the other, with pointers.
pub mod carried;
pub mod go;
mod lz4;
pub mod packed;
pub mod packlist;
pub mod program;
pub mod runs;
mod typed;
pub mod unicode;
pub mod rust;
pub mod shims;
pub mod trial;
pub mod zig;

use std::collections::HashMap;
use std::ffi::{c_char, c_void, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::engines::units::Export;
use crate::ffi::call::{Compiled, NativeFn};
use crate::ffi::types::Sig;
use crate::runtime::error::{flow, ErrorValue, Exec, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::value::{Callable, DictMap, Value};
use crate::syntax::ast::{EngineBlock, UnitId};
use crate::syntax::lexer::names_text;
use crate::syntax::span::{absolute_clean, Span};

/// The most of a compiler's output a BuildError keeps in `data.output` (15.7).
const MAX_OUTPUT: usize = 64 * 1024;

/// The most diagnostics an uncaught BuildError prints (2.4).
const MAX_PRINTED: usize = 20;

/// This run's builds (15.1, 15.6).
#[derive(Default)]
pub struct State {
    /// Steps 1-4 per unit, failures included: a program in a loop builds once, and a failed
    /// build is raised again without building again.
    memo: HashMap<UnitId, Result<Rc<Artifact>, Rc<ErrorValue>>>,
    /// How many units of this run had each key (without its `ordinal`): two identical blocks
    /// never share a library (15.6).
    ordinals: HashMap<String, u32>,
    /// Each unit's own ordinal, kept when a damaged library is rebuilt (15.8).
    unit_ordinals: HashMap<UnitId, u32>,
    /// What `@export *` left out of each block, and why (15.2).
    pub skipped: HashMap<UnitId, Vec<(String, String)>>,
    /// Loaded libraries' units, by the token their host API carries (15.8).
    units: Vec<CompiledUnit>,
    /// The run's Go library, once a Go block with `@export` needed it (15.4).
    go: Option<Rc<GoGroup>>,
    /// They go into a program of `v2 build`, which may be moved.
    pub moves: bool,
}

/// One export of a block (15.2): its name, lowered signature, the `@export` item (or `*`) that
/// named it, and the body line of its definition.
type ExportRow = (Rc<str>, Sig, Span, u32);

/// A built (or cached) library or program.
pub struct Artifact {
    path: PathBuf,
    entry: PathBuf,
    /// From `~/.v2/cache`, so a damaged one is evicted and rebuilt once (15.8).
    cached: bool,
    /// Built by this run.
    fresh: bool,
    library: bool,
    /// Each export's name, signature and the body line of its definition.
    exports: Vec<(Rc<str>, Sig, u32)>,
}

/// One compiler diagnostic (15.7): mapped to a `.v2` position, or kept verbatim (a system
/// header's, a linker's), with no position.
struct Diagnostic {
    span: Option<Span>,
    severity: String,
    message: String,
}

/// A line of compiler output that isn't about the block itself but is a diagnostic all the same: its severity and the line, kept
/// verbatim (15.7). Another file's (`/usr/include/x.h:3:1: error: …`) or a linker's (`/usr/bin/ld: cannot find -lfoo`); of a name
/// missing in the block's own object file, only `undefined reference to 'sqrt'`.
fn other_diagnostic(line: &str) -> Option<(&'static str, &str)> {
    if line.starts_with(char::is_whitespace) {
        return None;
    }
    let line = line.trim_end();
    if let Some(i) = line.find("undefined reference to") {
        let own = ["unit.c:(", "unit.cpp:(", "v2block.", "cgo-gcc-prolog:"].iter().any(|f| line[..i].contains(f));
        return Some(("error", if own { &line[i..] } else { line }));
    }
    // (GNU as writes `x.s: Fatal error: can't write 64 bytes to section .text of x.o: 'No space left on device'`.)
    for (needle, severity) in [(": fatal error: ", "fatal error"), (": Fatal error: ", "fatal error"), (": error: ", "error"), (": warning: ", "warning"), (": note: ", "note")] {
        if line.contains(needle) {
            return Some((severity, line));
        }
    }
    // What GNU ld says itself, but for the lines that come before a reason (`/usr/bin/ld: unit.o: in function `f':`).
    let ld = line.split_once(": ").is_some_and(|(program, _)| Path::new(program).file_name().is_some_and(|p| p == "ld" || p == "ld.bfd"));
    let reason = ld && !line.ends_with(':') && !["skipping incompatible", "NOTE: ", "DWARF error"].iter().any(|m| line.contains(m));
    (reason || line.contains("multiple definition of")).then_some(("error", line))
}

/// A link that failed: rustc's or go's word for it with the linker's first error for its exit status, then its other lines. Among
/// `lines`, what they print of it, is the whole command line, which is left out.
fn link_failed<'a>(message: &str, lines: impl Iterator<Item = &'a str>) -> Vec<(Place, String, String)> {
    let mut said: Vec<(&str, &str)> = lines.filter_map(other_diagnostic).collect();
    let mut message = message.to_string();
    if let Some(i) = said.iter().position(|(severity, _)| severity.ends_with("error")) {
        message = format!("{}: {}", message.split_once(": exit status").map_or(&*message, |(failed, _)| failed), said.remove(i).1);
    }
    let others = said.into_iter().map(|(_, line)| (Place::Other, "note".to_string(), line.to_string()));
    std::iter::once((Place::Other, "error".to_string(), message)).chain(others).collect()
}

/// A byte column of a body line (gcc and clang count bytes under `#line`) as a character column.
fn char_col(line: &str, byte_col: u32) -> u32 {
    line[..line.floor_char_boundary((byte_col as usize).saturating_sub(1))].chars().count() as u32 + 1
}

/// A compiled block's language.
#[derive(Clone, Copy, PartialEq)]
enum Lang {
    C,
    Cpp,
    Rust,
    Zig,
    Go,
}

impl Lang {
    fn of(tag: &str) -> Lang {
        match tag {
            "rust" => Lang::Rust,
            "cpp" => Lang::Cpp,
            "zig" => Lang::Zig,
            "go" => Lang::Go,
            _ => Lang::C,
        }
    }

    /// The functions that a block's text defines (15.3); `unlike`: `c::definitions`', and `f()WHY` for one that `*` leaves out.
    fn definitions(self, body: &str, unlike: &[String]) -> Vec<c::Def> {
        let mut defs = match self {
            Lang::C => c::definitions(body, crate::ffi::cdecl::Dialect::C, unlike),
            Lang::Cpp => c::definitions(body, crate::ffi::cdecl::Dialect::Cpp, unlike),
            Lang::Rust => rust::definitions(body),
            Lang::Zig => zig::definitions(body),
            Lang::Go => go::definitions(body),
        };
        for d in &mut defs {
            let why = unlike.iter().find_map(|u| u.strip_prefix(&*d.name)?.strip_prefix("()")).filter(|why| !why.is_empty());
            d.unsupported = why.map(String::from).or(d.unsupported.take());
        }
        defs
    }

    /// C and C++, which share the scan (15.3), `#line` and gcc/clang (15.7).
    fn c_family(self) -> bool {
        matches!(self, Lang::C | Lang::Cpp)
    }
}

/// Where a compiler's diagnostic points (15.7).
enum Place {
    /// A body line (1-based) and its character column.
    Body(u32, Option<u32>),
    /// A line of the generated part (1-based), for the export it belongs to.
    Gen(u32),
    /// Anything else: kept verbatim.
    Other,
}

/// rustc's `--error-format=json` lines (15.7): `level`, `message`, the primary span's line and
/// column (characters), placed in the generated source; an error in another file, its place in the message, at the body line that
/// `names` it.
fn rustc_diagnostics(output: &str, gen: &shims::Generated, body_lines: u32, names: impl Fn(&str) -> Option<u32>) -> Vec<(Place, String, String)> {
    let mut out = Vec::new();
    for line in output.lines() {
        let Ok(j) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        // A rustc before 1.70 (the oldest V2 takes is 1.56) gives no `$message_type`: a diagnostic
        // is then the object with a message, a level and spans.
        let is_diagnostic = match j.get("$message_type") {
            Some(t) => t.as_str() == Some("diagnostic"),
            None => j.get("message").is_some_and(|m| m.is_string()) && j.get("level").is_some() && j.get("spans").is_some(),
        };
        if !is_diagnostic {
            continue;
        }
        let severity = match j.get("level").and_then(|l| l.as_str()).unwrap_or("error") {
            "help" => "note",
            "failure-note" => continue,
            l if l.starts_with("error") => "error",
            l => l,
        }
        .to_string();
        let mut message = j.get("message").and_then(|m| m.as_str()).unwrap_or_default().to_string();
        // rustc's closing summaries repeat what came before.
        if ["aborting due to", "Some errors have detailed explanations", "For more information about"].iter().any(|p| message.starts_with(p)) {
            continue;
        }
        let primary = j.get("spans").and_then(|s| s.as_array()).and_then(|s| s.iter().find(|x| x.get("is_primary").and_then(|p| p.as_bool()) == Some(true)));
        let at = |s: &serde_json::Value| Some((s.get("file_name")?.as_str()?.to_string(), s.get("line_start")?.as_u64()? as u32, s.get("column_start")?.as_u64()? as u32));
        // An error inside another file's macro: where the block uses it.
        let span = std::iter::successors(primary, |s| s.pointer("/expansion/span")).filter_map(at).find(|(file, ..)| file == gen.file);
        // (But for the standard library's macros, whose files aren't the user's, or not even here.)
        let elsewhere = primary.and_then(at).filter(|(file, ..)| file != gen.file && !["/rustc/", "/rustlib/src/"].iter().any(|std| file.contains(std)));
        let place = match span {
            Some((_, n, col)) => {
                let col = Some(col);
                if gen.gen_line > 0 && n >= gen.gen_line {
                    Place::Gen(n - gen.gen_line + 1)
                } else if n >= gen.body_line && n - gen.body_line < body_lines {
                    Place::Body(n - gen.body_line + 1, col)
                } else if gen.gen_line == 0 && body_lines > 0 {
                    // A wrapped program's own `fn main() {` or closing `}` (an unclosed bracket in
                    // the body): the body's first or last line.
                    Place::Body(if n < gen.body_line { 1 } else { body_lines }, None)
                } else {
                    Place::Other
                }
            }
            None => elsewhere.as_ref().and_then(|(file, ..)| names(file)).map_or(Place::Other, |n| Place::Body(n, None)),
        };
        let children = || j.get("children").and_then(|c| c.as_array()).into_iter().flatten();
        let text = |c: &serde_json::Value| c.get("message").and_then(|m| m.as_str()).unwrap_or_default().to_string();
        // What the message leaves out: which types don't match, a name's `use` or its spelling.
        if let Some(label) = primary.and_then(|s| s.get("label")).and_then(|l| l.as_str()).filter(|l| l.starts_with("expected ") && !message.contains(l)) {
            message = format!("{message}: {label}");
        }
        for c in children().filter(|c| ["similar name", "importing"].iter().any(|w| text(c).contains(w))).take(1) {
            if let Some(new) = c.pointer("/spans/0/suggested_replacement").and_then(|r| r.as_str()) {
                message = format!("{message} — {}: {}", text(c), new.trim());
            }
        }
        if let Some((file, n, col)) = &elsewhere {
            message = format!("{file}:{n}:{col}: {message}");
        }
        // A linker's failure carries its reason in a note.
        if message.starts_with("linking with ") {
            let notes: Vec<String> = children().map(text).collect();
            out.extend(link_failed(&message, notes.iter().flat_map(|t| t.lines()).map(|l| l.trim().trim_start_matches("= note: ").trim())));
            continue;
        }
        out.push((place, severity, message));
    }
    out
}

/// gcc's and clang's lines (15.7), placed: `__v2_body` and `__v2_gen` lines, columns made
/// characters; an error in another file, its own place in the message, at the block's line that led there: the `#include`, or the
/// use of a template, a macro or an inline function. Notes in other files and the linker's lines are kept verbatim.
fn gcc_diagnostics(output: &str, gen: &shims::Generated, body: &str) -> Vec<(Place, String, String)> {
    // A line and column of the body or (`true`) of the generated part.
    type At = (bool, u32, Option<u32>);
    let ours = |(file, n, col, _): (&str, u32, Option<u32>, &str)| -> Option<At> { matches!(file, "__v2_body" | "__v2_gen").then_some((file == "__v2_gen", n, col)) };
    let place = |(gen, n, col): At| {
        let text = body.lines().nth((n as usize).saturating_sub(1)).unwrap_or_default();
        if gen { Place::Gen(n) } else { Place::Body(n, col.map(|c| char_col(text, c))) }
    };
    let lines: Vec<&str> = output.lines().collect();
    let mut out = Vec::new();
    // The body's line that brought in each file so far; the files of the chain being read, and that line for them.
    let mut included: HashMap<&str, u32> = HashMap::new();
    let (mut chain, mut root) = (Vec::new(), None);
    // The last use that a compiler named: it doesn't name it again for the next error there.
    let mut used: Option<At> = None;
    for (i, &line) in lines.iter().enumerate() {
        // gcc's chain goes from the file outwards, as far as it hasn't said it before; clang's from the body.
        let link = |l: &'_ str| l.starts_with("In file included from ") || l.starts_with("                 from ");
        if let Some((file, n, ..)) = line.split_once("from ").filter(|_| link(line)).and_then(|(_, at)| gcc_place(at)) {
            if i == 0 || !link(lines[i - 1]) {
                (chain, root) = (Vec::new(), None);
            }
            root = if file == "__v2_body" { Some(n) } else { root.or_else(|| included.get(file).copied()) };
            chain.push(file);
            if let Some(n) = root {
                included.extend(chain.drain(..).map(|f| (f, n)));
            }
            continue;
        }
        // An inline function's error: the first is its call.
        if let Some(at) = line.trim_start().strip_prefix("inlined from ").and_then(|l| gcc_place(l.rsplit_once(" at ")?.1)) {
            used = used.or(ours(at));
        }
        if line.starts_with(char::is_whitespace) {
            continue;
        }
        let Some((at, (severity, message))) = gcc_place(line).and_then(|at| Some((at, gcc_severity(at.3)?))) else {
            match gcc_place(line) {
                // `__v2_body:4:33:   required from here`
                Some(at) if at.3.starts_with("   ") => used = ours(at).or(used),
                // `a.h: In instantiation of 'int f(T) [with T = P]':`, `In function 'open',`: another place than before.
                _ if line.starts_with("In ") || line.contains(": In ") || line.contains(": At ") => used = None,
                // (A name that is missing in two places is missing once.)
                _ => {
                    if let Some((severity, message)) = other_diagnostic(line).filter(|(_, new)| !out.iter().any(|(_, _, m)| m == new)) {
                        out.push((Place::Other, severity.to_string(), message.to_string()));
                    }
                }
            }
            continue;
        };
        let own = ours(at);
        if let Some(n) = root.take().filter(|_| own.is_none()) {
            included.insert(at.0, n);
        }
        let mut led = own;
        if severity != "note" {
            // In the notes right after it: clang's uses of a template (from the inmost on), gcc's of a default argument or a macro.
            let (mut templates, mut macros) = (None, None);
            for l in lines[i + 1..].iter().filter(|l| !l.starts_with(char::is_whitespace)) {
                let Some((at, ("note", text))) = gcc_place(l).and_then(|at| Some((at, gcc_severity(at.3)?))) else { break };
                // (`while substituting deduced template arguments into function template 'get'`.)
                let starts = ["while ", "during ", "  when instantiating default argument "];
                if text.ends_with("requested here") || text.ends_with("required here") || starts.iter().any(|s| text.starts_with(s)) {
                    templates = Some(ours(at).or(templates.flatten()));
                } else if text.starts_with("in expansion of macro ") {
                    macros = ours(at).or(macros);
                } else if !text.starts_with("expanded from macro ") && !text.starts_with("(skipping ") {
                    break;
                }
            }
            used = templates.unwrap_or(used);
            led = match own {
                // One of V2's own templates: the wrapper that uses it.
                Some((true, n, _)) if gen.shim_at(n).is_none() => used.or(own),
                Some(_) => own,
                // (A file that came in after the last use has the error at its own `#include`.)
                None => macros.or(templates.flatten()).or(included.get(at.0).map(|&n| (false, n, None)).max(used)),
            };
        }
        let message = match (own, led) {
            (Some(_), _) => message.to_string(),
            (None, Some(_)) => format!("{} {message}", &line[..line.len() - at.3.len()]),
            (None, None) => line.trim_end().to_string(),
        };
        out.push((led.map_or(Place::Other, place), severity.to_string(), message));
    }
    out
}

/// zig's lines (15.7): `unit.zig:L:C: error: …` and `note: …`, placed (a body line, the generated
/// part's, or a wrapped program's own `pub fn main() !void {` and `}` as the body's first and last
/// line); the excerpt and caret after each are left out; another file's error at the first line of the unit that led there, its
/// own place in the message; other files' notes and the linker's `error:` lines kept verbatim.
fn zig_diagnostics(output: &str, gen: &shims::Generated, body: &str) -> Vec<(Place, String, String)> {
    let body_lines = body.lines().count() as u32;
    let place = |n: u32, col: Option<u32>| {
        if gen.gen_line > 0 && n >= gen.gen_line {
            Place::Gen(n - gen.gen_line + 1)
        } else if n >= gen.body_line && n - gen.body_line < body_lines {
            let k = n - gen.body_line + 1;
            let text = body.lines().nth(k as usize - 1).unwrap_or_default();
            Place::Body(k, col.map(|c| char_col(text, c)))
        } else if body_lines > 0 {
            // A wrapped program's own `pub fn main() !void {` or `}`.
            Place::Body(if n < gen.body_line { 1 } else { body_lines }, None)
        } else {
            Place::Other
        }
    };
    let mut out: Vec<(Place, String, String)> = Vec::new();
    let used = format!(" {}", gen.file);
    for line in output.lines() {
        // `    show: unit.zig:3:20`, in the trace after an error and its notes, from the inmost use outwards; the linker's
        // `    note: referenced by unit.zig:2`, which may go on with ` (/whole/path/unit.zig:2)`.
        let trace = line.split(" (").next().filter(|l| l.starts_with(' ')).and_then(gcc_place).filter(|(file, .., rest)| file.ends_with(&used) && rest.is_empty());
        // After `other.zig:1:1: error: unable to load "other.zig": FileNotFound`.
        let imported = gcc_place(line).filter(|(file, .., rest)| *file == gen.file && *rest == " note: file imported here");
        if let Some((_, n, col, _)) = trace.or(imported) {
            if let Some(error) = out.iter_mut().rfind(|(_, severity, _)| severity == "error").filter(|(at, ..)| matches!(at, Place::Other)) {
                *error = (place(n, col), "error".into(), error.2.replacen(": error: ", ": ", 1));
            }
            continue;
        }
        match gcc_place(line) {
            Some((file, n, col, rest)) if file == gen.file => {
                if let Some((severity, message)) = gcc_severity(rest).filter(|(severity, _)| matches!(*severity, "error" | "note")) {
                    out.push((place(n, col), severity.to_string(), message.to_string()));
                }
            }
            _ if line.starts_with("error: ") => out.push((Place::Other, "error".to_string(), line["error: ".len()..].trim_end().to_string())),
            _ => out.extend(other_diagnostic(line).map(|(severity, message)| (Place::Other, severity.to_string(), message.to_string()))),
        }
    }
    out
}

/// go's lines (15.7) for one program, or one block of the run's library seen through
/// `go_view`: `__v2_body:L:C: message` (a body line, byte column; Go counts the body from line 2,
/// 15.4), `v2.go:L:C: message` (the generated part); in a program, cgo's gcc lines for the
/// preamble (`main.go:L:C:`, its lines counted as the body's); an indented line goes on with the
/// one before it, but gcc's excerpt and caret lines; `# pkg` headers and cgo's own headers are
/// left out.
fn go_diagnostics(output: &str, body: &str, program: bool) -> Vec<(Place, String, String)> {
    let mut out: Vec<(Place, String, String)> = Vec::new();
    let at = |rest: &str| -> Option<(u32, u32, String)> {
        let (n, rest) = rest.split_once(':')?;
        let (c, rest) = rest.split_once(':')?;
        Some((n.parse().ok()?, c.parse().ok()?, rest.strip_prefix(' ')?.to_string()))
    };
    let mut lines = output.lines();
    // The preamble's `#include`, once cgo's gcc speaks of a header that it brought in.
    let mut header = None;
    while let Some(line) = lines.next() {
        // A header, or go fetching a module: not a diagnostic.
        let noise = ["go: downloading ", "go: finding ", "go: found ", "go: added ", "go: upgraded "].iter().any(|p| line.starts_with(p)) || matches!(line.trim(), "cgo:" | "gcc errors for preamble:" | "compilation terminated.");
        // (`./main.go: In function 'f':`, gcc's.)
        if line.starts_with('#') || line.trim().is_empty() || noise || (line.contains(": In function ") || line.contains(": At top level")) && line.ends_with(':') {
            continue;
        }
        if line.starts_with("In file included from ") || line.starts_with("                 from ") {
            header = line.rsplit_once(".go:").and_then(|(_, n)| n.trim_end_matches(':').parse::<u32>().ok()).or(header);
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            // `have (int)`, `want (string)`; not a position (`other declaration of f`), which
            // would name V2's generated files, nor gcc's excerpt (`  2 | code`, `    |  ^`).
            let trimmed = line.trim();
            let position = line.contains("__v2_body") || line.contains(".go:");
            let excerpt = trimmed.starts_with('|') || trimmed.split_once(" |").is_some_and(|(n, _)| n.bytes().all(|b| b.is_ascii_digit()));
            if let (Some(last), false, false) = (out.last_mut(), position, excerpt) {
                let joint = if last.2.ends_with([',', ':']) { " " } else { "; " };
                last.2 = format!("{}{joint}{trimmed}", last.2);
            }
            continue;
        }
        let l = line.strip_prefix("./").unwrap_or(line);
        let body_at = l.strip_prefix("__v2_body:").or_else(|| l.strip_prefix("main.go:").filter(|_| program)).and_then(at);
        if let Some((n, c, message)) = body_at {
            let n = n.saturating_sub(go::LINE_BASE).max(1);
            let text = body.lines().nth((n as usize).saturating_sub(1)).unwrap_or_default();
            let (severity, message) = match message.split_once(": ") {
                Some((s @ ("error" | "fatal error" | "warning" | "note"), m)) => (s.to_string(), m.to_string()),
                _ => ("error".to_string(), message),
            };
            out.push((Place::Body(n, Some(char_col(text, c))), severity, message));
        } else if let Some((n, _, message)) = l.strip_prefix("v2.go:").and_then(at) {
            out.push((Place::Gen(n), "error".into(), message));
        } else if let Some((n, at, (severity, message))) = header.zip(gcc_place(line)).and_then(|(n, at)| Some((n, at, gcc_severity(at.3)?))) {
            // The header's errors, their own place in the message, and its notes as they are.
            out.push(match severity {
                "note" => (Place::Other, severity.into(), line.to_string()),
                _ => (Place::Body(n.saturating_sub(go::LINE_BASE), None), severity.into(), format!("{} {message}", &line[..line.len() - at.3.len()])),
            });
        } else if line.contains("/link: running ") {
            out.extend(link_failed(line, lines.by_ref()));
        } else if let Some((severity, message)) = other_diagnostic(line) {
            out.push((Place::Other, severity.into(), message.to_string()));
        } else if !line.contains(": in function `") {
            // (ld's `x.o: in function `f':` comes before what is missing there.)
            out.push((Place::Other, "error".into(), line.trim_end().to_string()));
        }
    }
    out
}

/// go's lines, with the whole path of a file outside the build folder: go shortens it to one from there, `../../../../x.h:1:2: error: …`.
fn whole_paths(output: &str, folder: &Path) -> String {
    let whole = |line: &str| {
        let (file, ..) = gcc_place(line).filter(|(file, ..)| file.starts_with("../"))?;
        Some(format!("{}{}", absolute_clean(&folder.join(file)).display(), &line[file.len()..]))
    };
    output.lines().map(|l| whole(l).unwrap_or_else(|| l.to_string()) + "\n").collect()
}

/// The number that `text` starts with.
fn leading(text: &str) -> Option<u32> {
    text[..text.bytes().take_while(u8::is_ascii_digit).count()].parse().ok()
}

/// The body line where a Go program panicked, or its runtime gave up: the block's inmost in the trace of the goroutine that did,
/// `v2prog/__v2_body:9 +0x9`, which stands first.
fn go_stopped(said: &str) -> Option<u32> {
    let lines: Vec<&str> = said.lines().collect();
    let last = lines.iter().rposition(|l| l.starts_with("panic: ") || l.starts_with("fatal error: "))?;
    let trace = lines[last..].iter().skip_while(|l| !l.starts_with("goroutine ")).take_while(|l| !l.is_empty());
    trace.filter_map(|l| leading(l.split_once("__v2_body:")?.1)).next()?.checked_sub(go::LINE_BASE)
}

/// The line of `main.rs` and the column where a Rust program panicked, if its last panic was there: `thread 'main' panicked at
/// main.rs:4:18:` and the message under it, before Rust 1.73 `panicked at 'the message', main.rs:4:18`.
fn rust_stopped(said: &str) -> Option<(u32, u32)> {
    let (last, _) = said.rmatch_indices("thread '").find(|&(i, _)| said[..i].is_empty() || said[..i].ends_with('\n'))?;
    let (_, at) = said[last..].split_once(" panicked at ")?;
    let at = at.strip_prefix("main.rs:").or_else(|| Some(at.strip_prefix('\'')?.rsplit_once("', main.rs:")?.1))?;
    Some((leading(at)?, leading(at.split_once(':')?.1)?))
}

/// The body line of a failed `assert` of C: `prog: __v2_body:3: main: Assertion `n == 4' failed.`
fn assert_failed(said: &str) -> Option<u32> {
    let line = said.lines().rfind(|l| l.contains(": Assertion `"))?;
    leading(line.split_once(" __v2_body:")?.1)
}

/// What go said about block `i` of the run's library, its lines as a program's (`__v2_body:`,
/// `v2.go:`), and whether any line is that block's: a line naming its files (`u<i>/…`, cgo's gcc
/// lines as `u<i>/body.go`, counted as the body's), or under its `# v2go/u<i>` header (cgo's
/// generated files); other blocks' lines are left out, and lines that are no block's kept.
fn go_view(output: &str, i: usize) -> (String, bool) {
    // `u3/…`, or (Go before 1.22, which prints a `//line` name as it is) `__v2_body_3:…`.
    let unit_of = |l: &str| -> Option<usize> {
        match l.strip_prefix("__v2_body_") {
            Some(rest) => rest.split_once(':')?.0.parse().ok(),
            None => l.strip_prefix('u')?.split_once('/')?.0.parse().ok(),
        }
    };
    let mut mine = false;
    // The block the last header named, if a block's: `# v2go/u3`.
    let mut under: Option<usize> = None;
    let mut view = String::new();
    for line in output.lines() {
        if let Some(pkg) = line.strip_prefix("# ") {
            under = pkg.strip_prefix("v2go/u").and_then(|n| n.parse().ok());
            continue;
        }
        let l = line.strip_prefix("./").unwrap_or(line);
        let owner = if line.starts_with(char::is_whitespace) { under } else { unit_of(l).or(under) };
        match owner {
            Some(k) if k == i => {
                mine = true;
                let prefix = format!("u{i}/");
                let rest = l.strip_prefix(&prefix).unwrap_or(l);
                let body = rest.strip_prefix(&format!("__v2_body_{i}:")).or_else(|| l.strip_prefix(&prefix).and_then(|r| r.strip_prefix("body.go:")));
                let mapped = body.map(|r| format!("__v2_body:{r}")).or_else(|| l.strip_prefix(&prefix).and_then(|r| r.strip_prefix("v2.go:")).map(|r| format!("v2.go:{r}")));
                view.push_str(&mapped.unwrap_or_else(|| line.to_string()));
                view.push('\n');
            }
            Some(_) => {}
            None => {
                view.push_str(line);
                view.push('\n');
            }
        }
    }
    (view, mine)
}

/// The environment of a `go build` (15.7): no toolchain download, cgo on, modules from the
/// require lines, no workspace of a folder above the build's, V2's own system.
fn go_env() -> Vec<(OsString, OsString)> {
    [("GOTOOLCHAIN", "local"), ("CGO_ENABLED", "1"), ("GOFLAGS", "-mod=mod"), ("GO111MODULE", "on"), ("GOWORK", "off"), ("GOOS", "linux"), ("GOARCH", "amd64")].into_iter().map(|(k, v)| (OsString::from(k), OsString::from(v))).collect()
}

/// The `@import` item of a block whose local name (the alias, else the name) is `local`.
fn import_span(b: &EngineBlock, local: &str) -> Option<Span> {
    b.directives.imports.iter().find_map(|imp| match &imp.items {
        crate::syntax::ast::ImportItems::Names(items) => items.iter().find(|i| i.alias.as_ref().map_or(&*i.name, |a| &*a.text) == local).map(|i| i.span),
        crate::syntax::ast::ImportItems::Module(_) => None,
    })
}

/// 15.7's command line for gcc and clang on Linux, or rustc, with `{src}` and `{out}` for the
/// files, the user's flags after the source (so they win, and `-lfoo` links).
fn compile_args(lang: Lang, library: bool, dir: &Path, flags: &[String]) -> Vec<String> {
    let dir = dir.display().to_string();
    if lang == Lang::Go {
        // The package in the build folder: a program, or the run's library (15.4).
        let mut args: Vec<String> = vec!["build".into()];
        if library {
            args.push("-buildmode=c-shared".into());
        }
        // -w: no debug information (a quarter of the file); a user's own -ldflags stands instead.
        args.extend(["-trimpath".into(), "-ldflags=-w".into()]);
        args.extend(flags.iter().cloned());
        args.extend(["-o".into(), "{out}".into(), ".".into()]);
        return args;
    }
    if lang == Lang::Zig {
        // ReleaseSafe keeps overflow and bounds checks, which panic (15.4); libc for malloc, and
        // for `extern "c"`; Zig's cache for this build in the build folder, which goes after.
        let mut args: Vec<String> = if library { vec!["build-lib".into(), "-dynamic".into()] } else { vec!["build-exe".into()] };
        args.extend(["-O".into(), "ReleaseSafe".into(), "-lc".into()]);
        if library {
            args.extend(["-rpath".into(), carried::run_path(&dir)]);
        }
        // The whole trace of an error in a file of Zig's own, down to the block's line.
        args.extend(["-freference-trace".into(), "--cache-dir".into(), "zig-cache".into(), "{src}".into()]);
        args.extend(flags.iter().cloned());
        args.push("-femit-bin={out}".into());
        return args;
    }
    if lang == Lang::Rust {
        let (edition, flags) = rust::edition(flags);
        let mut args: Vec<String> = vec!["--crate-type".into(), if library { "cdylib" } else { "bin" }.into(), "--edition".into(), edition, "-C".into(), "opt-level=2".into()];
        if library {
            // The .v2 folder in the library's dependency search; `-Xlinker`, as `-Wl,` would
            // split a folder's name at its commas.
            for a in ["-Xlinker", "-rpath", "-Xlinker", &carried::run_path(&dir)] {
                args.extend(["-C".into(), format!("link-arg={a}")]);
            }
        }
        args.extend(["--crate-name".into(), "v2block".into(), "--error-format=json".into(), "{src}".into()]);
        args.extend(without_debug_info(&flags));
        args.extend(flags);
        args.extend(["-o".into(), "{out}".into()]);
        return args;
    }
    let std = if lang == Lang::Cpp { "-std=gnu++17" } else { "-std=gnu11" };
    let mut args: Vec<String> = vec![std.into(), "-O2".into()];
    if library {
        args.extend(["-shared".into(), "-fPIC".into(), "-fvisibility=hidden".into(), "-Wl,--no-undefined".into()]);
        args.push(format!("-I{dir}"));
        // Not `-Wl,-rpath,DIR`: -Wl splits at commas, and a folder's name may have one.
        args.extend(["-Xlinker".into(), "-rpath".into(), "-Xlinker".into(), carried::run_path(&dir)]);
    } else {
        args.push(format!("-I{dir}"));
    }
    args.push("{src}".into());
    args.extend(flags.iter().cloned());
    args.extend(["-o".into(), "{out}".into()]);
    // C++ links libm through libstdc++ (15.7: no -lm).
    if lang == Lang::C {
        args.push("-lm".into());
    }
    args
}

/// Rust's own library brings debug information, nine tenths of a block's file: left out, unless FLAGS are about it, or
/// name a linker, which may know no `-Wl,`. (cargo leaves it out itself from 1.77 on, unless its settings ask for it.)
fn without_debug_info(flags: &[String]) -> impl Iterator<Item = String> {
    let asked = flags.iter().any(|f| f == "-g" || ["debuginfo", "strip", "linker"].iter().any(|w| f.contains(w)));
    ["-C", "link-arg=-Wl,--strip-debug"].into_iter().filter(move |_| !asked).map(String::from)
}

/// Links in the new folder `view` to all that is in `dir` but its programs (ELF files with no extension); false where it
/// has none.
fn links_to_all_but_programs(dir: &Path, view: &Path) -> bool {
    use std::io::Read;
    let Ok(all) = std::fs::read_dir(dir) else { return false };
    let (programs, rest): (Vec<PathBuf>, Vec<PathBuf>) = all.flatten().map(|e| e.path()).partition(|p| {
        let mut magic = [0; 4];
        p.extension().is_none() && p.is_file() && std::fs::File::open(p).and_then(|mut f| f.read_exact(&mut magic)).is_ok() && magic == *b"\x7fELF"
    });
    !programs.is_empty() && std::fs::create_dir(view).is_ok() && rest.iter().all(|p| p.file_name().is_some_and(|n| std::os::unix::fs::symlink(p, view.join(n)).is_ok()))
}

/// A cargo build (15.7): cargo, the rustc it builds with, and `Cargo.toml` with `{pkg}`.
struct Cargo {
    program: OsString,
    rustc: OsString,
    manifest: String,
    /// The path crates, built from a copy in the build folder: a new path, so cargo builds
    /// them afresh whatever their files' dates (15.7).
    copies: Vec<PathBuf>,
}

/// 15.7's `Cargo.toml` for a block with crates, `{pkg}` for its package's name.
fn cargo_manifest(library: bool, edition: &str, crates: &[rust::Crate]) -> String {
    let target = if library { "[lib]\npath = \"lib.rs\"\ncrate-type = [\"cdylib\"]\n" } else { "[[bin]]\nname = \"{pkg}\"\npath = \"main.rs\"\n" };
    let deps: String = crates.iter().map(|c| format!("{}\n", c.line)).collect();
    format!("[package]\nname = \"{{pkg}}\"\nversion = \"0.0.0\"\nedition = {edition:?}\n{target}[dependencies]\n{deps}[workspace]\n")
}

/// 15.7's cargo command line: `cargo rustc` for the package `{pkg}`, V2's own rustc flags and the
/// user's after `--`.
fn cargo_args(library: bool, dir: &Path, flags: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec!["rustc".into(), "--release".into(), "--message-format=json".into()];
    if library {
        args.push("--lib".into());
    } else {
        args.extend(["--bin".into(), "{pkg}".into()]);
    }
    args.extend(["--".into(), "-C".into(), "opt-level=2".into()]);
    if library {
        for a in ["-Xlinker", "-rpath", "-Xlinker", &carried::run_path(&dir.display().to_string())] {
            args.extend(["-C".into(), format!("link-arg={a}")]);
        }
    }
    args.extend(rust::edition(flags).1);
    args
}

/// cargo's output for 15.7's diagnostics: the rustc diagnostic in each `compiler-message` line,
/// then cargo's own `error:` lines as diagnostics without a place, then what it wrote to stderr.
fn cargo_output(stdout: &str, stderr: &str) -> String {
    let mut out = String::new();
    for line in stdout.lines() {
        let Ok(j) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if j.get("reason").and_then(|r| r.as_str()) == Some("compiler-message") {
            if let Some(m) = j.get("message") {
                out.push_str(&m.to_string());
                out.push('\n');
            }
        }
    }
    // (Under a line `Caused by:`, the last one the reason.)
    let cause = stderr.rsplit_once("\nCaused by:\n").and_then(|(_, c)| c.lines().next()).map(|c| format!(": {}", c.trim())).unwrap_or_default();
    for line in stderr.lines() {
        if let Some(message) = line.strip_prefix("error: ").filter(|m| !m.starts_with("could not compile")).map(|m| format!("{m}{cause}")) {
            out.push_str(&serde_json::json!({"$message_type": "diagnostic", "level": "error", "message": message, "spans": []}).to_string());
            out.push('\n');
        }
    }
    out.push_str(stderr);
    out
}

/// What to do about a name that nothing has that a block links, a library's most often. `why`: the message, which ends with it.
fn linking(lang: Lang, why: &str) -> String {
    let zlib = match lang {
        Lang::Rust => "as #[link(name = \"z\")] above its extern block does for zlib",
        Lang::Go => "as #cgo LDFLAGS: -lz in the comment above import \"C\" does for zlib",
        Lang::C => "as flags = [\"-lz\"] under [lang.c] in v2.toml does for zlib",
        Lang::Cpp => "as flags = [\"-lz\"] under [lang.cpp] in v2.toml does for zlib",
        Lang::Zig => "as flags = [\"-lz\"] under [lang.zig] in v2.toml does for zlib",
    };
    // `crc32(unsigned long)`, with its types, is a name of C++'s: a C function has one without `extern "C"`.
    let c = if lang == Lang::Cpp && why.trim_end_matches('\'').ends_with(')') && !why.contains("::") { "declare it in extern \"C\" { } if it is a C function, " } else { "" };
    format!("check its spelling, define it in the block, {c}or link the library that has it, {zlib}")
}

/// Whether a compiler or a linker says that a disk has no room left, or a user's share of it (zig: `unable to write …: NoSpaceLeft`).
/// rust-lld writes its output through memory, where a full disk is a bus error.
fn disk_full(message: &str) -> bool {
    let message = message.to_lowercase();
    ["no space left on device", "disk quota exceeded", ": nospaceleft", ": diskquota", "ld terminated with signal 7 "].iter().any(|t| message.contains(t))
}

/// What to do about a full disk: the one with the build folder or, when a compiler says so, that or the temp folder's.
fn room(compiler: bool) -> String {
    let temp = crate::config::rundir::shown(&crate::config::rundir::temp_folder());
    let Some(cache) = cache::root() else { return format!("free some space in the temp folder {temp}, or set TMPDIR to a folder with room") };
    let or = if compiler { format!(", or on that of the temp folder {temp}") } else { String::new() };
    format!("free some space on the disk of V2's cache folder {} (v2 cache clean empties it){or}", crate::syntax::span::shown_path(&cache.display().to_string()))
}

/// A build folder or a file in it that can't be made.
fn not_written(what: &str, e: std::io::Error) -> Flow {
    let full = matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT));
    flow("IOError", format!("cannot build the block: {what}: {}", crate::syntax::span::os_message(&e))).hint(full.then(|| room(false)))
}

/// Why a function can't be exported (15.2), with what to write instead, unless it says that itself (`…: take &str`).
fn with_a_fix(why: String) -> String {
    const FIXES: [&str; 11] = ["declare", "define", "give", "make", "name", "pass", "put", "return", "take", "use", "write"];
    let own = |fix: &&str| [": ", "; ", " — "].iter().any(|before| why.contains(&format!("{before}{fix} ")));
    if why.contains(" must be ") || FIXES.iter().any(own) {
        return why;
    }
    format!("{why} — write a wrapper that takes and returns numbers, bool, text, lists of numbers or structs, or JSON text")
}

/// The folder that the program at `path` is in: its entry in the cache, or the run's.
fn folder_of(path: &Path) -> PathBuf {
    path.parent().unwrap_or(path).to_path_buf()
}

/// Only `name` and `build.log` stay in a finished build folder (15.6).
fn keep_only(tmp: &Path, name: &str) {
    if let Ok(files) = std::fs::read_dir(tmp) {
        for f in files.flatten() {
            let n = f.file_name();
            if n != name && n != "build.log" {
                if f.file_type().is_ok_and(|t| t.is_dir()) {
                    let _ = std::fs::remove_dir_all(f.path());
                } else {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
    }
}

/// `FILE:LINE: …` or `FILE:LINE:COL: …`, as gcc and clang write a place, and what comes after it. (A `,` for the last `:` where
/// gcc goes on with another.)
fn gcc_place(line: &str) -> Option<(&str, u32, Option<u32>, &str)> {
    let number = |t: &str| {
        let (n, rest) = t.split_once([':', ',']).unwrap_or((t, ""));
        Some((n.parse::<u32>().ok()?, rest.len()))
    };
    line.match_indices(':').find_map(|(i, _)| {
        let (n, left) = number(&line[i + 1..])?;
        let (col, left) = number(&line[line.len() - left..]).map_or((None, left), |(col, left)| (Some(col), left));
        let rest = &line[line.len() - left..];
        (rest.is_empty() || rest.starts_with(' ')).then_some((&line[..i], n, col, rest))
    })
}

/// ` error: …` and so on, after a place: the severity and the message. (`Error` is the assembler's.)
fn gcc_severity(rest: &str) -> Option<(&'static str, &str)> {
    let words = [("fatal error", "fatal error"), ("error", "error"), ("Error", "error"), ("warning", "warning"), ("note", "note")];
    words.into_iter().find_map(|(word, severity)| Some((severity, rest.strip_prefix(' ')?.strip_prefix(word)?.strip_prefix(": ")?)))
}

/// 15.7: `__v2_body:12:5: error: …` and `__v2_gen:3: warning: …`, as (generated part, line,
/// column, severity, message).
fn parse_gcc_line(line: &str) -> Option<(bool, u32, Option<u32>, &str, &str)> {
    let (file, line_no, col, rest) = gcc_place(line).filter(|(file, ..)| matches!(*file, "__v2_body" | "__v2_gen"))?;
    let (severity, message) = gcc_severity(rest)?;
    Some((file == "__v2_gen", line_no, col, severity, message))
}

/// 7.6: the `rustc` on PATH is usually rustup's proxy, which picks a toolchain from the cwd; a
/// build compiles with `<sysroot>/bin/rustc`, asked once, from the user's cwd, by the whole
/// command (`rustup run stable rustc`, `rustc +stable`): that rustc alone, as the words before
/// and after only chose it.
fn sysroot_rustc(argv: &[OsString]) -> Vec<OsString> {
    let mut ask = argv.to_vec();
    ask.extend(["--print".into(), "sysroot".into()]);
    let Ok(done) = crate::engines::process::run_captured(&ask, &[], Some(std::time::Duration::from_secs(30)), None) else { return argv.to_vec() };
    let root = String::from_utf8_lossy(&done.stdout).trim().to_string();
    let rustc = Path::new(&root).join("bin").join("rustc");
    if !done.status.success() || root.is_empty() || !rustc.is_file() {
        return argv.to_vec();
    }
    vec![rustc.into_os_string()]
}

/// A compiled language's id, as the build's functions take it.
pub(crate) fn compiled_tag(id: &str) -> &'static str {
    match id {
        "c" => "c",
        "cpp" => "cpp",
        "rust" => "rust",
        "zig" => "zig",
        "go" => "go",
        other => unreachable!("no compiled language '{other}' in this version"),
    }
}

impl Interp {
    /// A compiled block reached (12.1 step 6, ch. 15): a definition block's exports, or a
    /// program's value.
    pub(crate) fn run_compiled(&mut self, b: &Rc<EngineBlock>, tag: &'static str, want_value: bool) -> Exec<(Value, Vec<Export>)> {
        // 12.1 step 5: each inner import's route (13.6), called by local name (15.2, 15.9).
        let mut routes: Vec<(Rc<str>, usize)> = Vec::new();
        for entry in self.inner_imports(b, tag)? {
            if let (Some(alias), Some(r)) = (entry.get("as").and_then(|a| a.as_str()), entry.get("route").and_then(|r| r.as_u64())) {
                routes.push((alias.into(), r as usize));
            }
        }
        if tag == "go" && b.directives.exports.is_some() {
            return Ok((Value::Null, self.go_exports(b, tag, &routes)?));
        }
        let imports: Vec<Rc<str>> = routes.iter().map(|(a, _)| a.clone()).collect();
        let art = self.artifact(b, tag, &imports)?;
        if !art.library {
            let argv = [art.path.clone().into_os_string()];
            let limit = self.timeouts(tag).call;
            packed::starting(trial::BLOCK, "".as_ref(), &mut Vec::new());
            let value = self.run_program(tag, &argv, &[], want_value, limit, b)?;
            return Ok((value, Vec::new()));
        }
        let exports = self.load_library(b, tag, &art, &routes)?;
        Ok((Value::Null, exports))
    }

    /// Steps 1-4, memoized for the run (15.1).
    fn artifact(&mut self, b: &EngineBlock, tag: &'static str, imports: &[Rc<str>]) -> Exec<Rc<Artifact>> {
        self.memoized(b.unit_id, |it| it.build(b, tag, imports))
    }

    /// What `make` gives for a block, made once a run (15.1): its error too.
    fn memoized(&mut self, id: UnitId, make: impl FnOnce(&mut Self) -> Exec<Rc<Artifact>>) -> Exec<Rc<Artifact>> {
        if let Some(done) = self.compiled.memo.get(&id) {
            return done.clone().map_err(Flow::Error);
        }
        let r = make(self);
        match &r {
            Ok(a) => {
                cache::hold(&a.entry);
                self.compiled.memo.insert(id, Ok(a.clone()));
            }
            Err(Flow::Error(e)) => {
                self.compiled.memo.insert(id, Err(e.clone()));
            }
            Err(_) => {}
        }
        r
    }

    /// The `flags` and `command` set for a language.
    pub(crate) fn flags_and_command(&self, tag: &str) -> (Vec<String>, Option<Vec<String>>) {
        let engine = self.registry.config().engines.get(tag);
        let flags = engine.and_then(|e| e.flags.as_ref()).map(|f| f.value.clone()).unwrap_or_default();
        (flags, engine.and_then(|e| e.command.as_ref()).map(|c| c.value.clone()))
    }

    /// The folder builds go in and whether it is the cache (15.6): without one, the run's own.
    /// `what` starts the message of one that can't be made.
    fn build_root(&self, at: Span, what: &str) -> Exec<(PathBuf, bool)> {
        if let Some(root) = cache::root() {
            return Ok((root, true));
        }
        let run = crate::config::rundir::run_dir().map_err(|m| self.raise(flow("IOError", m), at))?.join("build");
        std::fs::create_dir_all(&run).map_err(|e| self.raise(flow("IOError", format!("{what}cannot make {}: {}", run.display(), crate::syntax::span::os_message(&e))), at))?;
        Ok((run, false))
    }

    fn build(&mut self, b: &EngineBlock, tag: &'static str, imports: &[Rc<str>]) -> Exec<Rc<Artifact>> {
        let at = b.tag.span;
        let script = self.sm.file(b.unit_id.file).path.clone();
        let dir = std::path::absolute(script.parent().unwrap_or(&script)).unwrap_or_else(|_| script.parent().unwrap_or(&script).to_path_buf());
        // Steps 1-2: the body and its signatures, text only.
        let lang = Lang::of(tag);
        let library = b.directives.exports.is_some();
        let (mut gen, mut exports) = self.generate(b, lang, imports, &[])?;
        // A built program's block: `v2 build` compiled it, and the file holds it, or its
        // toolchain wasn't found there (23.6).
        if self.carried {
            if let Some(f) = carried::lang_missing(tag) {
                return Err(self.raise(f, at));
            }
            let path = carried::artifact(&carried::unit_entry(b.unit_id), library).map_err(|f| self.raise(f, at))?;
            let exports = exports.into_iter().map(|(n, s, _, line)| (n, s, line)).collect();
            // (A library is in memory: no entry of the cache.)
            let (path, entry) = if library { (carried::beside_libraries(path, &dir, b.unit_id.file), PathBuf::new()) } else { (path.clone(), folder_of(&path)) };
            return Ok(Rc::new(Artifact { path, entry, cached: false, fresh: true, library, exports }));
        }
        // A Rust block's crates (15.7): built by cargo.
        let crates = if lang == Lang::Rust {
            rust::crates(&b.body, &dir).map_err(|(line, why)| {
                let msg = format!("cannot read this crate line: {why} — write it as in Cargo.toml's [dependencies], as in // crate: rand = \"0.8\"");
                let n = b.loc.body_first_line + line - 1;
                let col = self.sm.line_text(b.unit_id.file, n).chars().take_while(|c| c.is_whitespace()).count() as u32 + 1;
                let span = self.sm.span_at(b.unit_id.file, n, col).unwrap_or(at);
                self.raise(flow("BuildError", msg), span)
            })?
        } else {
            Vec::new()
        };
        // Step 3: the cache.
        let (mut flags, command) = self.flags_and_command(tag);
        // ld gives the block's library the path of one without a SONAME that a flag names (`./libfoo.so`), where a
        // program that was moved has none: one of the script's folder goes in by its name, from a link (`compile`).
        if library && self.compiled.moves && lang != Lang::Rust {
            for f in flags.iter_mut().filter(|f| trial::is_library(Path::new(f)) && Path::new(f).parent() == Some(&dir)) {
                f.insert_str(0, "{link}");
            }
        }
        // What `*` leaves out (15.2) is then used nowhere, which is no fault of the block's.
        if lang == Lang::Rust && b.directives.exports.as_ref().is_some_and(|x| x.star.is_some()) {
            flags.splice(0..0, ["-A".to_string(), "dead_code".to_string()]);
        }
        let tail = if crates.is_empty() { compile_args(lang, library, &dir, &flags) } else { cargo_args(library, &dir, &flags) };
        let headers = if lang.c_family() { cache::local_headers(&b.body, &dir) } else { Vec::new() };
        let crate_keys: Vec<String> = crates.iter().map(|c| c.path.as_ref().map_or_else(|| c.line.clone(), |p| format!("{} # {}", c.line, cache::folder_hash(p)))).collect();
        let manifest = (!crates.is_empty()).then(|| cargo_manifest(library, &rust::edition(&flags).0, &crates));
        let prelude = match &manifest {
            Some(m) => format!("{}\u{0}{m}", gen.prelude),
            None => gen.prelude.clone(),
        };
        let mut parts = cache::KeyParts { engine: tag, mode: if library { "lib" } else { "prog" }, command: command.as_deref(), flags: &tail, prelude: &prelude, source: &b.body, ordinal: 0, headers: &headers, crates: &crate_keys };
        if library {
            let base = cache::key(&parts);
            let state = &mut self.compiled;
            parts.ordinal = *state.unit_ordinals.entry(b.unit_id).or_insert_with(|| {
                let n = state.ordinals.entry(base).or_insert(0);
                *n += 1;
                *n - 1
            });
        }
        let k = cache::key(&parts);
        let (root, cached) = self.build_root(at, "")?;
        let name = cache::artifact_name(&k, library);
        let entry = root.join(&k);
        let made = |fresh: bool, exports: Vec<ExportRow>| {
            let exports = exports.into_iter().map(|(n, s, _, line)| (n, s, line)).collect();
            Ok(Rc::new(Artifact { path: entry.join(&name), entry: entry.clone(), cached, fresh, library, exports }))
        };
        let there = || cache::held(&root, &k, &name).is_some();
        // The copies of `parallel` get to a block together: one builds it, the others wait for that (5.15).
        let _turn = (crate::runtime::parallel::in_copy() && !there()).then(|| turn(&k)).flatten();
        if there() {
            return made(false, exports);
        }
        // Step 4: the toolchain, only now, and the build.
        let engine = self.registry.resolve_tag(tag).map_err(|f| self.raise(f, at))?;
        let program = if lang == Lang::Rust { sysroot_rustc(&engine.argv) } else { engine.argv.clone() };
        // The toolchain the folder picked is judged as a candidate is: its target and version.
        if lang == Lang::Rust && program != engine.argv {
            if let Err(why) = self.registry.check_program(tag, &program) {
                let msg = format!("language 'rust' (Rust) can't build here: rustup picks {} in this folder, which is not usable: {why}", Path::new(&program[0]).display());
                return Err(self.raise(flow("LangNotFoundError", msg), at));
            }
        }
        // With crates, cargo builds, with that rustc (15.7).
        let cargo = match manifest {
            Some(manifest) => {
                let beside = Path::new(&program[0]).parent().map(|d| d.join("cargo")).filter(|p| p.is_file());
                let Some(path) = beside.or_else(|| crate::engines::resolve::first_program("cargo", &crate::engines::resolve::Lookup::from_env())) else {
                    return Err(self.raise(flow("LangNotFoundError", "a @rust block with crates needs cargo, which V2 didn't find beside rustc or on PATH"), at));
                };
                let copies = crates.iter().filter_map(|c| c.path.clone()).collect();
                Some(Cargo { program: path.into_os_string(), rustc: program[0].clone(), manifest, copies })
            }
            None => None,
        };
        // Again without the types that the compiler has otherwise than V2 read them (15.4), and where that doesn't
        // settle it, without the functions that need them.
        let mut unlike: Vec<String> = Vec::new();
        while let Err((output, status)) = self.compile(b, lang, &program, &root, &k, &gen, &tail, &name, cargo.as_ref())? {
            let (types, functions): (Vec<&str>, Vec<&str>) = gen.unlike(&output).into_iter().unzip();
            let new = |n: &&str| !unlike.iter().any(|u| u == n);
            let mut more: Vec<String> = types.into_iter().filter(|n| !n.ends_with(')')).filter(new).map(String::from).collect();
            if more.is_empty() {
                more = functions.into_iter().filter(new).map(String::from).collect();
            }
            // `*` leaves out the functions whose wrappers don't compile (15.2).
            if let Some(star) = b.directives.exports.as_ref().and_then(|e| e.star).filter(|_| more.is_empty()) {
                let refused = match lang {
                    Lang::Rust => rustc_diagnostics(&output, &gen, b.loc.line_count, |_| None).into_iter().filter_map(|(place, severity, why)| match place {
                        Place::Gen(n) if severity == "error" => gen.shim_at(n).map(|i| (i, why)),
                        _ => None,
                    }).collect(),
                    _ => gen.refused(&output),
                };
                more = refused.into_iter().filter(|&(i, _)| exports[i].2 == star).map(|(i, why)| format!("{}()in its generated wrapper: {}", exports[i].0, why.replace('\n', " "))).collect();
                more.dedup_by(|b, a| b.split_once("()").map(|x| x.0) == a.split_once("()").map(|x| x.0));
            }
            if more.is_empty() {
                let spans: Vec<(Rc<str>, Span)> = exports.iter().map(|(n, _, s, _)| (n.clone(), *s)).collect();
                return Err(self.build_error(b, lang, &gen, &spans, &output, status));
            }
            unlike.extend(more);
            unlike.sort();
            unlike.dedup();
            (gen, exports) = self.generate(b, lang, imports, &unlike)?;
        }
        made(true, exports)
    }

    /// Steps 1-2 of 15.1, text only: a block's generated files, and its exports in library mode. `unlike`: the types
    /// that its compiler has otherwise than V2 reads them (15.4).
    fn generate(&mut self, b: &EngineBlock, lang: Lang, imports: &[Rc<str>], unlike: &[String]) -> Exec<(shims::Generated, Vec<ExportRow>)> {
        let defs = lang.definitions(&b.body, unlike);
        if b.directives.exports.is_some() {
            let exports = self.export_list(b, &defs)?;
            let named: Vec<(&str, &Sig)> = exports.iter().map(|(n, s, _, _)| (&**n, s)).collect();
            let imports: Vec<&str> = imports.iter().map(|i| &**i).collect();
            let gen = match lang {
                Lang::C | Lang::Cpp => shims::library(&b.body, &named, &imports, lang == Lang::Cpp, unlike),
                Lang::Rust => rust::library(&b.body, &named, &imports, &rust::edition(&self.flags_and_command("rust").0).0, unlike),
                Lang::Zig => zig::library(&b.body, &named, &imports),
                Lang::Go => unreachable!("15.4: a Go block with @export is built into the run's Go library"),
            };
            return Ok((gen, exports));
        }
        let has_main = defs.iter().any(|d| d.name == "main") || match lang {
            Lang::C => c::names_main(&b.body, crate::ffi::cdecl::Dialect::C),
            Lang::Cpp => c::names_main(&b.body, crate::ffi::cdecl::Dialect::Cpp),
            _ => false,
        };
        // A Rust block may define helpers without main: they are legal inside it (15.5); C,
        // C++, Zig and Go have no named functions inside functions.
        if lang != Lang::Rust && !has_main && !defs.is_empty() {
            // `by_name`: one that `*` leaves out but that can be exported (static, inline).
            let (mut names, mut by_name): (Vec<String>, Option<&str>) = (Vec::new(), None);
            for d in &defs {
                let all: Vec<&c::Def> = defs.iter().filter(|x| x.name == d.name).collect();
                if !names.contains(&d.name) && c::star_skip(&all).is_none() {
                    names.push(d.name.clone());
                } else if c::lowered(&all).is_ok() {
                    by_name = by_name.or(Some(&d.name));
                }
            }
            let names = match names.len() {
                0 => by_name.map(str::to_string),
                1..=3 => Some(names_text(&names)),
                _ => Some("*".into()),
            };
            let write = match names {
                Some(names) => format!("add @export {names} to call them from V2, or write main to run the block as a program"),
                None => "write main to run the block as a program, or a function for V2 to call, one that takes and returns numbers, bool or text, and name it in @export".into(),
            };
            return Err(self.raise(flow("BuildError", format!("{} defines functions but no main: {write}", self.block_name(b))), b.tag.span));
        }
        let gen = match lang {
            Lang::C => shims::c_program(&b.body, has_main, "unit.c"),
            Lang::Cpp => shims::c_program(&b.body, has_main, "unit.cpp"),
            Lang::Rust => rust::program(&b.body, has_main),
            Lang::Zig => zig::program(&b.body, has_main),
            Lang::Go => {
                let module = go::go_mod("v2prog", &self.require_lines(b)?);
                let source = go::program(&b.body, has_main);
                let prelude = format!("{module}\u{0}{source}");
                shims::Generated { source, header: None, extra: vec![("go.mod".into(), module)], prelude, shim_lines: Vec::new(), import_lines: Vec::new(), file: "main.go", body_line: 1, gen_line: 0 }
            }
        };
        Ok((gen, Vec::new()))
    }

    /// 15.2: each export's name, lowered signature and the item it came from; what `*` leaves out
    /// is recorded with why.
    fn export_list(&mut self, b: &EngineBlock, defs: &[c::Def]) -> Exec<Vec<ExportRow>> {
        let ex = b.directives.exports.as_ref().expect("a definition block");
        let block = self.block_name(b);
        let of = |name: &str| -> Vec<&c::Def> { defs.iter().filter(|d| d.name == name).collect() };
        let mut out = Vec::new();
        for item in &ex.items {
            let ds = of(&item.text);
            if ds.is_empty() {
                let mut msg = format!("{block} exports '{}', but does not define it as a function", item.text);
                let named = |(at, _): (usize, &str)| !b.body[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
                if b.body.match_indices(&format!("{}(", item.text)).any(named) {
                    msg.push_str(" — write a top-level function that calls it");
                }
                return Err(self.raise(flow("ImportError", msg), item.span));
            }
            let name = &item.text;
            let why = match c::lowered(&ds) {
                Ok(sig) => {
                    out.push((item.text.clone(), sig, item.span, ds[0].line));
                    continue;
                }
                Err(c::Unexportable::Unreadable) => format!("cannot read the signature of '{name}'"),
                Err(c::Unexportable::Several) => format!("'{name}' has several definitions: write a wrapper with a name of its own"),
                Err(c::Unexportable::Type(why)) => format!("'{name}' can't be exported: {why}"),
            };
            return Err(self.raise(flow("BuildError", with_a_fix(why)), item.span));
        }
        let mut skipped = Vec::new();
        if let Some(star) = ex.star {
            let mut seen: Vec<&str> = ex.items.iter().map(|i| &*i.text).collect();
            for d in defs {
                if seen.contains(&d.name.as_str()) {
                    continue;
                }
                seen.push(&d.name);
                let ds = of(&d.name);
                match c::star_skip(&ds) {
                    None => out.push((d.name.as_str().into(), c::lowered(&ds).ok().expect("star_skip checked it"), star, d.line)),
                    Some(why) => skipped.push((d.name.clone(), why)),
                }
            }
        }
        self.compiled.skipped.insert(b.unit_id, skipped);
        Ok(out)
    }

    /// 15.6's miss and 15.7: build in a temp folder, keep only the artifact and `build.log`,
    /// rename it into place; a failure is a BuildError and leaves nothing.
    #[allow(clippy::too_many_arguments)]
    fn compile(&mut self, b: &EngineBlock, lang: Lang, program: &[OsString], root: &Path, k: &str, gen: &shims::Generated, tail: &[String], name: &str, cargo: Option<&Cargo>) -> Exec<Result<(), (String, String)>> {
        let at = b.tag.span;
        cache::sweep(root);
        let tmp = cache::temp_dir(root, k).map_err(|e| self.raise(not_written("cannot make a build folder", e), at))?;
        // cargo's package: named by the key, so builds sharing its target folder never share an
        // artifact (15.7).
        let pkg = format!("v2block_{}", &k[..16]);
        std::fs::write(tmp.join(gen.file), &gen.source)
            .and_then(|()| match &gen.header {
                Some(h) => std::fs::write(tmp.join("v2.h"), h),
                None => Ok(()),
            })
            .and_then(|()| {
                for (name, text) in &gen.extra {
                    let to = tmp.join(name);
                    if let Some(dir) = to.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    if name == "go.mod" {
                        // As `go run` builds a file: by the rules of the Go that is there.
                        let version = self.registry.resolve_tag("go").ok().and_then(|e| e.version).unwrap_or(crate::engines::spec::Version(1, 21, 0));
                        std::fs::write(to, text.replace("{go}", &format!("{}.{}", version.0, version.1)))?;
                        continue;
                    }
                    std::fs::write(to, text)?;
                }
                Ok(())
            })
            .and_then(|()| match cargo {
                Some(c) => {
                    let mut manifest = c.manifest.replace("{pkg}", &pkg);
                    for (i, from) in c.copies.iter().enumerate() {
                        let to = tmp.join("crates").join(i.to_string());
                        cache::copy_crate(from, &to)?;
                        let quoted = |p: &Path| toml::Value::String(p.to_string_lossy().into_owned()).to_string();
                        manifest = manifest.replace(&quoted(from), &quoted(&to));
                    }
                    std::fs::write(tmp.join("Cargo.toml"), manifest)
                }
                None => Ok(()),
            })
            .map_err(|e| self.raise(not_written("cannot write its source", e), at))?;
        let mut argv: Vec<OsString> = match cargo {
            Some(c) => vec![c.program.clone()],
            None => program.to_vec(),
        };
        // C++'s own headers are named as programs are, <string> say: for those in `<>`, the .v2 folder (V2's `-I`, the
        // first) without the programs in it. One in quotes is the user's: `"../x.h"` starts at the folder itself.
        // (No `#include` begins with this name, which stands beside the unit and so is found before all others.)
        let view = tmp.join(".v2-links");
        let dir = tail.iter().find_map(|a| a.strip_prefix("-I")).filter(|d| lang == Lang::Cpp && links_to_all_but_programs(Path::new(d), &view));
        for a in tail {
            if let Some(path) = a.strip_prefix("{link}").map(Path::new) {
                let name = path.file_name().unwrap_or_default();
                let _ = std::os::unix::fs::symlink(path, tmp.join(name));
                argv.push(name.into());
                continue;
            }
            match dir {
                Some(d) if a.strip_prefix("-I") == Some(d) => argv.extend(["-iquote".into(), d.into(), OsString::from(format!("-I{}", view.display()))]),
                _ => argv.push(a.replace("{src}", gen.file).replace("{out}", name).replace("{pkg}", &pkg).into()),
            }
        }
        // Diagnostics in English, whatever the user's locale (15.7).
        let mut env = vec![(OsString::from("LC_ALL"), OsString::from("C"))];
        let target = root.join("cargo");
        if let Some(c) = cargo {
            cache::used(&target);
            env.push(("RUSTC".into(), c.rustc.clone()));
            env.push(("CARGO_TARGET_DIR".into(), target.clone().into_os_string()));
            // V2 reads cargo's `error:` lines: never in color, whatever CARGO_TERM_COLOR says.
            env.push(("CARGO_TERM_COLOR".into(), "never".into()));
        }
        // The same for zig, which colors them under CLICOLOR_FORCE even into a pipe; NO_COLOR
        // wins over it.
        if lang == Lang::Zig {
            env.push(("NO_COLOR".into(), "1".into()));
        }
        if lang == Lang::Go {
            env.extend(go_env());
        }
        let ran = crate::engines::process::run_captured_as(&argv, None, Some(&tmp), &env, None, None);
        crate::engines::process::stop_if_interrupted();
        let done = ran.map_err(|spawn| self.raise(flow("LangNotFoundError", spawn.message), at))?;
        let shown: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let output = match cargo {
            // cargo's JSON lines hold rustc's; its artifact moves into the build folder.
            Some(c) => {
                let built = if gen.file == "lib.rs" { format!("lib{pkg}.so") } else { pkg.clone() };
                let from = target.join("release").join(built);
                if done.status.success() && std::fs::rename(&from, tmp.join(name)).is_err() {
                    let _ = std::fs::copy(&from, tmp.join(name));
                }
                // A path crate is built from its copy, `crates/0`: its files are the user's own.
                let output = cargo_output(&String::from_utf8_lossy(&done.stdout), &String::from_utf8_lossy(&done.stderr));
                c.copies.iter().enumerate().fold(output, |text, (i, from)| {
                    let (copy, own) = (format!("crates/{i}"), serde_json::Value::from(absolute_clean(from).to_string_lossy()).to_string());
                    let own = &own[1..own.len() - 1];
                    text.replace(&format!("{}/{copy}", tmp.display()), own).replace(&format!("\"{copy}/"), &format!("\"{own}/")).replace(&format!(" {copy}/"), &format!(" {own}/"))
                })
            }
            None => format!("{}{}", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr)),
        };
        let output = match dir {
            Some(d) => output.replace(&*view.to_string_lossy(), d),
            None if lang == Lang::Go => whole_paths(&output, &tmp),
            None => output,
        };
        let _ = std::fs::write(tmp.join("build.log"), format!("{}\n\n{output}", shown.join(" ")));
        if !done.status.success() || !tmp.join(name).is_file() {
            return Ok(Err((output, done.status.describe())));
        }
        // Only the artifact and build.log stay (15.6): not cargo's copies of path crates either.
        keep_only(&tmp, name);
        cache::commit(root, &tmp, k, &[name]).map_err(|e| self.raise(not_written("cannot store it in the build cache", e), at))?;
        Ok(Ok(()))
    }

    /// A body line's place in the `.v2` file, if it is one: at that column, else at the line's text.
    fn body_span(&self, b: &EngineBlock, n: u32, col: Option<u32>) -> Option<Span> {
        if n < 1 || n > b.loc.line_count {
            return None;
        }
        let (file, line) = (b.unit_id.file, b.loc.body_first_line + n - 1);
        let col = col.and_then(|c| b.loc.col(n, c)).unwrap_or_else(|| self.sm.line_text(file, line).chars().take_while(|c| c.is_whitespace()).count() as u32 + 1);
        self.sm.span_at(file, line, col)
    }

    /// Where a compiled block's program stopped, as far as its own words name a line of the block (15.5).
    pub(crate) fn stopped_at(&self, b: &EngineBlock, tag: &str, status: &crate::engines::process::ExitInfo, said: &str) -> Option<Span> {
        let (line, col) = match tag {
            "go" if status.code == Some(2) => (go_stopped(said)?, None),
            "rust" if status.code == Some(101) => {
                let (line, col) = rust_stopped(said)?;
                let has_main = Lang::Rust.definitions(&b.body, &[]).iter().any(|d| d.name == "main");
                ((line + 1).checked_sub(rust::program(&b.body, has_main).body_line)?, Some(col))
            }
            "c" | "cpp" if status.signal == Some(libc::SIGABRT) => (assert_failed(said)?, None),
            _ => return None,
        };
        self.body_span(b, line, col)
    }

    /// 15.7: the compiler's output mapped to `.v2` positions; the first error is the message and
    /// the span; `data` holds every mapped diagnostic and the raw output.
    fn build_error(&self, b: &EngineBlock, lang: Lang, gen: &shims::Generated, exports: &[(Rc<str>, Span)], output: &str, status: String) -> Flow {
        let file = b.unit_id.file;
        let display = self.sm.file(file).display.clone();
        let mut diags: Vec<Diagnostic> = Vec::new();
        // `// crate: x = { path = "../x" }`, `#[path = "/y/z.rs"]`: the first line with that file's path in it, or a folder's of it.
        let dir = self.sm.file(file).path.parent().unwrap_or(Path::new("")).to_path_buf();
        let names = |file: &str| {
            let has = |text: &str| Path::new(text).file_name().is_some() && absolute_clean(Path::new(file)).starts_with(absolute_clean(&dir.join(text)));
            b.body.lines().position(|l| l.split('"').skip(1).step_by(2).any(has)).map(|i| i as u32 + 1)
        };
        let raw = match lang {
            Lang::C | Lang::Cpp => gcc_diagnostics(output, gen, &b.body),
            Lang::Rust => rustc_diagnostics(output, gen, b.loc.line_count, names),
            Lang::Zig => zig_diagnostics(output, gen, &b.body),
            Lang::Go => go_diagnostics(output, &b.body, gen.file == "main.go"),
        };
        for (place, severity, message) in raw {
            let (span, message) = match place {
                // (A type that the compiler has otherwise than V2 read it is no error of the block's, 15.4.)
                Place::Gen(n) if gen.check(n).is_some() => continue,
                Place::Gen(n) => {
                    // A shim's line: the export it is for, at the `@export` item (or `*`) that
                    // made it (15.7).
                    let item = gen.shim_at(n);
                    let mut name = item.and_then(|i| exports.get(i)).map(|(n, _)| n.to_string());
                    let mut span = item.and_then(|i| exports.get(i)).map(|(_, s)| *s);
                    // A per-import function: at the `@import` item that made it.
                    if let Some((_, _, local)) = gen.import_lines.iter().find(|(lo, hi, _)| (*lo..=*hi).contains(&n)) {
                        span = import_span(b, local);
                        name = Some(local.clone());
                    }
                    match name {
                        Some(name) => (span, format!("in generated wrapper for '{name}': {message}")),
                        None => (span.or(Some(b.tag.span)), format!("in generated code: {message}")),
                    }
                }
                Place::Body(n, col) => (self.body_span(b, n, col), message),
                _ => (None, message),
            };
            diags.push(Diagnostic { span, severity, message });
        }
        // The diagnostic the message gives, which the printed list leaves out.
        let headline = diags.iter().position(|d| d.severity.ends_with("error") && d.span.is_some()).or_else(|| diags.iter().position(|d| d.severity.ends_with("error")));
        let reason = match headline {
            Some(i) => diags[i].message.clone(),
            // A linker's error (`undefined reference to 'sqrt'`) names no line of the block: the
            // first error kept verbatim, else the output's last line.
            None => output.lines().map(str::trim).rfind(|l| !l.is_empty() && !l.starts_with('{')).map_or_else(|| format!("the compiler failed ({status})"), str::to_string),
        };
        let mut e = ErrorValue::new("BuildError", format!("{} failed to compile: {reason}", self.block_name(b)));
        if diags.iter().any(|d| disk_full(&d.message)) {
            let _ = e.hint.set(room(true).into());
        } else if ["undefined reference to", "undefined symbol: "].iter().any(|t| reason.contains(t)) {
            let _ = e.hint.set(linking(lang, &reason).into());
        }
        let list: Vec<Value> = diags
            .iter()
            .map(|d| {
                let mut m = DictMap::new();
                let (file, line, col) = match d.span {
                    Some(s) => (Value::str(&display), Value::Int(s.line.into()), Value::Int(s.col.into())),
                    None => (Value::Null, Value::Null, Value::Null),
                };
                m.insert("file".into(), file);
                m.insert("line".into(), line);
                m.insert("col".into(), col);
                m.insert("severity".into(), Value::str(&d.severity));
                m.insert("message".into(), Value::str(&d.message));
                Value::dict(m)
            })
            .collect();
        let mut data = DictMap::new();
        data.insert("diagnostics".into(), Value::list(list));
        data.insert("output".into(), Value::str(&output[..output.floor_char_boundary(MAX_OUTPUT)]));
        e.data = Value::dict(data);
        // Uncaught, it prints its other diagnostics after the excerpt; warnings never (2.4, 15.7).
        let printed: Vec<String> = diags
            .iter()
            .enumerate()
            .filter(|&(i, d)| d.severity != "warning" && Some(i) != headline)
            .map(|(_, d)| d)
            .take(MAX_PRINTED)
            .map(|d| match d.span {
                Some(s) => format!("  {display}:{}:{}: {}: {}\n", s.line, s.col, d.severity, d.message),
                None => format!("  {}\n", d.message),
            })
            .collect();
        if !printed.is_empty() {
            let _ = e.detail.set(printed.concat().into());
        }
        let span = headline.and_then(|i| diags[i].span).unwrap_or(b.tag.span);
        self.raise(Flow::Error(Rc::new(e)), span)
    }

    /// A `build:` language's block (17.3): compiled by the command once, `{file}` its source
    /// (`block.<ext>`) and `{out}` the program (`prog`), in a build folder as the cwd; cached by
    /// the block's text, the command and `ext` (15.6), memoized for the run as a compiled
    /// block's build is. The program's path.
    pub(crate) fn built_custom(&mut self, b: &EngineBlock, engine: &crate::engines::resolve::ResolvedEngine) -> Exec<PathBuf> {
        let art = self.memoized(b.unit_id, |it| {
            let path = it.build_custom(b, engine)?;
            let entry = folder_of(&path);
            Ok(Rc::new(Artifact { path, entry, cached: false, fresh: false, library: false, exports: Vec::new() }))
        })?;
        Ok(art.path.clone())
    }

    fn build_custom(&mut self, b: &EngineBlock, engine: &crate::engines::resolve::ResolvedEngine) -> Exec<PathBuf> {
        let at = b.tag.span;
        if self.carried {
            if let Some(f) = carried::lang_missing(&engine.spec.id) {
                return Err(self.raise(f, at));
            }
            return carried::artifact(&carried::unit_entry(b.unit_id), false).map_err(|f| self.raise(f, at));
        }
        let tag = &*engine.spec.id;
        let cfg = engine.spec.custom.clone().expect("a custom language");
        let ext = cfg.ext.as_str();
        let source = format!("block.{ext}");
        let flags = [ext.to_string()];
        let parts = cache::KeyParts { engine: tag, mode: "build", command: Some(&cfg.command), flags: &flags, prelude: "", source: &b.body, ordinal: 0, headers: &[], crates: &[] };
        let k = cache::key(&parts);
        let (root, _) = self.build_root(at, "cannot build the block: ")?;
        let name = cache::artifact_name(&k, false);
        if let Some(path) = cache::held(&root, &k, &name) {
            return Ok(path);
        }
        cache::sweep(&root);
        let tmp = cache::temp_dir(&root, &k).map_err(|e| self.raise(not_written("cannot make a build folder", e), at))?;
        std::fs::write(tmp.join(&source), b.body.replace("\r\n", "\n")).map_err(|e| self.raise(not_written("cannot write its source", e), at))?;
        let argv: Vec<OsString> = self
            .registry
            .run_command(engine)
            .into_iter()
            .map(|a| match a.to_str() {
                Some(w) if w.contains("{file}") || w.contains("{out}") => OsString::from(w.replace("{file}", &source).replace("{out}", &name)),
                _ => a,
            })
            .collect();
        let ran = crate::engines::process::run_captured_as(&argv, None, Some(&tmp), &[], None, None);
        crate::engines::process::stop_if_interrupted();
        let done = ran.map_err(|spawn| self.raise(flow("LangNotFoundError", spawn.message), at))?;
        let output = format!("{}{}", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr));
        let shown: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let _ = std::fs::write(tmp.join("build.log"), format!("{}\n\n{output}", shown.join(" ")));
        let made = tmp.join(&name).is_file();
        let program = made && crate::engines::resolve::executable(&tmp.join(&name));
        if let Some(why) = cache::noexec(&tmp.join(&name)).filter(|_| made && !program) {
            return Err(self.raise(flow("IOError", format!("cannot run {}: {why}", self.block_name(b))), at));
        }
        if !done.status.success() || !program {
            // The build folder's path, as given and as the compiler may resolve it, goes from
            // the output: `block.<ext>` is what its messages name.
            let mut folders = vec![format!("{}/", tmp.display())];
            if let Ok(real) = tmp.canonicalize() {
                folders.push(format!("{}/", real.display()));
            }
            let output = folders.iter().fold(output, |o, f| o.replace(f.as_str(), ""));
            let fixed = match (done.status.success(), made) {
                (false, _) => None,
                (true, false) => Some(format!("the command ended without making {{out}} ({name})")),
                (true, true) => Some(format!("{{out}} ({name}) isn't an executable file")),
            };
            return Err(self.custom_build_error(b, &source, &output, fixed, &done.status.describe()));
        }
        keep_only(&tmp, &name);
        let entry = cache::commit(&root, &tmp, &k, &[&name]).map_err(|e| self.raise(not_written("cannot store it in the build cache", e), at))?;
        Ok(entry.join(&name))
    }

    /// A `build:` command that failed (17.3): `BuildError`, its message `fixed` (a command that
    /// succeeded without a program), else the output's first line that says `error:` or is a
    /// linker's error, else its last line, with `block.<ext>:LINE` (and `:COL`) shown as the `.v2`
    /// file's place; at that line's place, else the output's first, else at the tag. `data.output`
    /// holds the output, so shown (the caller took the build folder's path out of it).
    fn custom_build_error(&self, b: &EngineBlock, source: &str, output: &str, fixed: Option<String>, status: &str) -> Flow {
        let file = b.unit_id.file;
        let display = self.sm.file(file).display.clone();
        // `block.ml:3:7` → `main.v2:12:11`, and the span of that place.
        let mut first_place: Option<Span> = None;
        let mut place = |line: &str| -> String {
            let mut out = String::new();
            let mut rest = line;
            while let Some(i) = rest.find(source) {
                out.push_str(&rest[..i]);
                let after = &rest[i + source.len()..];
                let num = |t: &str| -> Option<(u32, usize)> {
                    let t = t.strip_prefix(':')?;
                    let digits = t.bytes().take_while(u8::is_ascii_digit).count();
                    Some((t[..digits].parse().ok()?, digits + 1))
                };
                match num(after).filter(|&(n, _)| n >= 1 && n <= b.loc.line_count) {
                    Some((n, used)) => {
                        let v2_line = b.loc.body_first_line + n - 1;
                        let col = num(&after[used..]).and_then(|(c, more)| Some((b.loc.col(n, c)?, more)));
                        out.push_str(&format!("{display}:{v2_line}"));
                        let mut skip = used;
                        if let Some((c, more)) = col {
                            out.push_str(&format!(":{c}"));
                            skip += more;
                        }
                        if first_place.is_none() {
                            let c = col.map(|(c, _)| c).unwrap_or_else(|| self.sm.line_text(file, v2_line).chars().take_while(|c| c.is_whitespace()).count() as u32 + 1);
                            first_place = self.sm.span_at(file, v2_line, c);
                        }
                        rest = &after[skip..];
                    }
                    None => {
                        out.push_str(source);
                        rest = after;
                    }
                }
            }
            out.push_str(rest);
            out
        };
        let lines: Vec<&str> = output.lines().map(str::trim_end).filter(|l| !l.trim().is_empty()).collect();
        let headline = match fixed {
            Some(_) => None,
            None => lines.iter().position(|l| l.to_ascii_lowercase().contains("error:") || matches!(other_diagnostic(l), Some(("error", _)))).or_else(|| lines.len().checked_sub(1)),
        };
        let reason = match (fixed, headline) {
            (Some(r), _) => r,
            (None, Some(i)) => place(lines[i].trim_start()),
            (None, None) => format!("the compiler failed ({status})"),
        };
        // The place it starts with is the error's own: not said twice.
        let lead = reason.strip_prefix(&*display).and_then(|r| r.strip_prefix(':')).filter(|r| r.starts_with(|c: char| c.is_ascii_digit())).map(|r| r.trim_start_matches(|c: char| c.is_ascii_digit() || c == ':'));
        let reason = match lead.and_then(|r| r.strip_prefix(' ')) {
            Some(r) => r.to_string(),
            _ => reason,
        };
        let mut shown = String::new();
        for line in output.lines() {
            shown.push_str(&place(line));
            shown.push('\n');
        }
        let span = first_place;
        let mut e = ErrorValue::new("BuildError", format!("{} failed to compile: {reason}", self.block_name(b)));
        if disk_full(&reason) {
            let _ = e.hint.set(room(true).into());
        }
        let mut data = DictMap::new();
        data.insert("output".into(), Value::str(&shown[..shown.floor_char_boundary(MAX_OUTPUT)]));
        e.data = Value::dict(data);
        // Uncaught, it prints the output's other lines after the excerpt, as many as a compiled
        // block's diagnostics (2.4).
        let printed: Vec<String> = shown.lines().filter(|l| !l.trim().is_empty()).enumerate().filter(|&(i, _)| Some(i) != headline).take(MAX_PRINTED).map(|(_, l)| format!("  {l}\n")).collect();
        if !printed.is_empty() {
            let _ = e.detail.set(printed.concat().into());
        }
        self.raise(Flow::Error(Rc::new(e)), span.unwrap_or(b.tag.span))
    }

    /// 15.8: load and bind; a library from the cache whose image is damaged, or that lacks a
    /// symbol, is evicted and rebuilt once.
    fn load_library(&mut self, b: &EngineBlock, tag: &'static str, art: &Rc<Artifact>, routes: &[(Rc<str>, usize)]) -> Exec<Vec<Export>> {
        match self.bind_library(b, tag, art, &art.path, routes, None) {
            Ok(exports) => Ok(exports),
            Err((_, damaged)) if damaged && art.cached && !art.fresh => {
                let _ = std::fs::remove_dir_all(&art.entry);
                self.compiled.memo.remove(&b.unit_id);
                let imports: Vec<Rc<str>> = routes.iter().map(|(a, _)| a.clone()).collect();
                let fresh = self.artifact(b, tag, &imports)?;
                // The old image may still be loaded at that path (it loaded, but lacked a
                // symbol), and dlopen would hand it back: the new one loads from a copy.
                let path = if crate::ffi::lib::is_loaded(&fresh.path) { self.fresh_copy(&fresh.path, b.tag.span)? } else { fresh.path.clone() };
                self.bind_library(b, tag, &fresh, &path, routes, None).map_err(|(why, _)| self.not_loaded(b, tag, why))
            }
            Err((why, _)) => Err(self.not_loaded(b, tag, why)),
        }
    }

    /// The error of a library that doesn't load. (Only C and C++ link with `--no-undefined`: another language's lacks a name here.)
    fn not_loaded(&self, b: &EngineBlock, tag: &str, why: String) -> Flow {
        let hint = why.contains("undefined symbol: ").then(|| linking(Lang::of(tag), &why));
        self.raise(flow("LibraryError", why).hint(hint), b.tag.span)
    }

    /// A copy of a rebuilt library in the run dir, for loading beside a stale image at its path.
    fn fresh_copy(&self, path: &Path, at: Span) -> Exec<PathBuf> {
        let dir = crate::config::rundir::run_dir().map_err(|m| self.raise(flow("IOError", m), at))?.join("reloaded");
        let _ = std::fs::create_dir_all(&dir);
        let n = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
        // (A copy of the program (5.15) has the same folder.)
        let copy = dir.join(format!("{}-{n}-{}", std::process::id(), path.file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default()));
        std::fs::copy(path, &copy).map_err(|e| self.raise(flow("IOError", format!("cannot copy {}: {}", path.display(), crate::syntax::span::os_message(&e))), at))?;
        Ok(copy)
    }

    /// The library loaded, its `__v2_*` functions found and `__v2_init` called, each export bound
    /// as a native function; or why not, and whether a rebuild would help. `group`: the block's
    /// index in the run's Go library, whose symbols carry it (15.4).
    #[allow(unsafe_code)] // `dlsym` gives addresses: the generated tail says what they are.
    fn bind_library(&mut self, b: &EngineBlock, tag: &'static str, art: &Artifact, path: &Path, routes: &[(Rc<str>, usize)], group: Option<usize>) -> Result<Vec<Export>, (String, bool)> {
        // Loading runs the library's constructors (C++ statics, `__attribute__((constructor))`),
        // which may print: V2's own output goes first (DOCS 4.6).
        self.out.flush_pending();
        crate::ffi::call::mark_due(None);
        // Go's runtime threads take the loading thread's signal mask (15.8).
        let load = || crate::ffi::lib::load_path(path);
        let loaded = if group.is_some() { crate::engines::process::with_interrupts_blocked(load) } else { crate::ffi::crash::loading(self, b.tag.span, tag, load) };
        let lib = loaded.map_err(|text| {
            let damaged = ["invalid ELF header", "file too short", "cannot read file data"].iter().any(|m| text.contains(m));
            // (Without a run folder a built program's library doesn't see those beside the program: `carried::beside_libraries`.)
            let why = self.carried.then(crate::config::rundir::run_dir).and_then(Result::err).map(|m| format!("; {m}")).unwrap_or_default();
            let text = cache::noexec(path).unwrap_or(text);
            (format!("cannot load the library of {}: {text}{why}", self.block_name(b)), damaged)
        })?;
        // Built without some types that V2 reads in its block (15.4): what the block's text gives without them.
        // SAFETY: the generated tail defines it as a NUL-terminated text.
        let unlike = lib.symbol("__v2_unlike").map(|names| unsafe { std::ffi::CStr::from_ptr(names.cast()) }.to_string_lossy().lines().map(str::to_string).collect::<Vec<_>>());
        let again = unlike.and_then(|unlike| self.export_list(b, &Lang::of(tag).definitions(&b.body, &unlike)).ok());
        let again: Option<Vec<_>> = again.map(|rows| rows.into_iter().map(|(n, s, _, line)| (n, s, line)).collect());
        let exports = again.as_ref().unwrap_or(&art.exports);
        let mut missing = Vec::new();
        let mut find = |name: &str| {
            let p = lib.symbol(name);
            if p.is_none() {
                missing.push(name.to_string());
            }
            p
        };
        let init = find(&group.map_or_else(|| "__v2_init".to_string(), |i| format!("__v2_init_{i}")));
        let free = find("__v2_free");
        let flush = find("__v2_flush");
        let codes: Vec<Option<*mut c_void>> = exports.iter().enumerate().map(|(k, (n, _, _))| find(&group.map_or_else(|| format!("__v2x_{n}"), |i| format!("__v2x_{i}_{k}")))).collect();
        if !missing.is_empty() {
            return Err((format!("not found in the library of {} ({}): {}", self.block_name(b), lib.shown, missing.join(", ")), true));
        }
        // SAFETY: the generated tail defines these with exactly these signatures (15.4).
        let (init, free, flush) = unsafe {
            (
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const HostApi)>(init.expect("checked")),
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_char)>(free.expect("checked")),
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(flush.expect("checked")),
            )
        };
        let unit = self.compiled.units.len();
        let flush = crate::ffi::call::flush_target(flush, tag == "go");
        self.compiled.units.push(CompiledUnit { routes: routes.iter().cloned().collect(), active: std::cell::Cell::new(0), flush });
        let api: &'static HostApi = Box::leak(Box::new(HostApi { unit: unit as u64, call: host_call, last_error: host_last_error, fatal: host_fatal }));
        // SAFETY: the library stores the pointer, which lives for the rest of the process.
        unsafe { init(api) };
        // What its constructors printed goes out before V2's next write.
        crate::ffi::call::mark_due(Some(flush));
        let origin = Rc::new(crate::ffi::call::Origin { file: b.unit_id.file, desc: self.block_desc(b).into(), first_line: b.loc.body_first_line, line_count: b.loc.line_count });
        // Rust's, for a `Vec` result (15.4).
        // SAFETY: the generated tail defines it with this signature.
        let free_bytes = lib.symbol("__v2_free_bytes").map(|p| unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut u8, usize, usize)>(p) });
        let compiled = Compiled { tag, free, free_bytes, flush, origin, unit, def_line: 0 };
        Ok(exports
            .iter()
            .zip(codes)
            .map(|((name, sig, line), code)| {
                let f = NativeFn::compiled(lib, sig.clone(), code.expect("checked"), Compiled { def_line: *line, ..compiled.clone() });
                Export { name: name.clone(), value: Value::func(Callable::Native(Rc::new(f))), func: true }
            })
            .collect())
    }
}

/// The first copy of the program (5.15) that builds the block with this key holds it until it has; the others wait for that
/// here, then go on together, as what failed once needn't fail for one after the other.
fn turn(key: &str) -> Option<std::fs::File> {
    let mine = std::fs::File::create(crate::config::rundir::run_dir().ok()?.join(format!("turn-{key}"))).ok()?;
    if mine.try_lock().is_ok() {
        return Some(mine);
    }
    while mine.lock().is_err_and(|e| e.kind() == std::io::ErrorKind::Interrupted) {
        crate::engines::process::stop_if_interrupted();
    }
    None
}

/// The run's Go library (15.4): built once, at the first need, from every Go block with `@export`
/// of the files read by then.
pub(crate) struct GoGroup {
    units: HashMap<UnitId, GoPlace>,
}

/// A block's index in the run's Go library and its artifact (the library's path, the block's
/// exports), or the error it fails with.
type GoPlace = Result<(usize, Rc<Artifact>), Rc<ErrorValue>>;

/// A block of the run's Go library while the library is built.
struct GoUnit {
    block: Rc<EngineBlock>,
    index: usize,
    exports: Vec<ExportRow>,
    requires: Vec<String>,
    files: go::Unit,
}

/// A copy of an error kept from the Go library's build, without its place, which `raise` sets
/// where its block is reached: the same message and line, that reach's frames (15.4).
fn unplaced(e: &ErrorValue) -> ErrorValue {
    let mut n = e.clone();
    (n.span, n.trace) = Default::default();
    n
}

impl Interp {
    /// The local names of a block's inner `@import`s, read from its directives (13.7): the
    /// per-import functions of the run's Go library, which is generated before most of its blocks
    /// are reached.
    fn import_names(b: &EngineBlock) -> Vec<Rc<str>> {
        b.directives.imports.iter().flat_map(|imp| imp.names()).map(|(name, _)| name).collect()
    }

    /// A Go block's `// require:` lines (15.7), or a BuildError at the first one V2 can't read.
    fn require_lines(&self, b: &EngineBlock) -> Exec<Vec<String>> {
        go::requires(&b.body).map_err(|(line, why)| {
            let n = b.loc.body_first_line + line - 1;
            let col = self.sm.line_text(b.unit_id.file, n).chars().take_while(|c| c.is_whitespace()).count() as u32 + 1;
            let span = self.sm.span_at(b.unit_id.file, n, col).unwrap_or(b.tag.span);
            self.raise(flow("BuildError", format!("cannot read this require line: {why}")), span)
        })
    }

    /// Every Go block with `@export` of the program (15.4): of the files whose top level started
    /// and of those parsed at startup and not imported yet, in file order, then source order.
    fn go_library_blocks(&self) -> Vec<Rc<EngineBlock>> {
        let mut by_file: Vec<(u32, Vec<Rc<EngineBlock>>)> = self.files.iter().map(|(f, s)| (f.0, s.bodies.clone())).collect();
        by_file.extend(self.parsed_programs().into_iter().map(|(f, p)| (f.0, crate::engines::imports::every_block(&p))));
        by_file.sort_by_key(|(f, _)| *f);
        let go = |b: &EngineBlock| self.registry.canonical(&b.tag.text).is_some_and(|s| &*s.id == "go" && s.kind == crate::engines::spec::EngineKind::Compiled);
        by_file.into_iter().flat_map(|(_, bs)| bs).filter(|b| b.directives.exports.is_some() && go(b)).collect()
    }

    /// A Go block with `@export` reached (15.4): its exports, bound from the run's Go library.
    fn go_exports(&mut self, b: &Rc<EngineBlock>, tag: &'static str, routes: &[(Rc<str>, usize)]) -> Exec<Vec<Export>> {
        let group = self.go_group(b)?;
        let (i, art) = self.go_unit(&group, b)?;
        // 15.8 step 1: a damaged cached image, which dlopen refused (so no Go runtime is loaded),
        // rebuilds the library once.
        match self.bind_library(b, tag, &art, &art.path, routes, Some(i)) {
            Ok(exports) => Ok(exports),
            Err((_, true)) if art.cached && !art.fresh && !crate::ffi::lib::is_loaded(&art.path) => {
                let _ = std::fs::remove_dir_all(&art.entry);
                self.compiled.go = None;
                let group = self.go_group(b)?;
                let (i, art) = self.go_unit(&group, b)?;
                self.bind_library(b, tag, &art, &art.path, routes, Some(i)).map_err(|(why, _)| self.not_loaded(b, tag, why))
            }
            Err((why, _)) => Err(self.not_loaded(b, tag, why)),
        }
    }

    /// A block's place in the run's Go library, or its error.
    fn go_unit(&self, group: &GoGroup, b: &EngineBlock) -> Exec<(usize, Rc<Artifact>)> {
        match group.units.get(&b.unit_id) {
            Some(Ok((i, art))) => Ok((*i, art.clone())),
            Some(Err(e)) => Err(self.raise(Flow::Error(Rc::new(unplaced(e))), e.span.get().copied().unwrap_or(b.tag.span))),
            None => {
                let msg = format!("{} was read after this program's Go library was built, and Go loads once per process: import its file before the first Go block runs", self.block_name(b));
                Err(self.raise(flow("BuildError", msg), b.tag.span))
            }
        }
    }

    /// The run's Go library, built at the first need (15.4).
    fn go_group(&mut self, b: &EngineBlock) -> Exec<Rc<GoGroup>> {
        if let Some(g) = &self.compiled.go {
            return Ok(g.clone());
        }
        let g = Rc::new(self.build_go_group(b)?);
        self.compiled.go = Some(g.clone());
        Ok(g)
    }

    fn build_go_group(&mut self, reached: &EngineBlock) -> Exec<GoGroup> {
        let blocks = self.go_library_blocks();
        let mut units: HashMap<UnitId, GoPlace> = HashMap::new();
        // Each block's package; what can't be generated fails that block alone.
        let mut ready: Vec<GoUnit> = Vec::new();
        for (index, b) in blocks.iter().enumerate() {
            let defs = go::definitions(&b.body);
            let prepared = self.export_list(b, &defs).and_then(|e| Ok((e, self.require_lines(b)?)));
            let (exports, requires) = match prepared {
                Ok(p) => p,
                Err(Flow::Error(e)) => {
                    units.insert(b.unit_id, Err(e));
                    continue;
                }
                Err(other) => return Err(other),
            };
            let imports = Self::import_names(b);
            let named: Vec<(&str, &Sig)> = exports.iter().map(|(n, s, _, _)| (&**n, s)).collect();
            let imports: Vec<&str> = imports.iter().map(|i| &**i).collect();
            let files = go::unit(index, &b.body, &named, &imports);
            ready.push(GoUnit { block: b.clone(), index, exports, requires, files });
        }
        // Builds until one works: each failed build leaves out the blocks it blamed (go stops at a
        // package it can't load before it compiles the others), or, blaming none, fails them all.
        while !ready.is_empty() {
            match self.build_go_library(reached, &ready)? {
                Ok(lib) => {
                    cache::hold(&lib.entry);
                    for u in &ready {
                        let exports = u.exports.iter().map(|(n, s, _, line)| (n.clone(), s.clone(), *line)).collect();
                        let art = Rc::new(Artifact { path: lib.path.clone(), entry: lib.entry.clone(), cached: lib.cached, fresh: lib.fresh, library: true, exports });
                        units.insert(u.block.unit_id, Ok((u.index, art)));
                    }
                    ready.clear();
                }
                Err(failed) => {
                    let blamed = failed.iter().any(|(_, mine, _)| *mine);
                    for (unit, mine, e) in failed {
                        if mine || !blamed {
                            units.insert(unit, Err(e));
                        }
                    }
                    ready.retain(|u| !units.contains_key(&u.block.unit_id));
                }
            }
        }
        Ok(GoGroup { units })
    }

    /// One build of the run's Go library from `ready` (15.4, 15.6, 15.7): the library, or each
    /// block's BuildError and whether the error is that block's own.
    #[allow(clippy::type_complexity)]
    fn build_go_library(&mut self, reached: &EngineBlock, ready: &[GoUnit]) -> Exec<Result<Rc<Artifact>, Vec<(UnitId, bool, Rc<ErrorValue>)>>> {
        let at = reached.tag.span;
        // A built program's: `v2 build` compiled it from the same blocks (23.6).
        if self.carried {
            if let Some(f) = carried::lang_missing("go") {
                return Err(self.raise(f, at));
            }
            let path = carried::artifact("go", true).map_err(|f| self.raise(f, at))?;
            return Ok(Ok(Rc::new(Artifact { path, entry: PathBuf::new(), cached: false, fresh: true, library: true, exports: Vec::new() })));
        }
        let main = go::main_go(&ready.iter().map(|u| (u.index, u.exports.len())).collect::<Vec<_>>());
        let mut requires: Vec<String> = Vec::new();
        for r in ready.iter().flat_map(|u| u.requires.iter()) {
            if !requires.contains(r) {
                requires.push(r.clone());
            }
        }
        let module = go::go_mod("v2go", &requires);
        let rt = go::rt(&ready.iter().map(|u| u.files.trampolines.as_str()).collect::<String>(), &ready.iter().map(|u| u.files.callbacks.as_str()).collect::<String>());
        let mut extra = vec![("go.mod".to_string(), module.clone()), ("rt/rt.go".to_string(), rt.clone())];
        let mut prelude = format!("{main}\u{0}{module}\u{0}{rt}");
        let mut source = String::new();
        for u in ready {
            extra.push((format!("u{}/body.go", u.index), u.files.body.clone()));
            extra.push((format!("u{}/v2.go", u.index), u.files.generated.clone()));
            prelude.push_str(&format!("\u{0}{}", u.files.generated));
            source.push_str(&format!("{}\u{0}", u.files.body));
        }
        let gen = shims::Generated { source: main, header: None, extra, prelude, shim_lines: Vec::new(), import_lines: Vec::new(), file: "main.go", body_line: 1, gen_line: 0 };
        // 15.6's key: the library's.
        let (flags, command) = self.flags_and_command("go");
        let script = self.sm.file(reached.unit_id.file).path.clone();
        let dir = std::path::absolute(script.parent().unwrap_or(&script)).unwrap_or_default();
        let tail = compile_args(Lang::Go, true, &dir, &flags);
        let parts = cache::KeyParts { engine: "go", mode: "lib", command: command.as_deref(), flags: &tail, prelude: &gen.prelude, source: &source, ordinal: 0, headers: &[], crates: &[] };
        let k = cache::key(&parts);
        let (root, cached) = self.build_root(at, "")?;
        let name = cache::artifact_name(&k, true);
        let entry = root.join(&k);
        let art = |fresh: bool| Rc::new(Artifact { path: entry.join(&name), entry: entry.clone(), cached, fresh, library: true, exports: Vec::new() });
        if cache::held(&root, &k, &name).is_some() {
            return Ok(Ok(art(false)));
        }
        let engine = self.registry.resolve_tag("go").map_err(|f| self.raise(f, at))?;
        let Err((output, status)) = self.compile(reached, Lang::Go, &engine.argv, &root, &k, &gen, &tail, &name, None)? else {
            return Ok(Ok(art(true)));
        };
        // Each block's share of what go said: its own lines, else the whole failure.
        let mut failed = Vec::new();
        for u in ready {
            let (view, mine) = go_view(&output, u.index);
            let unit_gen = shims::Generated { source: String::new(), header: None, extra: Vec::new(), prelude: String::new(), shim_lines: u.files.shim_lines.clone(), import_lines: u.files.import_lines.clone(), file: "v2.go", body_line: 1, gen_line: 0 };
            let spans: Vec<(Rc<str>, Span)> = u.exports.iter().map(|(n, _, s, _)| (n.clone(), *s)).collect();
            if let Flow::Error(e) = self.build_error(&u.block, Lang::Go, &unit_gen, &spans, if mine { &view } else { &output }, status.clone()) {
                failed.push((u.block.unit_id, mine, e));
            }
        }
        Ok(Err(failed))
    }
}

/// The host API a library's `__v2_init` receives (15.4).
#[repr(C)]
struct HostApi {
    unit: u64,
    call: unsafe extern "C" fn(u64, *const c_char, *const c_char) -> *const c_char,
    last_error: unsafe extern "C" fn() -> *const c_char,
    /// Zig's panic handler (15.9): only Zig's declaration names it, so C's and Rust's generated
    /// text don't change.
    fatal: unsafe extern "C" fn(u64, *const u8, usize) -> !,
}

/// A loaded library's unit (15.8, 15.9): its inner imports' routes by local name, how many of
/// its calls are running, and its `__v2_flush` (due again when a reverse call returns, 16.7).
pub struct CompiledUnit {
    routes: HashMap<Rc<str>, usize>,
    active: std::cell::Cell<u32>,
    flush: &'static crate::ffi::call::FlushTarget,
}

thread_local! {
    /// The interpreter while a native call runs on this thread, and that call's place (15.9);
    /// null otherwise, and on every other thread.
    static ACTIVE: std::cell::Cell<(*mut Interp, Option<Span>)> = const { std::cell::Cell::new((std::ptr::null_mut(), None)) };
    static LAST_RESULT: std::cell::RefCell<Option<std::ffi::CString>> = const { std::cell::RefCell::new(None) };
    static LAST_ERROR: std::cell::RefCell<std::ffi::CString> = std::cell::RefCell::new(std::ffi::CString::default());
    /// `exit(code)` ran inside a reverse call: every native call on the way out re-raises it.
    static PENDING_EXIT: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
    /// A panic inside the interpreter during a reverse call, resumed once the native call returns.
    static PENDING_PANIC: std::cell::RefCell<Option<Box<dyn std::any::Any + Send>>> = const { std::cell::RefCell::new(None) };
    /// `PENDING_EXIT` or `PENDING_PANIC` may be set: a native call's way out checks this one
    /// flag (a plain thread-local with no destructor), not both.
    static PENDING_ANY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 15.9's `fatal`: a Zig panic, which can't unwind. What V2 and the libraries printed goes out,
/// the panic is printed as an uncaught ForeignError at the call (the function's frame at its
/// definition line, as a C++ exception's), and the run ends as a closed pipe ends it, with 1.
#[allow(unsafe_code)] // A library calls it, with a pointer.
unsafe extern "C" fn host_fatal(_unit: u64, message: *const u8, len: usize) -> ! {
    let text = if message.is_null() {
        String::new()
    } else {
        // SAFETY: the panic handler passes its message's pointer and length.
        String::from_utf8_lossy(unsafe { std::slice::from_raw_parts(message, len) }).into_owned()
    };
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut e = ErrorValue::new("ForeignError", text.as_str());
        e.lang = Some("zig".into());
        e.foreign_type = Some("panic".into());
        // SAFETY: the panic is inside that call.
        match unsafe { crate::ffi::crash::running() } {
            Some(call) => crate::ffi::crash::report(call, e),
            // Another thread (one the block started): no place; what V2 printed goes out as the
            // interrupt path writes it, from any thread (6.5).
            None => {
                crate::runtime::builtins::write_pending(std::time::Duration::from_millis(300));
                stderr!("v2: ForeignError: panic: {}\n", crate::syntax::span::shown_text(&text));
            }
        }
    }));
    crate::engines::process::exit_now(1)
}

fn set_last_error(text: &str) {
    let c = std::ffi::CString::new(text.replace('\0', "\\0")).unwrap_or_default();
    // A thread whose thread-locals are gone (a thread-exit destructor, C's exit()) keeps none.
    let _ = LAST_ERROR.try_with(|e| *e.borrow_mut() = c);
}

/// A value as JSON for compiled code (15.9 step 5): what can't go is a ConvertError (10.1),
/// a cycle (10.5) and nesting past 256 levels (10.1) included.
fn result_json(v: &Value) -> Result<String, String> {
    fn bad(v: &Value, open: &mut Vec<usize>) -> Option<String> {
        let (addr, kind) = match v {
            Value::Handle(_) => return Some("a handle cannot be returned to compiled code — convert it with to_data(h) first".into()),
            Value::Func(_) => return Some("a function cannot be returned to compiled code".into()),
            Value::Bytes(_) => return Some("bytes cannot be returned to compiled code: pass text".into()),
            Value::Error(_) => return Some("an error value cannot be returned to compiled code".into()),
            Value::Float(x) if !x.is_finite() => return Some("NaN and infinity have no JSON form".into()),
            Value::List(l) => (l.addr(), "a list"),
            Value::Dict(d) => (d.addr(), "a dict"),
            _ => return None,
        };
        if open.contains(&addr) {
            return Some(format!("cannot send {kind} that contains itself"));
        }
        if open.len() >= crate::codec::vep::MAX_DEPTH {
            return Some(format!("value nested deeper than {} levels", crate::codec::vep::MAX_DEPTH));
        }
        open.push(addr);
        // Items cloned out: no borrow is held while walking (5.11).
        let items: Vec<Value> = match v {
            Value::List(l) => l.borrow().clone(),
            Value::Dict(d) => d.borrow().values().cloned().collect(),
            _ => Vec::new(),
        };
        let found = items.iter().find_map(|x| bad(x, open));
        open.pop();
        found
    }
    if let Some(why) = bad(v, &mut Vec::new()) {
        return Err(format!("ConvertError: {why}"));
    }
    crate::codec::json::stringify(v, None).map_err(|f| match f {
        Flow::Error(e) => format!("{}: {}", crate::runtime::error::kind_text(&e), e.message),
        _ => "ConvertError: the value can't be returned to compiled code".to_string(),
    })
}

/// 15.9: compiled code calls a route of its unit by local name, with the arguments as a JSON
/// array; the result's JSON text (valid until the next call into V2 on this thread), or NULL
/// with `v2_last_error()` set.
#[allow(unsafe_code)] // A library calls it, with pointers.
unsafe extern "C" fn host_call(unit: u64, route: *const c_char, args: *const c_char) -> *const c_char {
    crate::ffi::crash::now(crate::ffi::crash::Stage::Reads);
    // Wrapped whole: no panic, not even a thread-local's, unwinds into C frames.
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match host_call_inner(unit, route, args) {
        Ok(p) => p,
        Err(text) => {
            set_last_error(&text);
            std::ptr::null()
        }
    }));
    crate::ffi::crash::now(crate::ffi::crash::Stage::Native);
    r.unwrap_or_else(|payload| {
        let _ = PENDING_PANIC.try_with(|p| *p.borrow_mut() = Some(payload));
        PENDING_ANY.set(true);
        set_last_error("V2 stopped with an internal error");
        std::ptr::null()
    })
}

#[allow(unsafe_code)] // It reads what they point at, and gets back the interpreter that is in the call.
fn host_call_inner(unit: u64, route: *const c_char, args: *const c_char) -> Result<*const c_char, String> {
    let wrong_thread = "V2 can only be called from the thread that called into this library, while that call is running";
    // A thread whose thread-locals are being destroyed (a thread-exit destructor, or C's exit()
    // running atexit handlers) is ending: it is never in a call V2 can serve.
    let Ok((it, at)) = ACTIVE.try_with(|a| a.get()) else { return Err(wrong_thread.into()) };
    let ending = LAST_RESULT.try_with(|_| ()).is_err() || LAST_ERROR.try_with(|_| ()).is_err() || PENDING_PANIC.try_with(|_| ()).is_err();
    if it.is_null() || ending {
        return Err(wrong_thread.into());
    }
    if PENDING_EXIT.with(|e| e.get()).is_some() {
        return Err("exit() was called".into());
    }
    // After an internal error V2's state can't be trusted: nothing more runs until it reaches
    // the top (exit 101).
    if PENDING_PANIC.with(|p| p.borrow().is_some()) {
        return Err("V2 stopped with an internal error".into());
    }
    // SAFETY: the interpreter that set ACTIVE is inside a native call on this thread, holding no
    // borrow of its state across it (15.9's "why this is sound"); this is the only access.
    let it: &mut Interp = unsafe { &mut *it };
    let Some(u) = it.compiled.units.get(unit as usize) else { return Err(wrong_thread.into()) };
    if u.active.get() == 0 {
        return Err(wrong_thread.into());
    }
    if route.is_null() {
        return Err("a call with no name".into());
    }
    // SAFETY: NUL-terminated strings from the generated wrappers.
    let name = unsafe { std::ffi::CStr::from_ptr(route) }.to_string_lossy().into_owned();
    let Some(&n) = u.routes.get(name.as_str()) else { return Err(format!("'{name}' is not imported by this block")) };
    let flush = u.flush;
    let pos = if args.is_null() {
        Vec::new()
    } else {
        // Bytes that aren't UTF-8 are a ConvertError, never replaced (0.1, 15.4).
        // SAFETY: NUL-terminated too: a wrapper's copy (Rust, Go), the text a C or C++ block gave its import, or a Zig
        // block's, whose type (`[:0]const u8`) has the 0.
        let text = unsafe { std::ffi::CStr::from_ptr(args) }.to_str().map_err(|e| format!("ConvertError: args_json is not valid UTF-8 (at byte {})", e.valid_up_to()))?;
        match crate::codec::json::parse_compiled(text) {
            Ok(Value::List(l)) => l.borrow().clone(),
            Ok(_) => return Err("ConvertError: args_json must be a JSON array".into()),
            Err(why) => return Err(format!("ConvertError: args_json {why}")),
        }
    };
    crate::ffi::crash::now(crate::ffi::crash::Stage::V2);
    let at = at.expect("a native call's place");
    if it.xdepth >= crate::engines::session::MAX_XDEPTH {
        return Err(format!("RecursionError: cross-language call depth limit ({}) exceeded", crate::engines::session::MAX_XDEPTH));
    }
    it.xdepth += 1;
    let r = it.call_route(n, pos, Vec::new(), at);
    it.xdepth -= 1;
    // Back to native code: what V2 and the libraries it called printed goes out now, and what
    // this library prints next is due again before V2's next write (16.7, DOCS 4.6).
    it.out.flush_or_stop();
    crate::ffi::call::back_in(flush);
    crate::ffi::call::mark_due(Some(flush));
    match r {
        Ok(v) => {
            let text = result_json(&v)?;
            let c = std::ffi::CString::new(text).map_err(|_| "ConvertError: the result holds a NUL character".to_string())?;
            Ok(LAST_RESULT.with(|r| r.borrow_mut().insert(c).as_ptr()))
        }
        Err(Flow::Exit(code)) => {
            PENDING_EXIT.with(|e| e.set(Some(code)));
            PENDING_ANY.set(true);
            Err("exit() was called".into())
        }
        Err(Flow::Error(e)) => Err(format!("{}: {}", crate::runtime::error::kind_text(&e), e.message)),
        Err(_) => Err("Error: the call ended early".into()),
    }
}

/// The interpreter a native call on this thread runs in, and that call's place (15.9): what an
/// `extern` callback calls (16.9). `None` on another thread, or with no native call running.
pub(crate) fn active() -> Option<(*mut Interp, Span)> {
    let (it, at) = ACTIVE.try_with(|a| a.get()).ok()?;
    if it.is_null() {
        return None;
    }
    Some((it, at?))
}

/// A panic inside an `extern` callback (16.9): resumed once the native call returns, as a
/// reverse call's is.
pub(crate) fn pend_panic(payload: Box<dyn std::any::Any + Send>) {
    let _ = PENDING_PANIC.try_with(|p| *p.borrow_mut() = Some(payload));
    let _ = PENDING_ANY.try_with(|a| a.set(true));
}

extern "C" fn host_last_error() -> *const c_char {
    LAST_ERROR.try_with(|e| e.borrow().as_ptr()).unwrap_or(c"".as_ptr())
}

impl Interp {
    /// Around a native call (15.9): ACTIVE points at this interpreter and the compiled unit
    /// counts the call; afterwards a pending exit or panic from a reverse call goes on.
    pub(crate) fn native_call_scope<T>(&mut self, unit: Option<usize>, at: Span, call: impl FnOnce() -> T) -> Result<T, Flow> {
        let me: *mut Interp = self;
        let outer = ACTIVE.with(|a| a.replace((me, Some(at))));
        if let Some(u) = unit.and_then(|u| self.compiled.units.get(u)) {
            u.active.set(u.active.get() + 1);
        }
        let r = call();
        if let Some(u) = unit.and_then(|u| self.compiled.units.get(u)) {
            u.active.set(u.active.get() - 1);
        }
        ACTIVE.with(|a| a.set(outer));
        if !PENDING_ANY.replace(false) {
            return Ok(r);
        }
        if let Some(payload) = PENDING_PANIC.with(|p| p.borrow_mut().take()) {
            std::panic::resume_unwind(payload);
        }
        if let Some(code) = PENDING_EXIT.with(|e| e.take()) {
            return Err(Flow::Exit(code));
        }
        Ok(r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gcc_lines_parse() {
        assert_eq!(parse_gcc_line("__v2_body:3:9: error: 'y' undeclared (first use in this function)"), Some((false, 3, Some(9), "error", "'y' undeclared (first use in this function)")));
        assert_eq!(parse_gcc_line("__v2_gen:2: warning: unused"), Some((true, 2, None, "warning", "unused")));
        assert_eq!(parse_gcc_line("__v2_body:1:1: fatal error: nope.h: No such file or directory"), Some((false, 1, Some(1), "fatal error", "nope.h: No such file or directory")));
        assert_eq!(parse_gcc_line("__v2_body: In function 'f':"), None);
        assert_eq!(parse_gcc_line("/usr/bin/ld: unit.o: undefined reference to `sqrt'"), None);
    }

    #[test]
    fn other_lines_and_columns() {
        assert_eq!(other_diagnostic("/usr/bin/ld: unit.o: in function `f':"), None);
        assert_eq!(other_diagnostic("unit.c:(.text+0x9): undefined reference to `missing_fn'"), Some(("error", "undefined reference to `missing_fn'")));
        assert_eq!(other_diagnostic("/usr/bin/ld: cannot find -lnope: No such file or directory"), Some(("error", "/usr/bin/ld: cannot find -lnope: No such file or directory")));
        assert_eq!(other_diagnostic("/usr/include/x.h:3:1: error: unknown type name 'foo'"), Some(("error", "/usr/include/x.h:3:1: error: unknown type name 'foo'")));
        assert_eq!(other_diagnostic("bar.c:(.text+0x5): undefined reference to `baz'"), Some(("error", "bar.c:(.text+0x5): undefined reference to `baz'")));
        assert_eq!(other_diagnostic("/usr/bin/ld: final link failed: No space left on device"), Some(("error", "/usr/bin/ld: final link failed: No space left on device")));
        assert_eq!(other_diagnostic("/usr/bin/ld: skipping incompatible ./libx.a when searching for -lx"), None);
        assert_eq!(other_diagnostic("    4 |     return x * y;"), None);
        // gcc counts bytes: `ż` and `ó` are two each.
        assert_eq!(char_col("const char* s = \"żó\"; nope", 26), 24);
        assert_eq!(char_col("abc", 2), 2);
        assert_eq!(char_col("abc", 99), 4);
    }

    #[test]
    fn go_lines_of_old_and_new_go() {
        // Go 1.27 prints a `//line` file name under its package folder, Go 1.21 as it is (6.3's
        // CI); a line under another block's header, or naming another block's file, isn't this
        // block's; the body's lines come back from `go::LINE_BASE` on.
        for out in ["# v2go/u1\nu1/__v2_body_1:8:12: undefined: x\n", "# v2go/u1\n__v2_body_1:8:12: undefined: x\n", "__v2_body_1:8:12: undefined: x\n"] {
            let (view, mine) = go_view(out, 1);
            assert!(mine, "{out}");
            assert_eq!(view, "__v2_body:8:12: undefined: x\n");
            assert!(!go_view(out, 0).1, "{out}");
            let d = go_diagnostics(&view, "a\nb\n    return x + y\n", false);
            assert!(matches!(d[0].0, Place::Body(3, Some(12))), "{out}");
            assert_eq!(d[0].2, "undefined: x");
        }
        // cgo's gcc lines for a block's preamble, and lines under its header.
        let (view, mine) = go_view("# v2go/u2\ncgo: \ngcc errors for preamble:\nu2/body.go:6:11: fatal error: x.h: No such file\n    6 | // #include <x.h>\n      |           ^~~\n", 2);
        assert!(mine);
        let d = go_diagnostics(&view, "// #include <x.h>\n", false);
        assert_eq!(d.len(), 1, "{:?}", d.iter().map(|x| &x.2).collect::<Vec<_>>());
        assert!(matches!(d[0].0, Place::Body(1, _)) && d[0].1 == "fatal error" && d[0].2 == "x.h: No such file");
    }

    #[test]
    fn rustc_diagnostics_of_old_and_new_rustc() {
        // rustc 1.70 and later tag diagnostics with `$message_type`; 1.56 (the oldest V2 takes)
        // doesn't, and its future-incompat and artifact lines are no diagnostics either way.
        let gen = shims::Generated { source: String::new(), header: None, extra: Vec::new(), prelude: String::new(), shim_lines: Vec::new(), import_lines: Vec::new(), file: "lib.rs", body_line: 1, gen_line: 10 };
        let span = r#"[{"file_name":"lib.rs","line_start":3,"column_start":5,"is_primary":true}]"#;
        let new = format!(r#"{{"$message_type":"diagnostic","message":"cannot find value `x`","level":"error","spans":{span},"children":[]}}"#);
        let old = format!(r#"{{"message":"cannot find value `x`","code":null,"level":"error","spans":{span},"children":[],"rendered":"error"}}"#);
        let other = r#"{"artifact":"/b/lib.so","emit":"link"}"#;
        for line in [new, old] {
            let found = rustc_diagnostics(&format!("{line}\n{other}\n"), &gen, 9, |_| None);
            assert_eq!(found.len(), 1, "{line}");
            assert!(matches!(found[0].0, Place::Body(3, Some(5))) && found[0].1 == "error" && found[0].2 == "cannot find value `x`");
        }
        // The types, a name's `use` and its spelling stand beside the message.
        for (message, label, help, new, want) in [
            ("mismatched types", "expected `String`, found `&str`", "try using a conversion method", ".to_string()", "mismatched types: expected `String`, found `&str`"),
            ("cannot find value `ys` in this scope", "not found in this scope", "a local variable with a similar name exists", "xs", "cannot find value `ys` in this scope — a local variable with a similar name exists: xs"),
            ("cannot find type `HashMap` in this scope", "not found in this scope", "consider importing this struct", "use std::collections::HashMap;\n\n", "cannot find type `HashMap` in this scope — consider importing this struct: use std::collections::HashMap;"),
            ("expected one of `.` or `;`, found `}`", "expected one of `.` or `;`", "", "", "expected one of `.` or `;`, found `}`"),
        ] {
            let child = serde_json::json!({"level": "help", "message": help, "spans": [{"suggested_replacement": new}]});
            let line = serde_json::json!({"message": message, "level": "error", "spans": [{"file_name": "lib.rs", "line_start": 3, "column_start": 5, "is_primary": true, "label": label}], "children": [child]});
            assert_eq!(rustc_diagnostics(&line.to_string(), &gen, 9, |_| None)[0].2, want);
        }
    }

    /// Where nothing but the body's and the generated part's lines counts.
    fn lines_of(file: &'static str, body_line: u32, gen_line: u32) -> shims::Generated {
        shims::Generated { source: String::new(), header: None, extra: Vec::new(), prelude: String::new(), shim_lines: vec![(40, 44, 0)], import_lines: Vec::new(), file, body_line, gen_line }
    }

    /// Diagnostics as text: `5:9 error: …` at a place in the body, `g3` in the generated part, `-` nowhere.
    fn shown(found: Vec<(Place, String, String)>) -> Vec<String> {
        let at = |p: Place| match p {
            Place::Body(n, col) => col.map_or(n.to_string(), |c| format!("{n}:{c}")),
            Place::Gen(n) => format!("g{n}"),
            Place::Other => "-".to_string(),
        };
        found.into_iter().map(|(p, severity, message)| format!("{} {severity}: {message}", at(p))).collect()
    }

    #[test]
    fn an_error_in_a_header_is_at_the_line_that_led_there() {
        // 15.7: its `#include`, or the use of its template, macro or inline function, as gcc and clang tell it.
        let c = "#include <stdio.h>\n#include \"p/outer.h\"\nint f(int n) {\n    return OUTER(n);\n}\n";
        let gcc = "In file included from p/outer.h:1,
                 from __v2_body:2:
p/inner.h: In function 'inner':
p/inner.h:1:33: error: 'nothere' undeclared (first use in this function)
    1 | static int inner(void) { return nothere; }
      |                                 ^~~~~~~
p/inner.h:1:33: note: each undeclared identifier is reported only once for each function it appears in
p/outer.h: In function 'outer':
p/outer.h:2:33: error: 'nothere2' undeclared (first use in this function)
__v2_body: In function 'f':
p/outer.h:3:23: error: 'undefined_in_macro' undeclared (first use in this function)
    3 | #define OUTER(x) (x + undefined_in_macro)
__v2_body:4:12: note: in expansion of macro 'OUTER'
";
        assert_eq!(shown(gcc_diagnostics(gcc, &lines_of("unit.c", 1, 0), c)), [
            "2 error: p/inner.h:1:33: 'nothere' undeclared (first use in this function)",
            "- note: p/inner.h:1:33: note: each undeclared identifier is reported only once for each function it appears in",
            "2 error: p/outer.h:2:33: 'nothere2' undeclared (first use in this function)",
            "4:12 error: p/outer.h:3:23: 'undefined_in_macro' undeclared (first use in this function)",
            "4:12 note: in expansion of macro 'OUTER'",
        ]);
        let clang = "In file included from __v2_body:2:
In file included from ./p/outer.h:1:
./p/inner.h:1:33: error: use of undeclared identifier 'nothere'
    1 | static int inner(void) { return nothere; }
      |                                 ^~~~~~~
In file included from __v2_body:2:
./p/outer.h:2:33: error: use of undeclared identifier 'nothere2'
__v2_body:4:12: error: use of undeclared identifier 'undefined_in_macro'
./p/outer.h:3:23: note: expanded from macro 'OUTER'
3 errors generated.
";
        assert_eq!(shown(gcc_diagnostics(clang, &lines_of("unit.c", 1, 0), c)), [
            "2 error: ./p/inner.h:1:33: use of undeclared identifier 'nothere'",
            "2 error: ./p/outer.h:2:33: use of undeclared identifier 'nothere2'",
            "4:12 error: use of undeclared identifier 'undefined_in_macro'",
            "- note: ./p/outer.h:3:23: note: expanded from macro 'OUTER'",
        ]);
        let cpp = "#include \"p/sub.h\"\nstruct P { int a; };\ntemplate <class T> int mine(T t) {\n    return both(t);\n}\nint f(int n) {\n    return mine(P{n});\n}\nint g(int n) {\n    return both(n);\n}\n";
        let gcc = "In file included from __v2_body:1:
p/sub.h: In instantiation of 'int both(T) [with T = int]':
__v2_body:10:16:   required from here
p/sub.h:2:14: error: request for member 'x' in 't', which is of non-class type 'int'
p/sub.h: In instantiation of 'int both(T) [with T = P]':
__v2_body:4:16:   required from 'int mine(T) [with T = P]'
__v2_body:7:16:   required from here
p/sub.h:2:14: error: 'struct P' has no member named 'x'
    2 |     return t.x;
      |            ~~^
";
        assert_eq!(shown(gcc_diagnostics(gcc, &lines_of("unit.cpp", 1, 0), cpp)), [
            "10:16 error: p/sub.h:2:14: request for member 'x' in 't', which is of non-class type 'int'",
            "7:16 error: p/sub.h:2:14: 'struct P' has no member named 'x'",
        ]);
        let clang = "In file included from __v2_body:1:
./p/sub.h:2:14: error: no member named 'x' in 'P'
    2 |     return t.x;
__v2_body:4:12: note: in instantiation of function template specialization 'both<P>' requested here
    4 |     return both(t);
__v2_body:7:12: note: in instantiation of function template specialization 'mine<P>' requested here
In file included from __v2_body:1:
./p/sub.h:2:13: error: member reference base type 'int' is not a structure or union
__v2_body:10:12: note: in instantiation of function template specialization 'both<int>' requested here
2 errors generated.
";
        assert_eq!(shown(gcc_diagnostics(clang, &lines_of("unit.cpp", 1, 0), cpp)), [
            "7:12 error: ./p/sub.h:2:14: no member named 'x' in 'P'",
            "4:12 note: in instantiation of function template specialization 'both<P>' requested here",
            "7:12 note: in instantiation of function template specialization 'mine<P>' requested here",
            "10:12 error: ./p/sub.h:2:13: member reference base type 'int' is not a structure or union",
            "10:12 note: in instantiation of function template specialization 'both<int>' requested here",
        ]);
        let inlined = "In file included from /usr/include/fcntl.h:342,
                 from __v2_body:1:
In function 'open',
    inlined from 'deep' at __v2_body:3:12,
    inlined from 'f' at __v2_body:6:12:
/usr/include/bits/fcntl2.h:52:11: error: call to '__open_missing_mode' declared with attribute error: open with O_CREAT needs 3 arguments
";
        let c = "#include <fcntl.h>\nstatic int deep(const char* p) {\n    return open(p, O_CREAT);\n}\nint f(const char* p) {\n    return deep(p);\n}\n";
        assert_eq!(shown(gcc_diagnostics(inlined, &lines_of("unit.c", 1, 0), c)), ["3:12 error: /usr/include/bits/fcntl2.h:52:11: call to '__open_missing_mode' declared with attribute error: open with O_CREAT needs 3 arguments"]);
        // gcc gives a chain only as far as it hasn't said it before.
        let again = "In file included from p/outer.h:1,
                 from __v2_body:2:
./p/first.h:1:33: error: 'nothere1' undeclared (first use in this function)
In file included from p/outer.h:2:
./p/second.h: In function 'second':
./p/second.h:1:34: error: 'nothere2' undeclared (first use in this function)
";
        assert_eq!(shown(gcc_diagnostics(again, &lines_of("unit.c", 1, 0), c)), [
            "2 error: ./p/first.h:1:33: 'nothere1' undeclared (first use in this function)",
            "2 error: ./p/second.h:1:34: 'nothere2' undeclared (first use in this function)",
        ]);
        // clang names a template's use at its first error only; gcc's next function is another place.
        let two = "In file included from __v2_body:1:
./p/sub.h:2:13: error: no member named 'x' in 'P'
__v2_body:7:12: note: in instantiation of function template specialization 'both<P>' requested here
In file included from __v2_body:1:
./p/sub.h:3:13: error: no member named 'y' in 'P'
";
        assert_eq!(shown(gcc_diagnostics(two, &lines_of("unit.cpp", 1, 0), cpp)), [
            "7:12 error: ./p/sub.h:2:13: no member named 'x' in 'P'",
            "7:12 note: in instantiation of function template specialization 'both<P>' requested here",
            "7:12 error: ./p/sub.h:3:13: no member named 'y' in 'P'",
        ]);
        let late = "In file included from __v2_body:1:
p/sub.h: In instantiation of 'int both(T) [with T = P]':
__v2_body:7:16:   required from here
p/sub.h:2:9: error: unused variable 'y' [-Werror=unused-variable]
p/sub.h: In function 'int maybe(int)':
p/sub.h:7:15: error: 'x' is used uninitialized [-Werror=uninitialized]
cc1plus: all warnings being treated as errors
";
        assert_eq!(shown(gcc_diagnostics(late, &lines_of("unit.cpp", 1, 0), cpp)), [
            "7:16 error: p/sub.h:2:9: unused variable 'y' [-Werror=unused-variable]",
            "1 error: p/sub.h:7:15: 'x' is used uninitialized [-Werror=uninitialized]",
        ]);
        // clang's other words for a template's use; gcc's for one of a default argument.
        let deduced = "In file included from __v2_body:1:
/usr/include/c++/16/tuple:2478:21: error: static assertion failed due to requirement '5UL < sizeof...(_Types)': tuple index must be in range
/usr/include/c++/16/bits/utility.h:89:5: note: in instantiation of template class 'std::tuple_element<5, std::tuple<int, int>>' requested here
__v2_body:7:12: note: while substituting deduced template arguments into function template 'get' [with __i = 5, _Elements = <int, int>]
/usr/include/c++/16/tuple:2478:25: note: expression evaluates to '5 < 2'
";
        assert_eq!(shown(gcc_diagnostics(deduced, &lines_of("unit.cpp", 1, 0), cpp))[0], "7:12 error: /usr/include/c++/16/tuple:2478:21: static assertion failed due to requirement '5UL < sizeof...(_Types)': tuple index must be in range");
        let default = "In file included from __v2_body:1:
p/sub.h: In function 'int count_of(T, int) [with T = double]':
p/sub.h:4:49: error: 'size' is not a member of 'double'
__v2_body:10:20: note:   when instantiating default argument for call to 'int count_of(T, int) [with T = double]'
";
        assert_eq!(shown(gcc_diagnostics(default, &lines_of("unit.cpp", 1, 0), cpp))[0], "10:20 error: p/sub.h:4:49: 'size' is not a member of 'double'");
        // A template of V2's own, at the wrapper that uses it.
        let own = "__v2_gen: In instantiation of 'char* __v2_text(T) [with T = K]':\n__v2_gen:41:20:   required from here\n__v2_gen:12:9: error: no match for 'operator<<'\n";
        assert_eq!(shown(gcc_diagnostics(own, &lines_of("unit.cpp", 1, 0), cpp)), ["g41 error: no match for 'operator<<'"]);
    }

    #[test]
    fn an_error_in_a_crate_or_a_module_is_at_the_line_that_names_it() {
        let rustc = |message: &str, spans: serde_json::Value| serde_json::json!({"message": message, "level": "error", "spans": spans, "children": []}).to_string();
        let gen = lines_of("lib.rs", 1, 10);
        let names = |file: &str| file.starts_with("/p/bad/").then_some(2);
        let own = serde_json::json!([{"file_name": "/p/bad/src/lib.rs", "line_start": 2, "column_start": 9, "is_primary": true}]);
        assert_eq!(shown(rustc_diagnostics(&rustc("cannot find value `nope`", own), &gen, 9, names)), ["2 error: /p/bad/src/lib.rs:2:9: cannot find value `nope`"]);
        let far = serde_json::json!([{"file_name": "/r/far/src/lib.rs", "line_start": 2, "column_start": 9, "is_primary": true}]);
        assert_eq!(shown(rustc_diagnostics(&rustc("cannot find value `nope`", far), &gen, 9, names)), ["- error: /r/far/src/lib.rs:2:9: cannot find value `nope`"]);
        // In a macro: at its use in the block. The standard library's files aren't named.
        let used = |file: &str| serde_json::json!([{"file_name": file, "line_start": 3, "column_start": 5, "is_primary": true, "expansion": {"span": {"file_name": "lib.rs", "line_start": 4, "column_start": 7, "is_primary": false}}}]);
        assert_eq!(shown(rustc_diagnostics(&rustc("mismatched types", used("/p/bad/src/lib.rs")), &gen, 9, names)), ["4:7 error: /p/bad/src/lib.rs:3:5: mismatched types"]);
        for std in ["/rustc/4a2/library/core/src/macros/mod.rs", "/h/.rustup/toolchains/stable/lib/rustlib/src/rust/library/core/src/macros/mod.rs"] {
            assert_eq!(shown(rustc_diagnostics(&rustc("mismatched types", used(std)), &gen, 9, names)), ["4:7 error: mismatched types"]);
        }
    }

    #[test]
    fn a_failed_link_gives_the_linker_s_reason() {
        // 15.7: not the command line, whose flags may hold a linker's words.
        let ld = "/usr/bin/ld: /tmp/cc1.o: in function `f':\nunit.c:(.text+0x9): undefined reference to `crc32'\n/usr/bin/ld: unit.c:(.text+0x29): undefined reference to `crc32'\ncollect2: error: ld returned 1 exit status\n";
        assert_eq!(shown(gcc_diagnostics(ld, &lines_of("unit.c", 1, 0), "a\n")), ["- error: undefined reference to `crc32'", "- error: collect2: error: ld returned 1 exit status"]);
        let child = |m: &str| serde_json::json!({"message": m, "level": "note", "spans": []});
        let children = [child(" \"cc\" \"-Wl,--no-undefined-version\" \"-m64\" \"/tmp/a.o\""), child("rust-lld: error: unable to find library -lnosuch\ncollect2: error: ld returned 1 exit status\n")];
        let rustc = serde_json::json!({"message": "linking with `cc` failed: exit status: 1", "level": "error", "spans": [], "children": children}).to_string();
        assert_eq!(shown(rustc_diagnostics(&rustc, &lines_of("lib.rs", 1, 10), 9, |_| None)), ["- error: linking with `cc` failed: rust-lld: error: unable to find library -lnosuch", "- note: collect2: error: ld returned 1 exit status"]);
        let go = "# v2prog\n/go/link: running gcc failed: exit status 1\n/usr/bin/gcc -m64 -Wl,--no-undefined -o $WORK/b001/exe/a.out /tmp/go.o\n/usr/bin/ld: warning: x.o: missing .note.GNU-stack section\n/usr/bin/ld: cannot find -lnosuch: No such file or directory\ncollect2: error: ld returned 1 exit status\n";
        assert_eq!(shown(go_diagnostics(go, "a\n", true)), ["- error: /go/link: running gcc failed: /usr/bin/ld: cannot find -lnosuch: No such file or directory", "- note: /usr/bin/ld: warning: x.o: missing .note.GNU-stack section", "- note: collect2: error: ld returned 1 exit status"]);
        // An older Go links the C part by itself first.
        let go = "# v2prog\n/usr/bin/ld: $WORK/b001/_x002.o: in function `_cgo_5a1f_Cfunc_nope':\n/tmp/go-build/cgo-gcc-prolog:49: undefined reference to `nope'\ncollect2: error: ld returned 1 exit status\n";
        assert_eq!(shown(go_diagnostics(go, "a\n", true)), ["- error: undefined reference to `nope'", "- error: collect2: error: ld returned 1 exit status"]);
        // The assembler names the disk first and then the file that it couldn't make.
        let gas = "/tmp/ccA.s: Assembler messages:\n/tmp/ccA.s: Fatal error: can't write 64 bytes to section .text of /tmp/ccB.o: 'No space left on device'\n/tmp/ccA.s: Fatal error: /tmp/ccB.o: No such file or directory\n";
        assert_eq!(shown(gcc_diagnostics(gas, &lines_of("unit.c", 1, 0), "a\n"))[0], "- fatal error: /tmp/ccA.s: Fatal error: can't write 64 bytes to section .text of /tmp/ccB.o: 'No space left on device'");
        for full in ["linking with `cc` failed: collect2: fatal error: ld terminated with signal 7 [Bus error], core dumped", "/usr/bin/ld: final link failed: No space left on device", "unable to write \"/h/.cache/zig/b/builtin.zig\": NoSpaceLeft", "v2go: write v2.h: no space left on device"] {
            assert!(disk_full(full), "{full}");
        }
        assert!(!disk_full("expected type 'error{Full}![]u8', found 'error{NoSpaceLeft}![]u8'"));
    }

    #[test]
    fn go_and_zig_errors_in_other_files() {
        let go = whole_paths("# v2go/u0\nIn file included from u0/body.go:6:\n../../p/x.h: In function 'bad':\n../../p/x.h:2:12: error: 'missing_name' undeclared (first use in this function)\n    2 |     return missing_name;\n../../p/x.h:2:12: note: each undeclared identifier is reported only once\n", Path::new("/h/cache/.tmp-1"));
        assert_eq!(shown(go_diagnostics(&go_view(&go, 0).0, "// #include \"/h/p/x.h\"\n", false)), ["1 error: /h/p/x.h:2:12: 'missing_name' undeclared (first use in this function)", "- note: /h/p/x.h:2:12: note: each undeclared identifier is reported only once"]);
        // zig's trace after an error and its notes goes outwards; its linker names a line too, by a whole path or not.
        let body = "const std = @import(\"std\");\nfn show(n: i64) void {\n    std.debug.print(\"{s}\", .{n});\n}\n";
        let zig = "/z/std/fmt.zig:9:5: error: invalid format string 's' for type 'i64'\n    @compileError(\"x\");\n    ^~~~\n/z/std/fmt.zig:3:1: note: called here\nreferenced by:\n    print: /z/std/debug.zig:3:39\n    show: unit.zig:3:20\n    f: unit.zig:9:9\n";
        assert_eq!(shown(zig_diagnostics(zig, &lines_of("unit.zig", 1, 6), body)), ["3:20 error: /z/std/fmt.zig:9:5: invalid format string 's' for type 'i64'", "- note: /z/std/fmt.zig:3:1: note: called here"]);
        let missing = "nope.zig:1:1: error: unable to load \"nope.zig\": FileNotFound\nunit.zig:1:19: note: file imported here\nconst x = @import(\"nope.zig\");\n                  ^~~~~~~~~~\n";
        assert_eq!(shown(zig_diagnostics(missing, &lines_of("unit.zig", 1, 6), body)), ["1:19 error: nope.zig:1:1: unable to load \"nope.zig\": FileNotFound"]);
        for by in ["unit.zig:3", "unit.zig:3 (/h/.tmp-1/unit.zig:3)"] {
            let ld = format!("error: ld.lld: undefined symbol: crc32\n    note: referenced by {by}\n    note:               unit.o:(start.main)\n");
            assert_eq!(shown(zig_diagnostics(&ld, &lines_of("unit.zig", 1, 6), body)), ["3 error: ld.lld: undefined symbol: crc32"]);
        }
    }

    #[test]
    fn where_a_program_stopped() {
        // 15.5: Go's panic, its last where one follows another, and what its runtime gives up at; not a trace that the program prints.
        let trace = "goroutine 1 [running]:\nmain.third(...)\n\tv2prog/__v2_body:8\nmain.main()\n\tv2prog/__v2_body:11 +0xa\n\ngoroutine 5 [select]:\nmain.other()\n\t__v2_body:20 +0x1\n";
        assert_eq!(go_stopped(&format!("panic: index out of range [2] with length 2\n\n{trace}")), Some(3));
        assert_eq!(go_stopped(&format!("fatal error: all goroutines are asleep - deadlock!\n\n{}", trace.replace("v2prog/", ""))), Some(3));
        assert_eq!(go_stopped(&format!("panic: a\n\ngoroutine 1 [running]:\n\t__v2_body:9\n\npanic: b\n\n{trace}")), Some(3));
        assert_eq!(go_stopped(&format!("caught\n{trace}")), None);
        // Rust's words before 1.73 and now, with other words of the kind in the message.
        assert_eq!(rust_stopped("\nthread 'main' (7) panicked at main.rs:4:18:\nindex out of bounds\n"), Some((4, 18)));
        assert_eq!(rust_stopped("thread 'main' panicked at 'two\nlines', main.rs:2:64\nnote: run with\n"), Some((2, 64)));
        assert_eq!(rust_stopped("thread 'main' panicked at main.rs:2:1:\nthey panicked at the disco', main.rs:9:9\n"), Some((2, 1)));
        assert_eq!(rust_stopped("thread 'main' panicked at 'it panicked at the disco', main.rs:2:64\n"), Some((2, 64)));
        assert_eq!(rust_stopped("thread '<unnamed>' panicked at main.rs:2:1:\na\nthread 'main' panicked at /p/x/src/lib.rs:2:1:\nno\n"), None);
        assert_eq!(assert_failed("prog: __v2_body:3: main: Assertion `n == 4' failed.\n"), Some(3));
        assert_eq!(assert_failed("prog: /p/x.h:3: f: Assertion `n == 4' failed.\n"), None);
    }

    #[test]
    fn a_refused_export_says_what_to_write() {
        // One fix: the reason's own, or what V2 takes.
        for why in ["'f' has several definitions: write a wrapper with a name of its own", "'f' can't be exported: parameter 1 has type S: put #[repr(C)] above it", "'f' can't be exported: it returns 2 values; return one (and an error)", "'f' can't be exported: name parameter 1 to export it", "'f' can't be exported: unknown type 'mystery' — declare it with a typedef", "'f' can't be exported: parameter 1: a callback must be callconv(.c)", "'f' can't be exported: struct P is declared without its fields, so it can only be pointed at: declare its fields, as in struct point { int x; int y; };"] {
            assert_eq!(with_a_fix(why.into()), why);
        }
        for why in ["cannot read the signature of 'f'", "'f' can't be exported: it is generic", "'f' can't be exported: parameter 1 has unsupported type std::name_of<int>", "'f' can't be exported: parameter 1: a callback's parameter type &str isn't a number, bool or #[repr(C)] struct"] {
            assert_eq!(with_a_fix(why.into()), format!("{why} — write a wrapper that takes and returns numbers, bool, text, lists of numbers or structs, or JSON text"));
        }
    }

    #[test]
    fn command_lines_put_user_flags_after_the_source() {
        let args = compile_args(Lang::C, true, Path::new("/proj"), &["-O3".into(), "-lfoo".into()]);
        assert_eq!(args.join(" "), "-std=gnu11 -O2 -shared -fPIC -fvisibility=hidden -Wl,--no-undefined -I/proj -Xlinker -rpath -Xlinker $ORIGIN/beside:/proj {src} -O3 -lfoo -o {out} -lm");
        assert_eq!(compile_args(Lang::C, false, Path::new("/proj"), &[]).join(" "), "-std=gnu11 -O2 -I/proj {src} -o {out} -lm");
        // C++: the c row with -std=gnu++17 and no -lm (15.7).
        assert_eq!(compile_args(Lang::Cpp, false, Path::new("/proj"), &[]).join(" "), "-std=gnu++17 -O2 -I/proj {src} -o {out}");
        assert_eq!(
            compile_args(Lang::Rust, true, Path::new("/a,b"), &["-C".into(), "opt-level=3".into()]).join(" "),
            "--crate-type cdylib --edition 2021 -C opt-level=2 -C link-arg=-Xlinker -C link-arg=-rpath -C link-arg=-Xlinker -C link-arg=$ORIGIN/beside:/a,b --crate-name v2block --error-format=json {src} -C link-arg=-Wl,--strip-debug -C opt-level=3 -o {out}"
        );
        assert_eq!(compile_args(Lang::Rust, false, Path::new("/p"), &[]).join(" "), "--crate-type bin --edition 2021 -C opt-level=2 --crate-name v2block --error-format=json {src} -C link-arg=-Wl,--strip-debug -o {out}");
        // rustc takes one edition: the flags' takes the place of V2's, or goes into Cargo.toml.
        for named in [&["-g", "--edition=2024", "-O"][..], &["-g", "--edition", "2024", "-O"]] {
            let named: Vec<String> = named.iter().map(|f| f.to_string()).collect();
            assert_eq!(compile_args(Lang::Rust, false, Path::new("/p"), &named).join(" "), "--crate-type bin --edition 2024 -C opt-level=2 --crate-name v2block --error-format=json {src} -g -O -o {out}");
            assert!(cargo_args(false, Path::new("/p"), &named).join(" ").ends_with(" -- -C opt-level=2 -g -O"));
        }
        assert_eq!(compile_args(Lang::Go, true, Path::new("/p"), &["-race".into()]).join(" "), "build -buildmode=c-shared -trimpath -ldflags=-w -race -o {out} .");
        let zig = compile_args(Lang::Zig, true, Path::new("/p"), &[]).join(" ");
        assert!(zig.contains(" -rpath $ORIGIN/beside:/p "), "{zig}");
        let cargo = cargo_args(true, Path::new("/p"), &[]).join(" ");
        assert!(cargo.ends_with(" -C link-arg=-Xlinker -C link-arg=-rpath -C link-arg=-Xlinker -C link-arg=$ORIGIN/beside:/p"), "{cargo}");
        // Debug information that FLAGS ask for stays, and a linker that they name may not know the option.
        for asked in [&["-g"][..], &["-C", "debuginfo=2"], &["-Cstrip=none"], &["-C", "linker=rust-lld"]] {
            let asked: Vec<String> = asked.iter().map(|f| f.to_string()).collect();
            assert!(!compile_args(Lang::Rust, true, Path::new("/p"), &asked).join(" ").contains("--strip-debug"), "{asked:?}");
        }
    }
}
