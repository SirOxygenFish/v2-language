//! Statement and expression evaluation (INTERNALS 5.5-5.9, ch. 6).
//!
//! `exec`/`eval` take the environment as an argument, never interpreter state, so a child frame
//! is a local `Env` dropped on every exit path (5.8). The only interpreter-level stack is
//! `calls`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use super::builtins::{Out, BUILTINS, POSITIONAL_ONLY};
use super::call::{bind, bind_spec, Named, Param};
use super::env::{self, declare_at, lookup, new_frame, AssignError, Env, WriteError};
use super::error::{fail, flow, type_error, whole, with_suggestion, ErrorValue, Exec, Flow};
use super::methods::{self, index_error, key_error, normalize};
use super::module::{self, Parsed};
use super::ops::{self, MAX_VALUE_DEPTH};
use super::strings::CharCache;
use super::value::{bytes_repr, copied, float_str, quoted, quoted_text, Callable, Dict, DictMap, Str, Value};
use crate::engines::handles::HandleRef;
use crate::engines::imports::{FileScope, Route};
use crate::engines::process::stop_if_interrupted;
use crate::engines::registry::Registry;
use crate::engines::session::{Session, SessionId};
use crate::engines::units::{Line, UnitState};
use crate::syntax::ast::*;
use crate::syntax::span::{shown_path, FileId, SourceMap, Span};

mod compile;
#[allow(unsafe_code)] // The way into machine code, and what it calls.
mod machine;
#[allow(unsafe_code)] // Registers read without a check, and code that only a callee's value keeps.
pub mod vm;

/// What to do about a recursion that is too deep (5.9).
const TOO_DEEP: &str = "a function that calls itself needs a case where it stops; to go deeper on purpose, use a loop";

/// The most parameters `direct_call` binds without the binder (named and default arguments).
const MAX_DIRECT: usize = 8;

/// Where `direct_call_named` puts each argument of a call of `decl` (5.7): the parameter of
/// each, given each argument's name (`None` for a positional one; the parser keeps those first
/// and each name once). `None` when the binder would refuse it (too many arguments, an unknown
/// name, a value given twice, a required parameter left out) or the function takes too many.
fn named_binding<'a>(decl: &FuncDecl, count: usize, names: impl Iterator<Item = Option<&'a str>>) -> Option<[u8; MAX_DIRECT]> {
    let params = &decl.params;
    if decl.rest.is_some() || params.len() > MAX_DIRECT || count > params.len() {
        return None;
    }
    let mut to = [0; MAX_DIRECT];
    let mut given = [false; MAX_DIRECT];
    for (i, n) in names.enumerate() {
        let p = match n {
            None => i,
            Some(n) => match params.iter().position(|(p, _)| &*p.text == n) {
                Some(p) if !given[p] => p,
                _ => return None,
            },
        };
        given[p] = true;
        to[i] = p as u8;
    }
    if params.iter().zip(&given).any(|((_, default), &g)| !g && default.is_none()) {
        return None;
    }
    Some(to)
}

/// What `r.name(args)` calls: a function held under a dict key, a method (5.5), or a handle's
/// method in one round trip (11.3).
enum MethodTarget {
    Func(Value),
    Method(&'static methods::MethodDef),
    Handle(Rc<HandleRef>),
}

/// A loop iteration's variables: the first, and the second of a two-name `for`.
type LoopVars<'n> = ((&'n Name, Value), Option<(&'n Name, Value)>);

/// One active call of a V2 function, or a module import (nameless) (5.8).
struct CallRecord {
    name: Option<Rc<str>>,
    call_site: Span,
}

// `end_call` drops a record's name alone: nothing else in it may need a drop (a field added
// changes the size).
const _: () = assert!(!std::mem::needs_drop::<Span>() && std::mem::size_of::<CallRecord>() == std::mem::size_of::<(Option<Rc<str>>, Span)>());

/// A module's state for the run (6.4): its top level runs at most once.
enum ModuleState {
    Running,
    Done(Value),
    Failed(Rc<ErrorValue>),
}

pub struct Interp {
    pub sm: SourceMap,
    /// The engines of this run (7.1).
    pub registry: Registry,
    /// The worker sessions, by `SessionId` (8.1).
    pub sessions: Vec<Session>,
    /// The objects imported classes and functions name, for their members, by session, unit and
    /// name (13.4).
    proxy_objects: HashMap<(SessionId, Rc<str>, Rc<str>), Value>,
    /// A worker reported an error no V2 call could raise: the run ends with 1, not 0 (6.5, 9.9).
    pub reported: bool,
    /// Cross-language crossings in progress (9.7).
    pub xdepth: u32,
    /// Definition units by block (12.1).
    pub units: HashMap<UnitId, UnitState>,
    /// What waits for its language to start (12.7).
    pub line: Line,
    /// Each file whose top level has started (6.2).
    pub files: HashMap<FileId, FileScope>,
    /// The inner `@import` routes (13.6), and each one's (importing unit, directive, name).
    pub routes: Vec<Route>,
    pub route_keys: HashMap<(UnitId, usize, Rc<str>), usize>,
    pub out: Out,
    pub chars: CharCache,
    /// Compiled blocks' builds this run (ch. 15).
    pub compiled: crate::build::State,
    calls: Vec<CallRecord>,
    builtins: Env,
    /// The script's arguments, for `args()` (5.10).
    pub args: Vec<String>,
    /// Files parsed at startup and not imported yet (6.1 step 2).
    parsed: HashMap<PathBuf, Parsed>,
    modules: HashMap<PathBuf, ModuleState>,
    import_stack: Vec<PathBuf>,
    /// Address of a local at the start of the interpreter thread, how many bytes below it
    /// the stack guard allows, and how many active calls there may be (5.9).
    stack_base: usize,
    stack_limit: usize,
    max_calls: usize,
    /// Compiled code's registers and prepared calls (5.12).
    vm: vm::Vm,
    /// This is the runtime inside a built program (23.6): the V2 code runs as compiled C, which
    /// alone knows the V2 calls in progress.
    pub carried: bool,
    /// A reached block's args, already evaluated by that compiled code (23.6).
    pub block_args: Option<Vec<Value>>,
}

/// `p op q` for the int cases `ops::binop` would reach anyway; `None` for the others and on
/// overflow, which `binop` raises.
#[inline(always)]
fn int_op(op: BinOp, p: i64, q: i64) -> Option<Value> {
    match op {
        BinOp::Add => p.checked_add(q).map(Value::Int),
        BinOp::Sub => p.checked_sub(q).map(Value::Int),
        BinOp::Mul => p.checked_mul(q).map(Value::Int),
        // By zero: `binop` raises it.
        BinOp::Rem => (q != 0).then(|| Value::Int(ops::floor_rem_int(p, q))),
        BinOp::Eq => Some(Value::Bool(p == q)),
        BinOp::Ne => Some(Value::Bool(p != q)),
        BinOp::Lt => Some(Value::Bool(p < q)),
        BinOp::Gt => Some(Value::Bool(p > q)),
        BinOp::Le => Some(Value::Bool(p <= q)),
        BinOp::Ge => Some(Value::Bool(p >= q)),
        _ => None,
    }
}

/// The address of a local in the caller's frame.
#[inline(never)]
fn stack_here() -> usize {
    let marker = 0u8;
    std::hint::black_box(&marker) as *const u8 as usize
}

/// `func has no method 'cwd'`, and for an imported name the way to its members (DOCS 6.1).
fn no_member(o: &Value, what: &str, n: &str) -> String {
    let msg = format!("{} has no {what} '{n}'", o.type_name());
    // `time.time()`, `time.sleep(1)`: V2's own functions, not a module.
    if let Value::Func(f) = o {
        if let Callable::Builtin(def) = &**f {
            if def.name == "time" && matches!(n, "time" | "sleep" | "perf_counter" | "monotonic") {
                return format!("{msg} — time() is V2's own function: call it, as in time() for the seconds, and sleep(1) to wait");
            }
        }
    }
    // `s.upper` without the call: a method, read as a field (5.11).
    if what == "field" && super::methods::table(o).is_some_and(|t| t.iter().any(|m| m.name == n)) {
        return format!("{msg}: {n} is a method, so call it, as in x.{n}()");
    }
    match o {
        // A block's unit is `file:offset`; a package's is `py:name` (13.5), which can be imported
        // whole.
        Value::Func(f) if matches!(&**f, Callable::Proxy { unit, .. } if unit.starts_with(|c: char| c.is_ascii_digit())) => {
            format!("{msg} — an imported class is only a function here; @export a function from the block that uses {}.{n}", f.name())
        }
        // A package's function or class: its members are reached through the module, where a
        // CommonJS package (lodash, dayjs) is itself the function, and an ES module's default
        // export is `m.default` (13.5).
        Value::Func(f) if matches!(**f, Callable::Proxy { .. }) => {
            let Callable::Proxy { unit, .. } = &**f else { return msg };
            let (lang, pkg) = unit.split_once(':').unwrap_or(("py", unit));
            let name = f.name();
            let module = if std::path::Path::new(pkg).is_absolute() {
                "import its file as a module, as in import js.\"./file.js\" as m".to_string()
            } else if lang == "py" || crate::syntax::lexer::is_plain_name(pkg) {
                format!("import {lang}.{pkg} as m")
            } else {
                format!("import {lang}.\"{pkg}\" as m")
            };
            let reach = if name == "default" { format!("m.{n} (for an ES module's default export, m.default.{n})") } else { format!("m.{name}.{n}") };
            format!("{msg} — an imported function or class brings none of its own properties; reach them through the module: {module}, then {reach}")
        }
        _ => match habit(o, n) {
            Some(h) => format!("{msg} — {h}"),
            None => msg,
        },
    }
}

/// `input()`, or `input("…")`, a call whose null means the input has ended.
fn reads_input(e: &Expr) -> bool {
    matches!(&e.kind, ExprKind::Call { callee, .. } if matches!(&callee.kind, ExprKind::Name(n, _) if &**n == "input"))
}

/// What is known of the last line of a block that gave null, whatever its language.
const LAST_LINE: &str = "gave None, undefined, null or nil, or isn't an expression (such as an assignment)";

/// What to do about a null that `f`, V2's or another language's function, gave.
fn null_advice(f: &str) -> String {
    format!("check for null first, or, if {f} is a V2 function without return, end it with return …")
}

/// `null_advice` for the function or builtin of the name `f`, and whether it always gives null.
fn named_null_advice(f: &str) -> (bool, String) {
    match f {
        "print" | "write_file" | "make_dir" | "remove_file" | "sleep" | "assert" => (true, "it does its work and has no value to use".into()),
        _ if super::builtins::BUILTINS.iter().any(|b| b.name == f) => (false, "check for null first".into()),
        _ => (false, null_advice(f)),
    }
}

/// Why a method that changes a list gave null. (Another object's method of that name isn't told apart here.)
fn changes_the_list(method: &str) -> String {
    format!("a list's {method}() changes the list itself and gives null: use the list")
}

/// The same for `get()`.
const GET_GAVE_NULL: &str = "get() of a dict or list gives null for a key or index that isn't there, or whose value is null: (d.get(k) ?? 0) gives 0 for both";

/// The call that gives `value`, a variable's value as written: what it calls, the method's name when that is one, and its
/// arguments. `None` for anything else, such as `f(x).name` or `f(x) ?? 0`.
fn last_call(value: &str) -> Option<(&str, Option<&str>, &str)> {
    let (mut depth, mut open, mut dot, mut quote) = (0u32, 0, None, None);
    let mut chars = value.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            _ if quote.is_some() => {
                if c == '\\' {
                    chars.next();
                } else if quote == Some(c) {
                    quote = None;
                }
            }
            '(' | '[' | '{' => {
                if depth == 0 {
                    open = i;
                }
                depth += 1;
            }
            ')' | ']' | '}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && i + 1 == value.len() {
                    return (c == ')' && open > 0).then(|| (&value[..open], dot.map(|d| &value[d + 1..open]), &value[open + 1..i]));
                }
            }
            '"' | '\'' => quote = Some(c),
            '.' if depth == 0 => dot = Some(i),
            _ if depth > 0 || c == '_' || c.is_alphanumeric() => {}
            _ => return None,
        }
    }
    None
}

/// What the variable's value `value`, as written, says about where a null came from (5.3), or `None`.
fn null_from(name: &str, value: &str) -> Option<String> {
    let value = value.trim();
    if value.starts_with('@') {
        return Some(format!("'{name}' is null: it was set from a block, whose value is its last line: that {LAST_LINE}"));
    }
    let (callee, method, args) = last_call(value)?;
    // What is called need not have a name: `(() => { … })()`.
    let called = method.unwrap_or(callee);
    if called.starts_with('(') || called.contains('\n') {
        return None;
    }
    Some(match method {
        None if callee == "input" => format!("'{name}' is null: it was set from input(), which gives null when the input has ended"),
        None if callee == "env" => {
            // `env("HOME")` as written: the name between its quotes.
            let var = args.trim_start().strip_prefix('"').and_then(|r| r.split_once('"')).map(|(v, _)| v).filter(|v| !v.contains('\\') && !v.contains("${"));
            let call = var.map_or("env(…)".to_string(), |v| format!("env({})", quoted_text(v)));
            format!("'{name}' is null: it was set from {call}, and {}", getenv_advice(var))
        }
        Some(m @ ("sort" | "reverse" | "push" | "insert")) => {
            // (A value over several lines isn't repeated.)
            let set = if value.contains('\n') { format!("with .{m}()") } else { format!("from {callee}({args})") };
            format!("'{name}' is null: it was set {set}, and {}", changes_the_list(m))
        }
        Some("get") => format!("'{name}' is null: it was set with .get(), and {GET_GAVE_NULL}"),
        None => {
            let (always, what) = named_null_advice(callee);
            format!("'{name}' is null: it was set from {callee}(…), which {} null: {what}", if always { "gives" } else { "can give" })
        }
        Some(m) => format!("'{name}' is null: it was set from {m}(…), which can give null: {}", null_advice(m)),
    })
}

/// What to do when `env(var)` gave null (5.3), for the variable the call names when it is a
/// literal: pass a default (and `HOME` for `USERPROFILE`, Windows' name).
fn getenv_advice(var: Option<&str>) -> String {
    match var {
        Some("USERPROFILE") => "USERPROFILE is Windows' name for the home folder: write env(\"HOME\")".into(),
        Some(v) => format!("that environment variable isn't set: pass a default, as in env({}, \"…\")", quoted_text(v)),
        None => "that environment variable isn't set: pass a default, as in env(name, \"…\")".into(),
    }
}

/// `null_hint` for what the target of an `op=` holds.
pub(crate) fn target_null_hint(sm: &SourceMap, target: &Target) -> String {
    let (kind, span) = match target {
        Target::Name(n, loc) => (ExprKind::Name(n.text.clone(), *loc), n.span),
        // (Nothing says where an item's or a member's came from.)
        Target::Member(_, name) => (ExprKind::Null, name.span),
        Target::Index(_, _, bracket) => (ExprKind::Null, *bracket),
    };
    null_hint(sm, &Expr { kind, span })
}

/// `null_source` for an operand.
pub(crate) fn null_hint(sm: &SourceMap, e: &Expr) -> String {
    null_source(sm, e).unwrap_or_else(|| format!("one side is null: {NO_VALUE}"))
}

/// `null_source` for what a loop goes over.
pub(crate) fn loop_null_hint(sm: &SourceMap, e: &Expr) -> String {
    null_source(sm, e).unwrap_or_else(|| "where the value can be null, loop over it with ?? [], as in for x in d.items ?? [] { … }".into())
}

/// `null_source` for what `[ ]` reads from.
pub(crate) fn index_null_hint(sm: &SourceMap, e: &Expr) -> String {
    null_source(sm, e).unwrap_or_else(|| "where the value can be null, check for null first, or read a key of it with ?., as in d.user?.name".into())
}

/// `x.items()`, `x.iteritems()`, `x.iterrows()`, `x.entries()`: a loop over pairs, which Python and
/// JavaScript unpack (5.8). The method's name and the span of `x`.
fn pairs_call(e: &Expr) -> Option<(&'static str, Span)> {
    let ExprKind::Call { callee, args, .. } = &e.kind else { return None };
    let ExprKind::Member { obj, name, .. } = &callee.kind else { return None };
    // Counter's `most_common(n)` takes an argument, and gives (item, count) pairs.
    if !args.is_empty() && &*name.text != "most_common" {
        return None;
    }
    ["items", "iteritems", "iterrows", "entries", "most_common"].into_iter().find(|m| *m == &*name.text).map(|m| (m, obj.span))
}

/// `x.lines()`: x and the method's name. A loop over a text's lines makes no list of them (5.8).
pub(crate) fn lines_of(e: &Expr) -> Option<(&Expr, &Name)> {
    match &e.kind {
        ExprKind::Call { callee, args, .. } if args.is_empty() => match &callee.kind {
            ExprKind::Member { obj, name, optional: false } if &*name.text == "lines" => Some((obj, name)),
            _ => None,
        },
        _ => None,
    }
}

/// The message and hint of a loop over such pairs with two variables; `None` for any other loop.
pub(crate) fn pairs_texts(sm: &SourceMap, e: &Expr, first: &Name, second: Option<&Name>) -> Option<(String, String)> {
    let (second, (method, obj)) = (second?, pairs_call(e)?);
    let text = &sm.file(obj.file).text[obj.lo as usize..obj.hi as usize];
    let x = if text.len() <= 40 && !text.contains('\n') { text } else { "x" };
    let vars = format!("{}, {}", first.text, second.text);
    let hint = if method == "iterrows" {
        format!("loop over its rows with for row in {x}.itertuples() and read their fields, as in row.Index")
    } else if method == "most_common" {
        format!("loop with one variable and read its parts: for pair in {x}.most_common(…) {{ print(pair[0], pair[1]) }}")
    } else {
        format!("write for {vars} in {x}: two variables loop over a mapping's keys and values, and over a Python object's items()")
    };
    Some((format!("V2 doesn't unpack pairs: for {vars} in {x}.{method}() would give each pair's index and the pair"), hint))
}

/// What V2 writes for a Python or JavaScript method or field name on its own values (5.9):
/// `xs.append` is `xs.push`, `s.length` is `len(s)`.
fn habit(o: &Value, n: &str) -> Option<String> {
    // Python's string methods V2 has none of: the one called, in a block.
    const IN_A_BLOCK: [&str; 10] = ["capitalize", "title", "isalpha", "isalnum", "isupper", "islower", "isspace", "swapcase", "zfill", "casefold"];
    if matches!(o, Value::Str(_)) && IN_A_BLOCK.contains(&n) {
        let args = if n == "zfill" { "5" } else { "" };
        return Some(format!("V2's strings don't have it: do it in a block, as in @py(s) {{ s.{n}({args}) }}"));
    }
    if matches!(o, Value::List(_)) && ["max", "min", "sum"].contains(&n) {
        return Some(format!("V2 writes {n}(xs)"));
    }
    let sized = matches!(o, Value::Str(_) | Value::List(_) | Value::Dict(_) | Value::Bytes(_));
    let seq = matches!(o, Value::Str(_) | Value::List(_));
    Some(match n {
        "length" | "size" | "len" | "__len__" if sized => "V2 writes len(x)",
        "is_empty" | "isEmpty" | "empty" if sized => "V2 writes len(x) == 0",
        "includes" | "contains" | "__contains__" if seq => "V2 writes item in x",
        // A list's `find(f)` takes a function in JavaScript.
        "find" | "findIndex" | "some" | "every" | "any" | "all" if matches!(o, Value::List(_)) => "V2 writes xs.filter(f) (its first item: xs.filter(f)[0]), or xs.index_of(x) for a value",
        "indexOf" | "index" | "find" if seq => "did you mean 'index_of'?",
        "toString" | "__str__" | "to_string" if matches!(o, Value::Bytes(_)) => "V2 writes x.decode()",
        "toString" | "__str__" | "to_string" => "V2 writes str(x)",
        "append" | "add" | "push_back" if matches!(o, Value::List(_)) => "did you mean 'push'?",
        "extend" | "concat" | "addAll" if matches!(o, Value::List(_)) => "V2 joins lists with +",
        "first" | "last" | "at" if matches!(o, Value::List(_)) => "V2 reads an item with xs[i], and the last one with xs[-1]",
        "shift" | "pop_front" | "popleft" if matches!(o, Value::List(_)) => "V2 takes the first item with xs.pop(0)",
        "unshift" | "prepend" | "push_front" if matches!(o, Value::List(_)) => "V2 puts an item first with xs.insert(0, item)",
        "reduce" | "fold" if matches!(o, Value::List(_)) => "V2 writes a loop: for item in x { total += item }",
        "enumerate" | "entries" if matches!(o, Value::List(_)) => "V2 loops over places and items with for i, item in x { ... }",
        "forEach" | "each" | "for_each" if matches!(o, Value::List(_)) => "V2 loops with for item in x { ... }",
        "sorted" if matches!(o, Value::List(_)) => "did you mean 'sort'?",
        "reversed" if matches!(o, Value::List(_)) => "did you mean 'reverse'?",
        "remove" | "splice" if matches!(o, Value::List(_)) => "V2 removes the item at an index with xs.pop(i) (xs.index_of(x) finds it), or keeps the others with xs.filter(y => y != x)",
        "count" if matches!(o, Value::List(_)) => "V2 counts with len(xs.filter(y => y == x))",
        "clear" if matches!(o, Value::List(_) | Value::Dict(_)) => "V2 starts over with a new one: xs = [] (or d = {})",
        "ljust" | "rjust" | "center" | "padEnd" | "padStart" if matches!(o, Value::Str(_)) => "V2 pads with \" \" * n, as in s + \" \" * (10 - len(s))",
        "isdigit" | "isnumeric" | "isdecimal" if matches!(o, Value::Str(_)) => "V2 checks for a number by converting it: try { int(s) } catch e { ... }",
        "count" if matches!(o, Value::Str(_)) => "V2 counts a piece of text with len(s.split(piece)) - 1",
        "chars" | "toCharArray" if matches!(o, Value::Str(_)) => "V2 loops over a string's characters with for ch in s",
        "charAt" | "char_at" | "at" if matches!(o, Value::Str(_)) => "V2 reads a character with s[i]",
        "repeat" if matches!(o, Value::Str(_)) => "V2 repeats with *, as in \"ab\" * 3",
        "concat" | "append" if matches!(o, Value::Str(_)) => "V2 joins strings with +",
        "parse" | "to_int" | "toInt" | "to_i" if matches!(o, Value::Str(_)) => "V2 writes int(s) or float(s)",
        "toUpperCase" | "uppercase" if matches!(o, Value::Str(_)) => "did you mean 'upper'?",
        "toLowerCase" | "lowercase" if matches!(o, Value::Str(_)) => "did you mean 'lower'?",
        "strip" | "trimStart" | "trimEnd" | "lstrip" | "rstrip" if matches!(o, Value::Str(_)) => "did you mean 'trim'?",
        "startsWith" | "startswith" if matches!(o, Value::Str(_)) => "did you mean 'starts_with'?",
        "endsWith" | "endswith" if matches!(o, Value::Str(_)) => "did you mean 'ends_with'?",
        "splitlines" if matches!(o, Value::Str(_)) => "did you mean 'lines'?",
        "format" if matches!(o, Value::Str(_)) => "V2 strings fill in ${…}: \"${x}\"",
        "join" if matches!(o, Value::Str(_)) => "V2 joins a list with xs.join(sep)",
        "slice" | "substring" | "substr" | "subList" | "take" | "skip" | "drop" if seq => "V2 slices with x[a:b], as in xs[0:3]",
        "items" | "entries" if matches!(o, Value::Dict(_)) => "V2 loops over a dict with for key, value in d { ... }",
        "has" | "has_key" | "hasOwnProperty" | "containsKey" if matches!(o, Value::Dict(_)) => "V2 writes key in d",
        "pop" | "delete" if matches!(o, Value::Dict(_)) => "did you mean 'remove'?",
        "set" | "put" | "insert" | "update" | "setdefault" if matches!(o, Value::Dict(_)) => "V2 sets a key with d[key] = value",
        _ => return None,
    }.into())
}

/// `x += piece` with a str `x` and `piece` (5.3): `append` puts `piece` on the target's string
/// in place where it can (`env::grow`). `Err` gives `old` back for `x = x + piece`.
fn in_place(op: BinOp, old: Value, rhs: &Value, append: impl FnOnce(Str, &str) -> Result<(), Str>) -> Result<(), Value> {
    match (old, rhs) {
        (Value::Str(s), Value::Str(piece)) if op == BinOp::Add => append(s, piece).map_err(Value::Str),
        (old, _) => Err(old),
    }
}

/// `d[key] += piece` in place, when `key` is there (`env::grow`).
fn grow_entry(d: &Dict, key: &str, old: Str, piece: &str) -> Result<(), Str> {
    match d.borrow_mut().get_mut(key) {
        Some(v) => env::grow(v, old, piece),
        None => Err(old),
    }
}

/// The key and value of a worker's item of a mapping, a list of two (11.4).
fn mapping_pair(item: &Value) -> Option<(Value, Value)> {
    match item {
        Value::List(p) if p.borrow().len() == 2 => Some((p.borrow()[0].clone(), p.borrow()[1].clone())),
        _ => None,
    }
}

/// `f`, if it is a compiled closure of one parameter: its code, its frame and its name.
fn one_param(f: &Value) -> Option<(&vm::Code, &Env, &Rc<str>)> {
    let Value::Func(c) = f else { return None };
    let Callable::Closure { decl, env, name } = &**c else { return None };
    let one = decl.params.len() == 1 && decl.rest.is_none();
    Some((one.then(|| vm::compiled(decl))??, env, name))
}

impl Interp {
    /// `parsed` holds the files the entry file's imports name (6.1 step 2); `stack_size` is the
    /// size of the thread this runs on, and the guard trips at 7/8 of it.
    pub fn new(sm: SourceMap, parsed: HashMap<PathBuf, Parsed>, stack_size: usize, registry: Registry) -> Interp {
        let names: Layout = Rc::new(BUILTINS.iter().map(|def| Rc::from(def.name)).collect());
        let builtins = new_frame(&names, None);
        for (i, def) in BUILTINS.iter().enumerate() {
            declare_at(&builtins, i as u32, Value::func(Callable::Builtin(def)), false);
        }
        let stack_base = stack_here();
        let stack_limit = stack_size / 8 * 7;
        vm::set_stack_floor(stack_base.saturating_sub(stack_limit));
        let max_calls = registry.config().recursion_limit();
        Interp {
            sm,
            registry,
            sessions: Vec::new(),
            proxy_objects: HashMap::new(),
            reported: false,
            xdepth: 0,
            units: HashMap::new(),
            line: Line::default(),
            files: HashMap::new(),
            routes: Vec::new(),
            route_keys: HashMap::new(),
            out: Out::new(),
            chars: CharCache::default(),
            compiled: Default::default(),
            calls: Vec::new(),
            builtins,
            args: Vec::new(),
            parsed,
            modules: HashMap::new(),
            import_stack: Vec::new(),
            stack_base,
            stack_limit,
            max_calls,
            vm: vm::Vm::default(),
            carried: false,
            block_args: None,
        }
    }

    /// Run the entry file's top level (6.1 step 3); it counts as a running module, so importing
    /// it is a circular import.
    pub fn run(&mut self, file: FileId, program: &[Stmt]) -> Exec<()> {
        let path = self.sm.file(file).path.clone();
        self.modules.insert(path.clone(), ModuleState::Running);
        self.import_stack.push(path);
        self.run_top_level(file, program, true).map(|_| ())
    }

    /// A file's top level in a new module frame whose parent is the builtins frame; its
    /// `FileScope` is kept for the run (6.2).
    fn run_top_level(&mut self, file: FileId, program: &[Stmt], entry: bool) -> Exec<Env> {
        let module = new_frame(&crate::syntax::resolve::module_layout(program), Some(&self.builtins));
        self.files.insert(file, FileScope::new(program, module.clone(), entry));
        self.hoist(program.iter(), &module);
        for s in program {
            self.exec(s, &module)?;
        }
        Ok(module)
    }

    /// `import "spec" as name` (6.4): the module's namespace dict.
    fn import(&mut self, spec: &str, at: Span) -> Exec<Value> {
        // With what fixes it, for a link on the way that leads nowhere.
        let path = module::locate(&self.sm, at.file, spec).map_err(|(msg, hint)| self.raise(flow("ImportError", msg).hint(hint), at))?;
        match self.modules.get(&path) {
            Some(ModuleState::Done(ns)) => return Ok(ns.clone()),
            // A module's top level never runs twice: the same error again (it keeps its
            // location and trace).
            Some(ModuleState::Failed(e)) => return Err(Flow::Error(e.clone())),
            Some(ModuleState::Running) => {
                let first = self.import_stack.iter().position(|p| *p == path).unwrap_or(0);
                let chain: Vec<String> = self.import_stack[first..]
                    .iter()
                    .chain(std::iter::once(&path))
                    .map(|p| module::shown(p).to_string())
                    .collect();
                return self.fail_at("ImportError", format!("circular import: {}", chain.join(" -> ")), at);
            }
            None => {}
        }
        let parsed = match self.parsed.remove(&path) {
            Some(p) => p,
            // Not there at startup, there now: parse it now (6.4 step 1).
            None => match module::parse_file(&mut self.sm, &path) {
                Ok(p) => p,
                Err(e) => {
                    let (msg, hint) = match e {
                        crate::syntax::span::LoadError::Io(m, hint) => (m, hint),
                        crate::syntax::span::LoadError::NotUtf8 { message, .. } => (message.into(), None),
                    };
                    return Err(self.raise(flow("ImportError", shown_path(&format!("cannot import '{spec}': {msg}"))).hint(hint), at));
                }
            },
        };
        let (file, program) = match parsed {
            Parsed::Ok { file, program } => (file, program),
            Parsed::Failed(diags) => {
                let d = &diags[0];
                let msg = format!("cannot import '{}': {}:{}:{}: SyntaxError: {}", shown_path(spec), d.display, d.line, d.col, d.message);
                let data = diags
                    .iter()
                    .map(|d| {
                        let mut m = DictMap::new();
                        m.insert(Rc::from("file"), Value::Str(d.display.clone().into()));
                        m.insert(Rc::from("line"), Value::Int(d.line as i64));
                        m.insert(Rc::from("col"), Value::Int(d.col as i64));
                        m.insert(Rc::from("message"), Value::str(&d.message));
                        Value::dict(m)
                    })
                    .collect();
                let e = Rc::new(ErrorValue::with_data("ImportError".into(), msg.into(), Value::list(data)));
                // When it ends the program: the problem's own line and hint (6.4).
                if !d.excerpt.is_empty() {
                    let _ = e.detail.set(format!("  in {}:\n{}", d.display, d.excerpt).into());
                }
                if let Some(h) = &d.hint {
                    let _ = e.hint.set(h.as_str().into());
                }
                let flow = self.raise(Flow::Error(e.clone()), at);
                self.modules.insert(path, ModuleState::Failed(e));
                return Err(flow);
            }
        };
        if self.active_calls() >= self.max_calls {
            return self.too_deep(at);
        }
        self.guard(at)?;
        self.modules.insert(path.clone(), ModuleState::Running);
        self.import_stack.push(path.clone());
        self.calls.push(CallRecord { name: None, call_site: at });
        let r = self.run_top_level(file, &program, false);
        self.end_call();
        self.import_stack.pop();
        match r {
            Ok(frame) => {
                // The namespace: a snapshot of the module's bindings, without `_` names (6.4 step 3).
                let ns: DictMap = env::bindings(&frame).into_iter().filter(|(k, _)| !k.starts_with('_')).collect();
                let ns = Value::dict(ns);
                self.modules.insert(path, ModuleState::Done(ns.clone()));
                env::leave(frame);
                Ok(ns)
            }
            Err(Flow::Error(e)) => {
                self.modules.insert(path, ModuleState::Failed(e.clone()));
                Err(Flow::Error(e))
            }
            Err(other) => Err(other),
        }
    }

    // -- errors ---------------------------------------------------------------------------------

    /// The files parsed at startup and not imported yet (6.1 step 2), for 15.4's Go library.
    pub(crate) fn parsed_programs(&self) -> Vec<(FileId, Rc<Vec<Stmt>>)> {
        self.parsed
            .values()
            .filter_map(|p| match p {
                Parsed::Ok { file, program } => Some((*file, program.clone())),
                Parsed::Failed(_) => None,
            })
            .collect()
    }

    /// Fill in the location and trace of an error the first time it is raised (5.9).
    pub fn raise(&self, flow: Flow, span: Span) -> Flow {
        if let Flow::Error(e) = &flow {
            if e.span.get().is_none() {
                let _ = e.span.set(span);
                if self.carried {
                    let _ = e.trace.set(self.trace_at(span));
                } else {
                    e.trace.set_frames(self.frames_at(span));
                }
            }
        }
        flow
    }

    pub(crate) fn at<T>(&self, r: Exec<T>, span: Span) -> Exec<T> {
        r.map_err(|f| self.raise(f, span))
    }

    pub(crate) fn fail_at<T>(&self, kind: &str, message: impl Into<Str>, span: Span) -> Exec<T> {
        self.at(fail(kind, message), span)
    }

    /// A range's bound that isn't an int.
    fn no_bound<T>(&self, bad: &Value, at: Span) -> Exec<T> {
        self.at(Err(flow("TypeError", format!("a range needs int bounds, got {}", bad.type_name())).hint(whole(bad))), at)
    }

    /// `f` run for what is at `need`, as an imported module's top level runs for its `import`:
    /// what it raises has its own place, then `need`'s frames below (an `@import` that waited
    /// and runs at a use of its language, 12.7).
    pub(crate) fn run_for<T>(&mut self, need: Span, f: impl FnOnce(&mut Interp) -> Exec<T>) -> Exec<T> {
        self.calls.push(CallRecord { name: None, call_site: need });
        // In a built program, above the compiled code's calls in progress (23.6).
        let depth = self.carried.then(crate::build::carried::depth);
        let r = crate::build::carried::with_record(depth, || f(self));
        self.end_call();
        r
    }

    /// Innermost first: the raise location, then each call's site (5.9, 2.5). The active calls
    /// are the records and the compiled calls' activations, each activation above the records
    /// that were there when it began (5.8).
    pub(crate) fn trace_at(&self, span: Span) -> Rc<[Rc<str>]> {
        if self.carried {
            let records: Vec<(Option<&str>, Span)> = self.calls.iter().map(|r| (r.name.as_deref(), r.call_site)).collect();
            return crate::build::carried::trace_at(&self.sm, span, &records);
        }
        super::error::frames_text(&self.frames_at(span))
    }

    fn frames_at(&self, span: Span) -> Box<[super::error::Frame]> {
        let frame = |name: Option<&Rc<str>>, at: Span| super::error::Frame { name: name.cloned(), file: self.sm.file(at.file).display.clone(), line: at.line };
        let mut out = Vec::with_capacity(self.active_calls() + 1);
        let mut loc = span;
        let mut activations = self.activations().rev().peekable();
        for i in (0..=self.calls.len()).rev() {
            while let Some((_, name, at)) = activations.next_if(|(below, _, _)| *below == i) {
                out.push(frame(Some(name), loc));
                loc = at;
            }
            if let Some(rec) = i.checked_sub(1).map(|i| &self.calls[i]) {
                out.push(frame(rec.name.as_ref(), loc));
                loc = rec.call_site;
            }
        }
        debug_assert!(activations.next().is_none(), "every activation placed");
        out.push(frame(None, loc));
        out.into()
    }

    /// The stack guard: deep expressions and deep recursion stop before the thread's stack
    /// does (5.9).
    fn guard(&self, span: Span) -> Exec<()> {
        // Compiled calls running in the dispatch loop count as stack too (5.12).
        if self.stack_base.saturating_sub(stack_here()) + self.vm.depth() * vm::VM_FRAME > self.stack_limit {
            return self.stack_exhausted(span);
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    pub(super) fn stack_exhausted(&self, span: Span) -> Exec<()> {
        let n = self.active_calls();
        let why = if crate::stack_cap() < crate::stack_for(self.max_calls) {
            "a memory limit for this shell (ulimit -v) left V2 a smaller stack".to_string()
        } else {
            format!("V2's stack of {} MB is full", (self.stack_limit / 7 * 8) >> 20)
        };
        self.at(Err(flow("RecursionError", format!("maximum call depth exceeded at {n} calls deep: {why}")).hint(Some(TOO_DEEP))), span)
    }

    /// A call past the recursion limit.
    #[cold]
    #[inline(never)]
    fn too_deep<T>(&self, at: Span) -> Exec<T> {
        let n = self.max_calls;
        let hint = if n < crate::config::MAX_RECURSION_LIMIT { format!("{TOO_DEEP}, or raise recursion_limit in v2.toml (DOCS 14)") } else { TOO_DEEP.into() };
        self.at(Err(flow("RecursionError", format!("maximum call depth ({n}) exceeded")).hint(Some(hint))), at)
    }

    /// Active V2 calls (5.8): the frames below a request to a worker.
    pub(crate) fn call_depth(&self) -> usize {
        if self.carried {
            return crate::build::carried::depth() + self.calls.len();
        }
        self.active_calls()
    }

    /// The calls in progress: the records, and the compiled calls made from compiled code, which
    /// push none (5.8).
    #[inline(always)]
    fn active_calls(&self) -> usize {
        self.calls.len() + self.vm.depth()
    }

    // -- statements -------------------------------------------------------------------------------

    /// Turn each `func` statement into a closure over `env` before the body runs (5.6).
    fn hoist<'s>(&mut self, stmts: impl Iterator<Item = &'s Stmt>, env: &Env) {
        for s in stmts {
            if let StmtKind::Func(decl) = &s.kind {
                let slot = decl.name.as_ref().expect("a func statement has a name").slot;
                let f = self.closure(decl, env);
                declare_at(env, slot, f, false);
            }
        }
    }

    fn closure(&mut self, decl: &Rc<FuncDecl>, env: &Env) -> Value {
        let name = match &decl.name {
            Some(n) => n.text.clone(),
            None => decl.anon_name.get_or_init(|| format!("func@{}:{}", self.sm.file(decl.span.file).display, decl.span.line).into()).clone(),
        };
        // A cycle through this closure can run through any frame from here up (5.1).
        for f in env::chain(env) {
            f.closures.set(f.closures.get() + 1);
        }
        Value::func(Callable::Closure { decl: decl.clone(), env: env.clone(), name })
    }

    /// Whether `cond` holds. A bool is by far the usual case, and a comparison the usual
    /// condition: `binary` without `eval`'s dispatch.
    #[inline]
    fn condition(&mut self, cond: &Expr, env: &Env) -> Exec<bool> {
        let v = match &cond.kind {
            ExprKind::Binary(op, span, a, b) => self.binary(*op, *span, a, b, env)?,
            _ => self.eval(cond, env)?,
        };
        Ok(match v {
            Value::Bool(b) => b,
            other => other.truthy(),
        })
    }

    /// `e` as an int when it is one that reading can't change anything for: an int literal, or a
    /// variable holding an int. `None` for anything else, evaluating nothing.
    #[inline(always)]
    fn peek_int(&self, e: &Expr, env: &Env) -> Option<i64> {
        match &e.kind {
            ExprKind::Int(n) => Some(*n),
            ExprKind::Name(_, Loc::Slot { hops, index }) => env::read_int(env, *hops, *index),
            _ => None,
        }
    }

    /// `e`'s value, with the two commonest leaves, an int and a variable, read here: an operand,
    /// an argument or a returned value is one of them more often than not, and `eval`'s entry and
    /// dispatch cost more than the read.
    #[inline(always)]
    fn leaf(&mut self, e: &Expr, env: &Env) -> Exec<Value> {
        match &e.kind {
            ExprKind::Int(n) => Ok(Value::Int(*n)),
            ExprKind::Name(_, Loc::Slot { hops, index }) => match env::read(env, *hops, *index) {
                Some(v) => Ok(v),
                None => self.eval(e, env),
            },
            ExprKind::Binary(op, span, a, b) => self.binary(*op, *span, a, b, env),
            ExprKind::Call { callee, args, .. } if matches!(callee.kind, ExprKind::Name(..)) => self.call_name(callee, args, env),
            _ => self.eval(e, env),
        }
    }

    /// A body in a new frame whose parent is `parent`. Nothing here needs the stack guard: the
    /// parser bounds nesting (4.1), and recursion goes through a call, which checks it.
    fn exec_body(&mut self, body: &Body, parent: &Env) -> Exec<()> {
        let Some(layout) = &body.layout else {
            for s in &body.stmts {
                self.exec(s, parent)?;
            }
            return Ok(());
        };
        let frame = new_frame(layout, Some(parent));
        let r = self.exec_in(body, &frame);
        env::leave(frame);
        r
    }

    /// A body directly in `frame` (a call frame, a loop iteration's frame, a catch frame).
    fn exec_in(&mut self, body: &Body, frame: &Env) -> Exec<()> {
        self.hoist(body.funcs.iter().map(|&i| &body.stmts[i]), frame);
        for s in &body.stmts {
            self.exec(s, frame)?;
        }
        Ok(())
    }

    /// The common statements. Everything else is in `exec_other`, so this stays small: it runs
    /// for every statement, and a big frame here costs every one of them.
    #[inline]
    fn exec(&mut self, s: &Stmt, env: &Env) -> Exec<()> {
        match &s.kind {
            StmtKind::Expr(e) => self.eval(e, env).map(|_| ()),
            StmtKind::Assign { target: Target::Name(n, Loc::Slot { hops, index }), op: None, value } => {
                let v = self.eval(value, env)?;
                env::write(env, *hops, *index, v).or_else(|e| self.write_failed(n, e, env))
            }
            // `i += 1`: ints added in place of the general path (overflow goes on to it).
            StmtKind::Assign { target: target @ Target::Name(n, Loc::Slot { hops, index }), op: Some((op, op_span)), value } => {
                // A right side that can't change anything (an int, a variable holding one): the
                // order of the two reads doesn't matter, so the slot is updated under one borrow.
                if let Some(q) = self.peek_int(value, env) {
                    if env::update_int(env, *hops, *index, |p| vm::int_fast(*op, p, q)) {
                        return Ok(());
                    }
                }
                self.compound_slot(target, n, *hops, *index, *op, *op_span, value, env)
            }
            StmtKind::Assign { target, op, value } => self.assign(target, *op, value, env),
            StmtKind::If { arms, else_ } => {
                for (cond, body) in arms {
                    if self.condition(cond, env)? {
                        return self.exec_body(body, env);
                    }
                }
                match else_ {
                    Some(body) => self.exec_body(body, env),
                    None => Ok(()),
                }
            }
            StmtKind::Return(Some(e)) => Err(Flow::Return(self.leaf(e, env)?)),
            _ => self.exec_other(s, env),
        }
    }

    /// `x op= value` on a slot, the general way (5.3): ints added unless they overflow, else the
    /// compound path.
    #[allow(clippy::too_many_arguments)]
    fn compound_slot(&mut self, target: &Target, n: &Name, hops: u32, index: u32, op: BinOp, op_span: Span, value: &Expr, env: &Env) -> Exec<()> {
        // Peeked, not read: a copy of a string held through `assign` would stop `s += t` from
        // growing it in place (5.3), making each append a copy of the whole.
        match env::read_int(env, hops, index) {
            Some(p) => {
                let rhs = self.leaf(value, env)?;
                if let Value::Int(q) = rhs {
                    if let Some(r) = vm::int_fast(op, p, q) {
                        return env::write(env, hops, index, Value::Int(r)).or_else(|e| self.write_failed(n, e, env));
                    }
                }
                self.compound(target, (op, op_span), value, Value::Int(p), rhs, env)
            }
            _ => self.assign(target, Some((op, op_span)), value, env),
        }
    }

    #[inline(never)]
    fn exec_other(&mut self, s: &Stmt, env: &Env) -> Exec<()> {
        match &s.kind {
            StmtKind::Let(name, value) => {
                let v = match value {
                    Some(e) => self.eval(e, env)?,
                    None => Value::Null,
                };
                declare_at(env, name.slot, v, false);
            }
            StmtKind::Const(name, e) => {
                let v = self.eval(e, env)?;
                declare_at(env, name.slot, v, true);
            }
            StmtKind::Break => return Err(Flow::Break),
            StmtKind::Continue => return Err(Flow::Continue),
            StmtKind::Return(_) => return Err(Flow::Return(Value::Null)),
            StmtKind::Throw(e) => return Err(self.throw(e, s.span, env)),
            // A loop that compiles runs as a region (5.12).
            StmtKind::While { body, .. } | StmtKind::For { body, .. } if vm::region(s, body).is_some() => {
                let code = vm::region(s, body).expect("checked");
                self.run_region(code, env)?
            }
            StmtKind::While { cond, body } => {
                let mut shared = None;
                let r = self.exec_while(cond, body, env, &mut shared);
                if let Some(frame) = shared {
                    env::pool(frame);
                }
                r?
            }
            StmtKind::For { first, second, iter, body } => self.exec_for(first, second.as_ref(), iter, body, env)?,
            StmtKind::Try { body, catch, finally } => self.exec_try(body, catch.as_ref(), finally.as_ref(), env)?,
            StmtKind::Func(_) => {} // hoisted on entry to its body
            StmtKind::Import { path, alias } => {
                let ns = self.import(path, s.span)?;
                declare_at(env, alias.slot, ns, false);
            }
            StmtKind::EngineImport(imp) => self.exec_import(imp, env)?,
            StmtKind::Extern(x) => self.exec_extern(x, env)?,
            StmtKind::Block(b) => {
                self.exec_block(b, env, false)?;
            }
            // Its values in source order, then the language is declared (17.2).
            StmtKind::Lang { name, entries } => {
                let mut values = Vec::with_capacity(entries.len());
                for (key, e) in entries {
                    values.push((&*key.text, self.eval(e, env)?));
                }
                let r = super::builtins::declare_lang(self, &name.text, values, s.span);
                self.at(r, s.span)?;
            }
            StmtKind::Expr(_) | StmtKind::Assign { .. } | StmtKind::If { .. } => unreachable!("handled by exec"),
        }
        Ok(())
    }

    /// A name's value: by position, or by name when the slot is empty, because `let` hasn't run
    /// yet and the name still means an outer one (5.6).
    #[inline]
    fn read(&self, name: &str, loc: Loc, env: &Env) -> Option<Value> {
        match loc {
            Loc::Slot { hops, index } => env::read(env, hops, index).or_else(|| lookup(env, name)),
            Loc::Builtin(index) => env::read(&self.builtins, 0, index),
            Loc::Unresolved => lookup(env, name),
        }
    }

    /// `throw v`: an error as is, a str as `error("Error", v)`; located at the keyword unless
    /// already raised (5.9).
    fn throw(&mut self, e: &Expr, stmt: Span, env: &Env) -> Flow {
        let keyword = Span { hi: stmt.lo + 5, ..stmt };
        match self.eval(e, env) {
            Ok(v) => self.throw_value(v, keyword),
            Err(flow) => flow,
        }
    }

    /// `throw`'s value as the error raised at `keyword` (5.9).
    fn throw_value(&mut self, v: Value, keyword: Span) -> Flow {
        let err = match v {
            Value::Error(err) => err,
            Value::Str(m) => Rc::new(ErrorValue::new("Error", m)),
            other => {
                let msg = format!("throw expects an error or a str, got {}", other.type_name());
                Rc::new(ErrorValue::new("TypeError", msg))
            }
        };
        self.raise(Flow::Error(err), keyword)
    }

    fn not_declared<T>(&self, name: &str, span: Span, env: &Env, assigning: bool) -> Exec<T> {
        // Declared, but further on: no did-you-mean, as it isn't a typo.
        if let Some(msg) = self.declared_later(span.file, name, env) {
            return self.fail_at("NameError", msg, span);
        }
        // Declared inside a loop, an if or a function, and used outside it.
        let scope = self.files.get(&span.file);
        if let Some(msg) = scope.and_then(|f| f.declared_inside(name, span)) {
            return self.fail_at("NameError", msg, span);
        }
        let (own, mut builtins) = env::visible_names_split(env);
        // A builtin can't be assigned to, so `count = 1` isn't a typo of round.
        if assigning {
            builtins.clear();
        }
        // The file's own names declared further on: not there yet, and not hidden by a name that is.
        let later: Vec<(Rc<str>, u32, &'static str)> = scope.map(FileScope::top_names).unwrap_or_default().into_iter().filter(|(n, ..)| !own.contains(n) && !builtins.contains(n)).collect();
        let hint = || scope.and_then(|f| f.import_hint(name, &self.sm, None));
        self.fail_at("NameError", undeclared_text(name, assigning, &own, &later, &builtins, &hint), span)
    }

    /// A write by position that didn't happen: the name's slot is a constant, or empty, so the
    /// name still means an outer one (5.6).
    #[cold]
    fn write_failed(&mut self, n: &Name, e: WriteError, env: &Env) -> Exec<()> {
        match e {
            WriteError::Const => self.assign_failed(n, AssignError::Const, env),
            WriteError::Empty(value) => self.assign_by_name(n, value, env),
        }
    }

    fn assign_by_name(&mut self, n: &Name, value: Value, env: &Env) -> Exec<()> {
        env::assign(env, &n.text, value).or_else(|e| self.assign_failed(n, e, env))
    }

    /// The error of a write by name; `env` has the names that an undeclared one's hint is found among.
    fn assign_failed(&mut self, n: &Name, e: AssignError, env: &Env) -> Exec<()> {
        match e {
            AssignError::NotDeclared => self.not_declared(&n.text, n.span, env, true),
            AssignError::Const => self.fail_at("TypeError", format!("cannot assign to constant '{}'", n.text), n.span),
            AssignError::Builtin => {
                self.fail_at("TypeError", format!("cannot assign to builtin '{}' — shadow it with let", n.text), n.span)
            }
        }
    }

    /// `target op= value`, a name's, once both sides are known (5.3): a string grows in place when it
    /// can (`in_place`), else `old op rhs` is stored.
    fn compound(&mut self, target: &Target, (op, op_span): (BinOp, Span), value: &Expr, old: Value, rhs: Value, env: &Env) -> Exec<()> {
        let Target::Name(n, loc) = target else { unreachable!("a name's assignment") };
        let old = match in_place(op, old, &rhs, |s, piece| match *loc {
            Loc::Slot { hops, index } => env::append_at(env, hops, index, s, piece),
            _ => Err(s),
        }) {
            Ok(()) => return Ok(()),
            Err(old) => old,
        };
        let new = ops::binop(op, &old, &rhs).or_else(|f| self.compound_failed(f, target, value, (&old, &rhs), (op, op_span)))?;
        self.store(n, *loc, new, env)
    }

    /// `old op rhs` in `target op= value`, for which `ops::binop` gave the error `f`: `ask_operator`'s, or an error at the
    /// operator, with where a null came from, as `binary_values` has it.
    #[cold]
    #[inline(never)]
    fn compound_failed(&mut self, f: Flow, target: &Target, value: &Expr, (old, rhs): (&Value, &Value), (op, at): (BinOp, Span)) -> Exec<Value> {
        let hint = match (old, rhs) {
            (Value::Null, _) => Some(target_null_hint(&self.sm, target)),
            (_, Value::Null) => Some(self.null_hint(value)),
            _ => None,
        };
        self.ask_operator(op, old, rhs, at, f).map_err(|f| self.raise(f.hint(hint), at))
    }

    /// `a op b`, for which `ops::binop` gave the error `f`: what the language of one of them says, when that has it
    /// (11.7), else `f`.
    #[cold]
    #[inline(never)]
    pub(crate) fn ask_operator(&mut self, op: BinOp, a: &Value, b: &Value, at: Span, f: Flow) -> Exec<Value> {
        let Some(h) = ops::asked(op, a, b) else { return Err(f) };
        let args = vec![a.clone(), b.clone()];
        if op == BinOp::NotIn {
            return self.handle_operator(h, BinOp::In.text(), args, at).map(|v| Value::Bool(!v.truthy()));
        }
        let joins = op == BinOp::Add && args.iter().any(|v| matches!(v, Value::Str(_)));
        let compares = matches!(op, BinOp::Eq | BinOp::Ne | BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge);
        self.handle_operator(h, op.text(), args, at).map_err(|f| {
            let hint = match &f {
                // The two types don't go together for its language: Python's TypeError, Lua's "attempt to add a 'string' with a 'table'".
                Flow::Error(e) if joins && (e.foreign_type.as_deref() == Some("TypeError") || e.message.starts_with("attempt to ")) => {
                    Some("to join text, use \"...${x}\" or str(x)".to_string())
                }
                // An array of numpy's or a table of pandas' compares item by item.
                Flow::Error(e) if compares && e.message.contains("is ambiguous") => {
                    Some(format!("a comparison gives one true or false in V2: to compare item by item, use a block, as in @py(h) {{ h {} 1 }}", op.text()))
                }
                _ => None,
            };
            f.hint(hint)
        })
    }

    /// `-v` the same way, for which `ops::neg` gave the error `f`.
    pub(crate) fn ask_neg(&mut self, v: &Value, at: Span, f: Flow) -> Exec<Value> {
        match v {
            Value::Handle(h) if h.has_operators() => self.handle_operator(h, "unary -", vec![v.clone()], at),
            _ => Err(f),
        }
    }

    /// Store `new` in the variable `n` (5.6).
    fn store(&mut self, n: &Name, loc: Loc, new: Value, env: &Env) -> Exec<()> {
        match loc {
            Loc::Slot { hops, index } => env::write(env, hops, index, new).or_else(|e| self.write_failed(n, e, env)),
            _ => self.assign_by_name(n, new, env),
        }
    }

    /// `target = value` / `target op= value`: the target's container and key are evaluated once,
    /// before the value (5.3). `+=` on two strs grows the target's string in place where it can.
    fn assign(&mut self, target: &Target, op: Option<(BinOp, Span)>, value: &Expr, env: &Env) -> Exec<()> {
        match target {
            Target::Name(n, loc) => match op {
                None => {
                    let new = self.eval(value, env)?;
                    self.store(n, *loc, new, env)
                }
                Some(op) => {
                    let Some(old) = self.read(&n.text, *loc, env) else { return self.not_declared(&n.text, n.span, env, true) };
                    let rhs = self.eval(value, env)?;
                    self.compound(target, op, value, old, rhs, env)
                }
            },
            Target::Member(obj, name) => {
                let o = self.eval(obj, env)?;
                match op {
                    None => {
                        let new = self.eval(value, env)?;
                        self.set_member_step(o, name, new)
                    }
                    Some(op) => {
                        let old = self.member(&o, name);
                        let old = self.at(old, name.span)?;
                        let rhs = self.eval(value, env)?;
                        self.member_compound_step(o, target, &op, value, old, rhs)
                    }
                }
            }
            Target::Index(obj, index, bracket) => {
                let o = self.eval(obj, env)?;
                let k = self.eval(index, env)?;
                match op {
                    None => {
                        let new = self.eval(value, env)?;
                        self.set_index_step(o, k, new, *bracket)
                    }
                    Some(op) => {
                        let old = self.index(&o, &k, *bracket);
                        let old = self.at(old, *bracket)?;
                        let rhs = self.eval(value, env)?;
                        self.index_compound_step(o, k, target, &op, value, old, rhs)
                    }
                }
            }
        }
    }

    /// `o.name = new`, `o` and `new` known; `o` goes after (5.3). Compiled code calls these
    /// steps too (5.12).
    pub(super) fn set_member_step(&mut self, o: Value, name: &Name, new: Value) -> Exec<()> {
        let r = self.set_member(&o, name, new);
        self.at(r, name.span)
    }

    /// `target op= value`, `o`'s member, the old value read before `value` gave `rhs`: a string
    /// grows in place where it can, else `old op rhs` is stored; `old` and `rhs` go before the
    /// store, `o` after it.
    pub(super) fn member_compound_step(&mut self, o: Value, target: &Target, &(op, op_span): &(BinOp, Span), value: &Expr, old: Value, rhs: Value) -> Exec<()> {
        let Target::Member(_, name) = target else { unreachable!("a member's assignment") };
        let old = match in_place(op, old, &rhs, |s, piece| match &o {
            Value::Dict(d) => grow_entry(d, &name.text, s, piece),
            _ => Err(s),
        }) {
            Ok(()) => return Ok(()),
            Err(old) => old,
        };
        let new = ops::binop(op, &old, &rhs).or_else(|f| self.compound_failed(f, target, value, (&old, &rhs), (op, op_span)))?;
        drop(old);
        drop(rhs);
        self.set_member_step(o, name, new)
    }

    /// `o[k] = new`, all known; `k` then `o` go after.
    pub(super) fn set_index_step(&mut self, o: Value, k: Value, new: Value, bracket: Span) -> Exec<()> {
        let r = self.set_index(&o, &k, new, bracket);
        self.at(r, bracket)
    }

    /// `target op= value`, `o[k]`, as `member_compound_step`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn index_compound_step(&mut self, o: Value, k: Value, target: &Target, &(op, op_span): &(BinOp, Span), value: &Expr, old: Value, rhs: Value) -> Exec<()> {
        let Target::Index(_, _, bracket) = target else { unreachable!("an item's assignment") };
        let old = match in_place(op, old, &rhs, |s, piece| match (&o, &k) {
            (Value::List(l), Value::Int(i)) => {
                let mut items = l.borrow_mut();
                match normalize(*i, items.len()) {
                    Some(n) => env::grow(&mut items[n], s, piece),
                    None => Err(s),
                }
            }
            (Value::Dict(d), Value::Str(key)) => grow_entry(d, key, s, piece),
            _ => Err(s),
        }) {
            Ok(()) => return Ok(()),
            Err(old) => old,
        };
        let new = ops::binop(op, &old, &rhs).or_else(|f| self.compound_failed(f, target, value, (&old, &rhs), (op, op_span)))?;
        drop(old);
        drop(rhs);
        self.set_index_step(o, k, new, *bracket)
    }

    /// `while`: its body in a frame of its own each time, or in `shared` (`Body.reusable`), made
    /// on the first time and renewed and left each time as a fresh one would be (5.6).
    fn exec_while(&mut self, cond: &Expr, body: &Body, env: &Env, shared: &mut Option<Env>) -> Exec<()> {
        while self.condition(cond, env)? {
            let r = match &body.layout {
                Some(layout) if body.reusable => {
                    let frame = env::shared_frame(shared, layout, env);
                    let r = self.exec_in(body, frame);
                    env::end_iteration(frame);
                    r
                }
                _ => self.exec_body(body, env),
            };
            match r {
                Ok(()) | Err(Flow::Continue) => {}
                Err(Flow::Break) => break,
                Err(other) => return Err(other),
            }
        }
        Ok(())
    }

    /// One loop iteration in a fresh frame holding the loop variables (5.6), or, for a body
    /// nothing can keep its frame from (`Body.reusable`), in `shared`: made on the first
    /// iteration, renewed for each later one as `new_frame` would make it and left as `leave`
    /// leaves (`env::shared_frame`, `env::end_iteration`). This is for variables whose release
    /// nothing can see (ints, floats, strings); `item_iteration` is for the rest. `Ok(false)`
    /// ends the loop.
    fn iteration(&mut self, body: &Body, env: &Env, vars: LoopVars, shared: &mut Option<Env>) -> Exec<bool> {
        let ((n, v), second) = vars;
        let layout = body.layout.as_ref().expect("a loop body has a frame");
        let r = if body.reusable {
            let frame = env::shared_frame(shared, layout, env);
            declare_at(frame, n.slot, v, false);
            if let Some((n, v)) = second {
                declare_at(frame, n.slot, v, false);
            }
            let r = self.exec_in(body, frame);
            env::end_iteration(frame);
            r
        } else {
            let frame = new_frame(layout, Some(env));
            declare_at(&frame, n.slot, v, false);
            if let Some((n, v)) = second {
                declare_at(&frame, n.slot, v, false);
            }
            let r = self.exec_in(body, &frame);
            env::leave(frame);
            r
        };
        match r {
            Ok(()) | Err(Flow::Continue) => Ok(true),
            Err(Flow::Break) => Ok(false),
            Err(other) => Err(other),
        }
    }

    /// `iteration` for a list's, a dict's or a handle's items, whose release the program can see
    /// (a handle's goes to its worker): the frame holds copies of the loop variables, and the
    /// loop's own go after it, so they are released last, as when each iteration had a frame of
    /// its own. Scalars need no copies.
    fn item_iteration(&mut self, body: &Body, env: &Env, vars: LoopVars, shared: &mut Option<Env>) -> Exec<bool> {
        let scalar = |v: &Value| matches!(v, Value::Null | Value::Bool(_) | Value::Int(_) | Value::Float(_));
        if scalar(&vars.0 .1) && vars.1.as_ref().is_none_or(|(_, v)| scalar(v)) {
            return self.iteration(body, env, vars, shared);
        }
        self.kept_iteration(body, env, vars, shared)
    }

    #[inline(never)]
    fn kept_iteration(&mut self, body: &Body, env: &Env, vars: LoopVars, shared: &mut Option<Env>) -> Exec<bool> {
        let _own = (vars.0 .1.clone(), vars.1.as_ref().map(|(_, v)| v.clone()));
        self.iteration(body, env, vars, shared)
    }

    /// `for` evaluates its iterable once and walks a snapshot of it (5.8).
    fn exec_for(&mut self, first: &Name, second: Option<&Name>, iter: &ForIter, body: &Body, env: &Env) -> Exec<()> {
        let mut shared = None;
        let r = self.exec_for_in(first, second, iter, body, env, &mut shared);
        if let Some(frame) = shared {
            env::pool(frame);
        }
        r
    }

    fn exec_for_in(&mut self, first: &Name, second: Option<&Name>, iter: &ForIter, body: &Body, env: &Env, shared: &mut Option<Env>) -> Exec<()> {
        // With two variables, the first gets the index (the key for a dict).
        let pair = |a: Value, b: Value| -> LoopVars {
            match second {
                Some(s) => ((first, a), Some((s, b))),
                None => ((first, b), None),
            }
        };
        match iter {
            ForIter::Range(a, b) => {
                let lo = self.eval(a, env)?;
                let hi = self.eval(b, env)?;
                let (lo, hi) = match (&lo, &hi) {
                    (Value::Int(x), Value::Int(y)) => (*x, *y),
                    _ => {
                        let (bad, at) = if matches!(lo, Value::Int(_)) { (&hi, b.span) } else { (&lo, a.span) };
                        return self.no_bound(bad, at);
                    }
                };
                let mut i = lo;
                while i < hi {
                    if !self.iteration(body, env, ((first, Value::Int(i)), None), shared)? {
                        break;
                    }
                    i += 1;
                }
            }
            // `for i in range(n)`: counts as `0..n` does, without making the list (5.8).
            ForIter::Value(e) => match self.builtin_range(e, env)? {
                Some(args) => {
                    let (start, step, count) = self.at(super::builtins::range_bounds(&args), e.span)?;
                    let mut x = start as i128;
                    for i in 0..count {
                        if !self.iteration(body, env, pair(Value::Int(i as i64), Value::Int(x as i64)), shared)? {
                            break;
                        }
                        x += step as i128;
                    }
                }
                None => match self.eval(e, env)? {
                    // Python's `for k, v in d.items()` unpacks each pair; V2's two variables would be
                    // its index and the pair (5.8).
                    Value::Handle(_) | Value::List(_) if second.is_some() && pairs_call(e).is_some() => return Err(self.pairs_error(e, first, second)),
                    Value::List(l) => {
                        let items = l.borrow().clone();
                        for (i, x) in items.into_iter().enumerate() {
                            if !self.item_iteration(body, env, pair(Value::Int(i as i64), x), shared)? {
                                break;
                            }
                        }
                    }
                    Value::Dict(d) => {
                        let entries: Vec<(Rc<str>, Value)> = d.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
                        for (k, v) in entries {
                            let vars = match second {
                                Some(s) => ((first, Value::Str(k.into())), Some((s, v))),
                                None => ((first, Value::Str(k.into())), None),
                            };
                            if !self.item_iteration(body, env, vars, shared)? {
                                break;
                            }
                        }
                    }
                    Value::Str(s) => {
                        for (i, ch) in s.chars().enumerate() {
                            if !self.iteration(body, env, pair(Value::Int(i as i64), Value::Str(super::value::Str::char(ch))), shared)? {
                                break;
                            }
                        }
                    }
                    Value::Bytes(b) => {
                        for (i, byte) in b.iter().enumerate() {
                            if !self.iteration(body, env, pair(Value::Int(i as i64), Value::Int(*byte as i64)), shared)? {
                                break;
                            }
                        }
                    }
                    Value::Handle(h) => self.for_handle(&h, first, second, body, env, e.span, shared)?,
                    other => return Err(self.cannot_iterate(&other, e)),
                },
            },
        }
        Ok(())
    }

    /// `for k, v in x.items()`: V2's two variables would be an index and the pair (5.8).
    #[cold]
    pub(super) fn pairs_error(&self, e: &Expr, first: &Name, second: Option<&Name>) -> Flow {
        let (message, hint) = pairs_texts(&self.sm, e, first, second).expect("a loop over pairs");
        self.raise(flow("TypeError", message).hint(Some(hint)), e.span)
    }

    /// `for` over a value that has no items.
    #[cold]
    pub(super) fn cannot_iterate(&self, other: &Value, e: &Expr) -> Flow {
        let hint = match other {
            Value::Int(n) => Some(format!("to count, write for i in 0..{n} (0 up to {})", n.wrapping_sub(1))),
            Value::Null => Some(loop_null_hint(&self.sm, e)),
            _ => None,
        };
        self.raise(flow("TypeError", format!("cannot iterate over {}", other.type_name())).hint(hint), e.span)
    }

    /// `for` over a handle (11.4): batches of items from the worker's iterator. A mapping gives
    /// `[key, value]` pairs, so one variable is the key and two are key and value, as for a
    /// dict; anything else gives items, or index and item, as for a list.
    #[allow(clippy::too_many_arguments)]
    fn for_handle(&mut self, h: &HandleRef, first: &Name, second: Option<&Name>, body: &Body, env: &Env, at: Span, shared: &mut Option<Env>) -> Exec<()> {
        let (it, mapping) = self.handle_iter(h, second.is_some(), at)?;
        let mut index = 0;
        loop {
            let (items, done) = self.handle_next(&it, at)?;
            for item in items {
                let vars = if mapping {
                    let Some((k, v)) = mapping_pair(&item) else {
                        return self.fail_at("ProtocolError", format!("language '{}' sent a mapping item that is not a pair", h.tag), at);
                    };
                    ((first, k), second.map(|s| (s, v)))
                } else {
                    match second {
                        Some(s) => ((first, Value::Int(index)), Some((s, item))),
                        None => ((first, item), None),
                    }
                };
                index += 1;
                if !self.item_iteration(body, env, vars, shared)? {
                    return Ok(());
                }
            }
            if done {
                return Ok(());
            }
        }
    }

    /// `try`/`catch`/`finally` (5.8): `catch` sees errors only; `finally` runs after every
    /// outcome and replaces it only if it does not complete normally.
    fn exec_try(&mut self, body: &Body, catch: Option<&(Option<Name>, Body)>, finally: Option<&Body>, env: &Env) -> Exec<()> {
        let mut outcome = self.exec_body(body, env);
        // After an interrupt no `catch` or `finally` runs (6.5).
        stop_if_interrupted();
        if let (Err(Flow::Error(e)), Some((name, cbody))) = (&outcome, catch) {
            let e = e.clone();
            let frame = new_frame(cbody.layout.as_ref().expect("a catch body has a frame"), Some(env));
            if let Some(n) = name {
                declare_at(&frame, n.slot, Value::Error(e), false);
            }
            outcome = self.exec_in(cbody, &frame);
            env::leave(frame);
        }
        stop_if_interrupted();
        if let Some(f) = finally {
            if !matches!(outcome, Err(Flow::Exit(_))) {
                self.exec_body(f, env)?;
            }
        }
        outcome
    }

    // -- expressions ------------------------------------------------------------------------------

    /// The common expressions. Everything else is in `eval_other`, for the reason `exec` gives.
    #[inline]
    pub fn eval(&mut self, e: &Expr, env: &Env) -> Exec<Value> {
        match &e.kind {
            ExprKind::Int(n) => Ok(Value::Int(*n)),
            ExprKind::Name(_, Loc::Slot { hops, index }) => match env::read(env, *hops, *index) {
                Some(v) => Ok(v),
                None => self.eval_other(e, env),
            },
            ExprKind::Binary(op, span, a, b) => self.binary(*op, *span, a, b, env),
            ExprKind::Call { callee, args, .. } if matches!(callee.kind, ExprKind::Name(..)) => self.call_name(callee, args, env),
            _ => self.eval_other(e, env),
        }
    }

    /// `f(args)`: the usual call, without the postfix chain's machinery. The stack guard is in
    /// the call itself.
    fn call_name(&mut self, callee: &Expr, args: &[Arg], env: &Env) -> Exec<Value> {
        let f = match &callee.kind {
            ExprKind::Name(_, Loc::Slot { hops, index }) => match env::read(env, *hops, *index) {
                Some(v) => v,
                None => self.eval(callee, env)?,
            },
            _ => self.eval(callee, env)?,
        };
        if !matches!(f, Value::Func(_) | Value::Handle(_)) {
            if let Some(flow) = self.hidden_builtin(callee, &f) {
                return Err(flow);
            }
        }
        if let Some(v) = self.direct_call(&f, args, env, callee.span)? {
            return Ok(v);
        }
        let (pos, named) = self.args(args, env)?;
        self.call_value(&f, pos, named, callee.span).inspect_err(|flow| self.decimal_comma_args(flow, &f, args))
    }

    /// `let str = ""`, then `str(i)`: the variable hides the builtin of that name (5.7).
    #[cold]
    #[inline(never)]
    fn hidden_builtin(&self, callee: &Expr, f: &Value) -> Option<Flow> {
        let ExprKind::Name(name, _) = &callee.kind else { return None };
        if !super::builtins::BUILTINS.iter().any(|b| b.name == &**name) {
            return None;
        }
        let err = flow("TypeError", format!("'{name}' is {} here, not a function", f.a_type_name()))
            .hint(Some(format!("a variable named '{name}' hides V2's {name}(): give the variable another name")));
        Some(self.raise(err, callee.span))
    }

    /// `sleep(0,5)`: an `ArityError` of a builtin given more arguments than it takes, two or more
    /// of them number literals with a `,` and no space between each, a decimal comma or thousands
    /// (`len(1,500)`, `len(1,234,567.89)`; 2.4). `round(2,5)` is a call.
    #[cold]
    fn decimal_comma_args(&self, flow: &Flow, f: &Value, args: &[Arg]) {
        let (Flow::Error(e), Value::Func(c)) = (flow, f) else { return };
        let Callable::Builtin(def) = &**c else { return };
        if &*e.kind != "ArityError" || def.params.iter().any(|p| p.rest) || args.len() <= def.params.len() {
            return;
        }
        if let Some(hint) = crate::syntax::lexer::decimal_comma_args(&self.sm, args) {
            let _ = e.hint.set(hint.into());
        }
    }

    /// `a op b`, with the int cases `ops::binop` would reach anyway done here. Overflow goes on to
    /// `binop`, which raises it. The parser bounds an expression's height (4.1), so no guard.
    fn binary(&mut self, op: BinOp, span: Span, a: &Expr, b: &Expr, env: &Env) -> Exec<Value> {
        // Two operands that are ints to read (a literal, a variable): no values made or dropped.
        if let Some(p) = self.peek_int(a, env) {
            if let Some(q) = self.peek_int(b, env) {
                if let Some(v) = int_op(op, p, q) {
                    return Ok(v);
                }
            }
        }
        let x = self.leaf(a, env)?;
        let y = self.leaf(b, env)?;
        if let (&Value::Int(p), &Value::Int(q)) = (&x, &y) {
            if let Some(v) = int_op(op, p, q) {
                // Two ints need no dropping, and this is the hottest path there is.
                std::mem::forget((x, y));
                return Ok(v);
            }
        }
        self.binary_values(op, span, a, b, x, y)
    }

    /// `binary` for anything but the int fast path: kept out of it, so its frame stays small.
    #[inline(never)]
    fn binary_values(&mut self, op: BinOp, span: Span, a: &Expr, b: &Expr, x: Value, y: Value) -> Exec<Value> {
        let r = ops::binop(op, &x, &y).or_else(|f| self.ask_operator(op, &x, &y, span, f));
        // `doppelt(4) + 1` with a doppelt that has no return: where the null came from.
        if let (Err(Flow::Error(err)), true) = (&r, matches!(x, Value::Null) || matches!(y, Value::Null)) {
            let _ = err.hint.set(self.null_hint(if matches!(x, Value::Null) { a } else { b }).into());
        }
        self.at(r, span)
    }

    /// For `range(a, b)` with plain positional arguments, where `range` is the builtin: the
    /// arguments, evaluated. `None` for anything else, evaluating nothing.
    fn builtin_range(&mut self, e: &Expr, env: &Env) -> Exec<Option<Vec<Value>>> {
        let ExprKind::Call { callee, args, .. } = &e.kind else { return Ok(None) };
        let ExprKind::Name(n, _) = &callee.kind else { return Ok(None) };
        if &**n != "range" || !args.iter().all(|a| matches!(a, Arg::Pos(_))) {
            return Ok(None);
        }
        let f = self.eval(callee, env)?;
        if !matches!(&f, Value::Func(c) if matches!(&**c, Callable::Builtin(def) if def.name == "range")) {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(args.len());
        for a in args {
            if let Arg::Pos(x) = a {
                out.push(self.eval(x, env)?);
            }
        }
        Ok(Some(out))
    }

    /// Where the null that `e` gave came from (`null_hint`).
    #[cold]
    fn null_hint(&self, e: &Expr) -> String {
        null_hint(&self.sm, e)
    }

    /// `e`, the unary minus of `v`, for which `ops::neg` gave the error `f`: `ask_neg`'s, or an error with where a null came
    /// from (5.3). `v` goes after.
    #[cold]
    #[inline(never)]
    fn neg_failed(&mut self, f: Flow, e: &Expr, v: Value) -> Exec<Value> {
        let ExprKind::Unary(_, span, x) = &e.kind else { unreachable!("a unary minus") };
        // (Nothing for an item or a member: `x` is the only operand, and the error says that it is null.)
        let hint = if matches!(v, Value::Null) { null_source(&self.sm, x) } else { None };
        self.ask_neg(&v, *span, f).map_err(|f| self.raise(f.hint(hint), *span))
    }

    #[inline(never)]
    fn eval_other(&mut self, e: &Expr, env: &Env) -> Exec<Value> {
        self.guard(e.span)?;
        Ok(match &e.kind {
            ExprKind::Null => Value::Null,
            ExprKind::Bool(b) => Value::Bool(*b),
            ExprKind::Int(n) => Value::Int(*n),
            ExprKind::Float(x) => Value::Float(*x),
            ExprKind::Str(s) => Value::Str(s.clone().into()),
            ExprKind::Bytes(b) => Value::Bytes(b.clone()),
            ExprKind::Name(n, loc) => match self.read(n, *loc, env) {
                Some(v) => v,
                None => return self.not_declared(n, e.span, env, false),
            },
            ExprKind::FStr(parts) => Value::Str(self.fstring(parts, env)?.into()),
            ExprKind::List(items) => {
                let mut out = Vec::with_capacity(items.len());
                for x in items {
                    out.push(self.eval(x, env)?);
                }
                Value::list(out)
            }
            ExprKind::Dict(entries) => {
                let mut map = DictMap::with_capacity(entries.len());
                for (k, x) in entries {
                    let key = match k {
                        DictKey::Str(s, _) => s.clone(),
                        DictKey::Computed(ke) => match self.eval(ke, env)? {
                            Value::Str(s) => Rc::from(&s),
                            other => return self.fail_at("TypeError", format!("dict keys must be str, got {}", other.type_name()), ke.span),
                        },
                    };
                    let v = self.eval(x, env)?;
                    map.insert(key, v);
                }
                Value::dict(map)
            }
            ExprKind::Unary(op, _, x) => {
                let v = self.eval(x, env)?;
                match op {
                    UnOp::Not => Value::Bool(!v.truthy()),
                    UnOp::Neg => ops::neg(&v).or_else(|f| self.neg_failed(f, e, v))?,
                }
            }
            ExprKind::Binary(op, span, a, b) => self.binary(*op, *span, a, b, env)?,
            ExprKind::And(a, b) => {
                let x = self.eval(a, env)?;
                if x.truthy() { self.eval(b, env)? } else { x }
            }
            ExprKind::Or(a, b) => {
                let x = self.eval(a, env)?;
                if x.truthy() { x } else { self.eval(b, env)? }
            }
            ExprKind::Coalesce(a, b) => match self.eval(a, env)? {
                Value::Null => self.eval(b, env)?,
                x => x,
            },
            ExprKind::Ternary(c, a, b) => {
                if self.eval(c, env)?.truthy() {
                    self.eval(a, env)?
                } else {
                    self.eval(b, env)?
                }
            }
            ExprKind::Call { .. } | ExprKind::Index { .. } | ExprKind::Slice { .. } | ExprKind::Member { .. } => {
                self.chain(e, env)?.unwrap_or(Value::Null)
            }
            ExprKind::OptChain(x) => self.chain(x, env)?.unwrap_or(Value::Null),
            ExprKind::Func(decl) => self.closure(decl, env),
            ExprKind::Block(b) => self.exec_block(b, env, true)?,
        })
    }

    /// For a member of an imported class or function (13.4), the object itself: a Proxy of a py,
    /// js or lua session is fetched once for the run, a route is followed to its target, and so on
    /// while the result is one of those, up to 9.7's depth (which a cycle reaches). `None` for any
    /// other value, whose members are its own.
    pub(crate) fn members_of(&mut self, o: &Value, at: Span) -> Exec<Option<Value>> {
        let follow = |v: &Value, it: &Interp| match v {
            Value::Func(f) => match &**f {
                Callable::Route { .. } => true,
                Callable::Proxy { session, .. } => matches!(&*it.sessions[*session].key, "py" | "js" | "lua"),
                _ => false,
            },
            _ => false,
        };
        if !follow(o, self) {
            return Ok(None);
        }
        let mut v = o.clone();
        for _ in 0..crate::engines::session::MAX_XDEPTH {
            let Value::Func(f) = &v else { break };
            v = match &**f {
                Callable::Route { route, .. } => self.route_target(*route, at)?,
                Callable::Proxy { session, unit, name } => self.proxy_fetch(*session, unit.clone(), name.clone(), at)?,
                _ => break,
            };
            if !follow(&v, self) {
                return Ok(Some(v));
            }
        }
        Err(self.raise(crate::engines::session::depth_error(), at))
    }

    /// The object a Proxy names, as a handle, fetched once for the run (13.4): an action unit
    /// whose value is a list of its arg, the Proxy, which goes home as itself (11.8); in a list,
    /// so a thenable or awaitable class isn't awaited. Lua writes the list as a table.
    fn proxy_fetch(&mut self, s: SessionId, unit: Rc<str>, name: Rc<str>, at: Span) -> Exec<Value> {
        let key = (s, unit, name);
        if let Some(v) = self.proxy_objects.get(&key) {
            return Ok(v.clone());
        }
        let (_, unit, name) = &key;
        let args = vec![("v2_target".into(), crate::engines::vep::Part::Json(serde_json::json!({"$v2": "fn", "unit": &**unit, "name": &**name})))];
        let file = self.sm.file(at.file).path.to_string_lossy().into_owned();
        let lang = self.sessions[s].key.clone();
        let frame = crate::engines::vep::load(crate::engines::vep::Load {
            unit: "v2:member",
            definition: false,
            lang: &lang,
            file: &file,
            // Line 0: no line of the file, whose text the adapter remembers for traces (12.6).
            line: 0,
            source: if &*lang == "lua" { "{v2_target}" } else { "[v2_target]" },
            args,
            imports: Vec::new(),
            exports: Vec::new(),
            want_value: true,
        });
        let reply = self.request(s, frame, &format!("{name}'s members"), at)?;
        let v = match reply.value {
            Value::List(l) => l.borrow().first().cloned().unwrap_or(Value::Null),
            other => other,
        };
        self.proxy_objects.insert(key, v.clone());
        Ok(v)
    }

    /// `o.name`, `o` known (5.5): a waiting import settled first. `o` goes before the result is
    /// given back, as `chain`'s own local went. Compiled code calls the step helpers too (5.12).
    pub(crate) fn member_step(&mut self, o: Value, name: &Name) -> Exec<Value> {
        let o = self.settled(o, name.span)?;
        let r = self.member(&o, name);
        self.at(r, name.span)
    }

    /// `obj[k]`, both known, with its hints; then `k` and `o` go, in that order.
    pub(super) fn index_step(&mut self, obj: &Expr, bracket: Span, o: Value, k: Value) -> Exec<Value> {
        let r = self.index(&o, &k, bracket);
        if let (Err(Flow::Error(e)), Value::Null) = (&r, &o) {
            let _ = e.hint.set(index_null_hint(&self.sm, obj).into());
        }
        // `args()[0]` with no argument given: the script can say it needs one.
        if let (Err(Flow::Error(e)), ExprKind::Call { callee, .. }, Value::Int(i)) = (&r, &obj.kind, &k) {
            if &*e.kind == "IndexError" && matches!(&callee.kind, ExprKind::Name(n, _) if &**n == "args") {
                let _ = e.hint.set(format!("the script was given fewer arguments: use args().get({i}, \"default\") for one that may be missing, or check len(args()) first").into());
            }
        }
        // `words[1]` when the player typed one word.
        if let (Err(Flow::Error(e)), Value::List(_)) = (&r, &o) {
            if &*e.kind == "IndexError" {
                let _ = e.hint.set("xs.get(i, default) gives a default past the end; or check len(xs) first".into());
            }
        }
        self.at(r, bracket)
    }

    /// `o[lo:hi]`, all known; then `hi`, `lo` and `o` go, in that order.
    pub(super) fn slice_step(&mut self, bracket: Span, o: Value, lo: Option<Value>, hi: Option<Value>) -> Exec<Value> {
        let r = self.slice(&o, lo.as_ref(), hi.as_ref(), bracket);
        self.at(r, bracket)
    }

    /// What `obj.name(…)` calls, `o` settled, before its arguments (5.5), with the hint for
    /// `input().strip()` at the input's end.
    fn method_target_step(&self, o: &Value, obj: &Expr, name: &Name) -> Exec<MethodTarget> {
        match self.method_target(o, name) {
            Err(Flow::Error(e)) if matches!(o, Value::Null) && reads_input(obj) => {
                let _ = e.hint.set("input() gives null when the input has ended: check it first, as in let line = input(); if line == null { break }".into());
                Err(Flow::Error(e))
            }
            other => other,
        }
    }

    /// A postfix step. `None` means a `?.` met `null`: the whole chain is `null` and nothing
    /// after it is evaluated, arguments included (5.5).
    fn chain(&mut self, e: &Expr, env: &Env) -> Exec<Option<Value>> {
        match &e.kind {
            ExprKind::Member { obj, name, optional } => {
                let Some(o) = self.chain(obj, env)? else { return Ok(None) };
                if *optional && matches!(o, Value::Null) {
                    return Ok(None);
                }
                Ok(Some(self.member_step(o, name)?))
            }
            ExprKind::Index { obj, index, bracket } => {
                let Some(o) = self.chain(obj, env)? else { return Ok(None) };
                let k = self.eval(index, env)?;
                Ok(Some(self.index_step(obj, *bracket, o, k)?))
            }
            ExprKind::Slice { obj, lo, hi, bracket } => {
                let Some(o) = self.chain(obj, env)? else { return Ok(None) };
                let lo = match lo {
                    Some(x) => Some(self.eval(x, env)?),
                    None => None,
                };
                let hi = match hi {
                    Some(x) => Some(self.eval(x, env)?),
                    None => None,
                };
                Ok(Some(self.slice_step(*bracket, o, lo, hi)?))
            }
            ExprKind::Call { callee, args, paren } => {
                self.guard(*paren)?;
                if let ExprKind::Member { obj, name, optional } = &callee.kind {
                    let Some(o) = self.chain(obj, env)? else { return Ok(None) };
                    if *optional && matches!(o, Value::Null) {
                        return Ok(None);
                    }
                    let o = self.settled(o, name.span)?;
                    // An imported class's own method: the object is the receiver (13.4).
                    let o = self.members_of(&o, name.span)?.unwrap_or(o);
                    let target = self.method_target_step(&o, obj, name)?;
                    let (pos, named) = self.args(args, env)?;
                    return Ok(Some(self.call_method(&o, name, target, pos, named)?));
                }
                let Some(f) = self.chain(callee, env)? else { return Ok(None) };
                // The caret goes at the callee's name, else at the `(` (2.2).
                let at = if matches!(callee.kind, ExprKind::Name(..)) { callee.span } else { *paren };
                if let Some(v) = self.direct_call(&f, args, env, at)? {
                    return Ok(Some(v));
                }
                let (pos, named) = self.args(args, env)?;
                Ok(Some(self.call_value(&f, pos, named, at).inspect_err(|flow| self.decimal_comma_args(flow, &f, args))?))
            }
            _ => Ok(Some(self.eval(e, env)?)),
        }
    }

    /// The usual call: a V2 function given plain arguments (positional ones, then named ones; no
    /// `...`, no rest parameter), which bind without the binder's vectors: each argument goes to
    /// its parameter, and the parameters left take their defaults in order, in the call's frame,
    /// as `run_closure_in` does. `None`: not such a call, or one the binder would refuse (too many
    /// arguments, an unknown name, a value given twice, a required parameter left out), which
    /// `call_value` then raises as before, nothing having been evaluated.
    fn direct_call(&mut self, f: &Value, args: &[Arg], env: &Env, at: Span) -> Exec<Option<Value>> {
        let Value::Func(c) = f else { return Ok(None) };
        match &**c {
            Callable::Native(nf) => return self.direct_native(nf, args, env, at),
            // An `@import` settled at its first use (12.7): what it stands for, directly.
            Callable::Waiting { resolved, .. } => {
                return match resolved.get() {
                    Some(target) => {
                        let target = target.clone();
                        self.direct_call(&target, args, env, at)
                    }
                    None => Ok(None),
                };
            }
            _ => {}
        }
        let Callable::Closure { decl, env: captured, name } = &**c else { return Ok(None) };
        let params = &decl.params;
        if decl.rest.is_some() || args.len() > params.len() {
            return Ok(None);
        }
        // Exactly its positional parameters: each straight into its slot (parameter i is slot i).
        if args.len() == params.len() && args.iter().all(|a| matches!(a, Arg::Pos(_))) {
            // A compiled body: the same, with a window for the frame (5.12).
            if let Some(code) = vm::compiled(decl) {
                return self.direct_compiled(code, captured, name, args, env, at).map(Some);
            }
            let frame = new_frame(&decl.layout, Some(captured));
            for (i, a) in args.iter().enumerate() {
                let Arg::Pos(x) = a else { unreachable!("checked above") };
                let v = self.leaf(x, env)?;
                declare_at(&frame, i as u32, v, false);
            }
            self.enter(name, at)?;
            let r = self.run_body(decl, &frame);
            self.end_call();
            env::leave(frame);
            return r.map(Some);
        }
        self.direct_call_named(decl, captured, name, args, env, at)
    }

    /// A native function (`extern`, a compiled export) given exactly its positional arguments:
    /// they are evaluated into an array on the stack, not the binder's vectors (16.7). `None`:
    /// anything else, which `call_value` raises as before, nothing having been evaluated.
    #[inline(never)]
    fn direct_native(&mut self, nf: &crate::ffi::call::NativeFn, args: &[Arg], env: &Env, at: Span) -> Exec<Option<Value>> {
        const MAX: usize = 8;
        if args.len() > MAX || args.len() != nf.sig.params.len() || !args.iter().all(|a| matches!(a, Arg::Pos(_))) {
            return Ok(None);
        }
        let mut values: [Value; MAX] = std::array::from_fn(|_| Value::Null);
        for (slot, a) in values.iter_mut().zip(args) {
            let Arg::Pos(x) = a else { unreachable!("checked above") };
            *slot = self.leaf(x, env)?;
        }
        self.call_native(nf, &values[..args.len()], false, at).map(Some)
    }

    /// `direct_call` with named arguments or defaults to fill (5.7): kept out of its fast path,
    /// whose frame stays small.
    #[inline(never)]
    fn direct_call_named(&mut self, decl: &Rc<FuncDecl>, captured: &Env, name: &Rc<str>, args: &[Arg], env: &Env, at: Span) -> Exec<Option<Value>> {
        if args.iter().any(|a| matches!(a, Arg::Spread(_))) {
            return Ok(None);
        }
        let names = args.iter().map(|a| match a {
            Arg::Named(n, _) => Some(&*n.text),
            _ => None,
        });
        let Some(to) = named_binding(decl, args.len(), names) else { return Ok(None) };
        let mut values: [Option<Value>; MAX_DIRECT] = Default::default();
        for (i, a) in args.iter().enumerate() {
            let (Arg::Pos(x) | Arg::Named(_, x)) = a else { unreachable!("checked above") };
            match self.leaf(x, env) {
                Ok(v) => values[to[i] as usize] = Some(v),
                Err(flow) => {
                    // Released as the binder's path releases them: the named arguments given so
                    // far, in order, then the positional ones.
                    for (j, b) in args[..i].iter().enumerate() {
                        if matches!(b, Arg::Named(..)) {
                            drop(values[to[j] as usize].take());
                        }
                    }
                    drop(values);
                    return Err(flow);
                }
            }
        }
        self.call_named_values(decl, captured, name, values, at).map(Some)
    }

    /// A call whose arguments are evaluated (compiled code's calls with named or spread arguments,
    /// or not exactly a closure's parameters, 5.12), the way the walker makes it: `direct_call`'s
    /// path for a closure (`target`: a settled import's, as `direct_call` held it), else
    /// `call_value`.
    pub(super) fn call_gathered(&mut self, f: &Value, target: Option<&Value>, pos: Vec<Value>, named: Named, args: &[Arg], at: Span) -> Exec<Value> {
        let (pos, named) = if args.iter().any(|a| matches!(a, Arg::Spread(_))) {
            (pos, named)
        } else {
            match self.named_direct(target.unwrap_or(f), pos, named, at) {
                Ok(r) => return r,
                Err(back) => back,
            }
        };
        self.call_value(f, pos, named, at).inspect_err(|flow| self.decimal_comma_args(flow, f, args))
    }

    /// `direct_call_named`'s path for `f`, its arguments evaluated; `Err` gives them back when
    /// `f` isn't a closure they bind to that way (the binder's path then).
    #[allow(clippy::type_complexity)]
    fn named_direct(&mut self, f: &Value, pos: Vec<Value>, named: Named, at: Span) -> Result<Exec<Value>, (Vec<Value>, Named)> {
        let Value::Func(c) = f else { return Err((pos, named)) };
        let Callable::Closure { decl, env: captured, name } = &**c else { return Err((pos, named)) };
        let names = pos.iter().map(|_| None).chain(named.iter().map(|(n, _)| Some(&**n)));
        let Some(to) = named_binding(decl, pos.len() + named.len(), names) else { return Err((pos, named)) };
        let mut values: [Option<Value>; MAX_DIRECT] = Default::default();
        for (i, v) in pos.into_iter().chain(named.into_iter().map(|(_, v)| v)).enumerate() {
            values[to[i] as usize] = Some(v);
        }
        Ok(self.call_named_values(decl, captured, name, values, at))
    }

    /// `direct_call_named` once its arguments are in their parameters' places: enter, the frame,
    /// the parameters left taking their defaults in it, the body. Compiled code's calls with
    /// named arguments or defaults end here too (5.12).
    pub(super) fn call_named_values(&mut self, decl: &FuncDecl, captured: &Env, name: &Rc<str>, mut values: [Option<Value>; MAX_DIRECT], at: Span) -> Exec<Value> {
        if let Some(code) = vm::compiled(decl).filter(|c| c.fills(|i| values[i].is_some())) {
            let base = self.window(code.nregs);
            for (i, v) in values.into_iter().take(decl.params.len()).enumerate() {
                *self.reg(base + i) = v;
            }
            return self.call_filled(code, captured, name, base, at);
        }
        self.enter(name, at)?;
        let frame = new_frame(&decl.layout, Some(captured));
        let r = match self.fill_params(decl, &frame, values.iter_mut().map(Option::take)) {
            Ok(()) => self.run_body(decl, &frame),
            // What no parameter took goes before the frame, as the binder's path has it.
            Err(flow) => {
                drop(values);
                Err(flow)
            }
        };
        self.end_call();
        env::leave(frame);
        r
    }

    /// Each parameter in order: its argument, or its default evaluated in `frame` (5.7 step 4).
    #[inline]
    fn fill_params(&mut self, decl: &FuncDecl, frame: &Env, mut values: impl Iterator<Item = Option<Value>>) -> Exec<()> {
        for (pname, default) in &decl.params {
            let v = match (values.next().flatten(), default) {
                (Some(v), _) => v,
                (None, Some(d)) => self.eval(d, frame)?,
                (None, None) => unreachable!("checked by the caller"),
            };
            declare_at(frame, pname.slot, v, false);
        }
        Ok(())
    }

    /// The innermost call's record gone, its name dropped where it lies: a record moved out to be
    /// dropped is read back wider than it was written, a stall at the end of every short call.
    #[inline(always)]
    #[allow(unsafe_code)] // Dropped where it lies.
    pub(crate) fn end_call(&mut self) {
        let Some(last) = self.calls.len().checked_sub(1) else { return };
        // SAFETY: the record at `last` is initialized; the length drops first, then its one field
        // that needs a drop does (a `Span` needs none).
        unsafe {
            self.calls.set_len(last);
            std::ptr::drop_in_place(std::ptr::addr_of_mut!((*self.calls.as_mut_ptr().add(last)).name));
        }
    }

    /// One more active call, or `RecursionError` (5.9).
    #[inline]
    #[allow(unsafe_code)] // Written in place.
    fn enter(&mut self, name: &Rc<str>, call_site: Span) -> Exec<()> {
        if self.active_calls() >= self.max_calls {
            return self.too_deep(call_site);
        }
        self.guard(call_site)?;
        // Written in place, as `enter_compiled` writes it.
        self.calls.reserve(1);
        let len = self.calls.len();
        // SAFETY: room is reserved, and both fields are written before the length covers them.
        unsafe {
            let p = self.calls.as_mut_ptr().add(len);
            std::ptr::addr_of_mut!((*p).name).write(Some(name.clone()));
            std::ptr::addr_of_mut!((*p).call_site).write(call_site);
            self.calls.set_len(len + 1);
        }
        Ok(())
    }

    /// `f(...x)` for an `x` that isn't a list; JavaScript's `f(...opts)` is for named arguments.
    #[cold]
    fn spread_error(&self, x: &Value, at: Span) -> Flow {
        let hint = matches!(x, Value::Dict(_)).then_some(crate::syntax::lexer::KWARGS_HINT);
        self.raise(flow("TypeError", format!("spread argument must be a list, got {}", x.type_name())).hint(hint), at)
    }

    /// Arguments left to right; `...xs` must be a list and expands in place (5.7).
    fn args(&mut self, args: &[Arg], env: &Env) -> Exec<(Vec<Value>, Named)> {
        let mut pos = Vec::with_capacity(args.len());
        let mut named = Vec::new();
        for a in args {
            match a {
                Arg::Pos(x) => pos.push(self.eval(x, env)?),
                Arg::Named(n, x) => named.push((n.text.clone(), self.eval(x, env)?)),
                Arg::Spread(x) => match self.eval(x, env)? {
                    Value::List(l) => pos.extend(l.borrow().iter().cloned()),
                    other => return Err(self.spread_error(&other, x.span)),
                },
            }
        }
        Ok((pos, named))
    }

    fn fstring(&mut self, parts: &[FPart], env: &Env) -> Exec<String> {
        let mut s = String::new();
        for p in parts {
            match p {
                FPart::Lit(text) => s.push_str(text),
                FPart::Expr { expr, fixed } => {
                    let v = self.eval(expr, env)?;
                    self.fstring_part(&mut s, v, *fixed, expr.span)?;
                }
            }
        }
        Ok(s)
    }

    /// An f-string part's value into its text (3.7); the value goes before this returns, as the
    /// walker's loop let go of it. Compiled code calls it too (5.12).
    pub(super) fn fstring_part(&mut self, s: &mut String, v: Value, fixed: Option<u8>, span: Span) -> Exec<()> {
        match fixed {
            None => {
                let text = self.str_of(&v, span);
                s.push_str(&self.at(text, span)?);
            }
            Some(n) => {
                let n = n as usize;
                // An int is exact: its digits, then the zeros (not through a float, 3.7).
                if let Value::Int(i) = v {
                    s.push_str(&if n == 0 { i.to_string() } else { format!("{i}.{}", "0".repeat(n)) });
                    return Ok(());
                }
                let x = match v {
                    Value::Float(x) => x,
                    Value::Handle(h) => {
                        let msg = format!("the :.{n}f format needs a number, got handle");
                        return super::builtins::number_error(&msg, &h, false).map_err(|f| self.raise(f, span));
                    }
                    other => {
                        let msg = format!("the :.{n}f format needs a number, got {}", other.type_name());
                        return self.fail_at("TypeError", msg, span);
                    }
                };
                if x.is_finite() {
                    s.push_str(&format!("{x:.n$}"));
                } else {
                    s.push_str(&float_str(x));
                }
            }
        }
        Ok(())
    }

    // -- calls ------------------------------------------------------------------------------------

    /// `call_value(f, [x])`: a callback's call (`map`, `filter`, a `sort` key). A compiled closure
    /// of one parameter runs in its window with no argument list made, as `call_value` runs it.
    pub fn call_one(&mut self, f: &Value, x: Value, at: Span) -> Exec<Value> {
        if let Some((code, env, name)) = one_param(f) {
            return self.call_compiled_values(code, env, name, std::iter::once(x), at);
        }
        self.call_value(f, vec![x], Vec::new(), at)
    }

    /// `f` called with each argument `next` gives, in order, and `take` given what came with it and the
    /// result (`map`, `filter`, a sort's keys): `call_one` each time, but a compiled closure's call is
    /// made ready once for all of them (`run_each`).
    pub fn call_each<K>(&mut self, f: &Value, mut next: impl FnMut() -> Option<(Value, K)>, at: Span, mut take: impl FnMut(K, Value)) -> Exec<()> {
        if let Some((code, env, name)) = one_param(f) {
            self.run_each(code, env, name, &mut next, at, &mut take)?;
        }
        while let Some((x, k)) = next() {
            let v = self.call_one(f, x, at)?;
            take(k, v);
        }
        Ok(())
    }

    /// Call any value with already evaluated arguments; errors without a location get
    /// `call_site` (5.7).
    pub fn call_value(&mut self, f: &Value, pos: Vec<Value>, named: Vec<(Rc<str>, Value)>, call_site: Span) -> Exec<Value> {
        if let Value::Handle(h) = f {
            return self.handle_call(h, None, pos, named, call_site);
        }
        let Value::Func(c) = f else {
            return self.fail_at("TypeError", format!("'{}' is not callable", f.type_name()), call_site);
        };
        match &**c {
            Callable::Builtin(def) => {
                if !named.is_empty() && POSITIONAL_ONLY.contains(&def.name) {
                    return self.fail_at("ArityError", format!("{}() takes positional arguments only", def.name), call_site);
                }
                let guess = named.first().map(|(n, _)| n.clone());
                let args = self.at(bind_spec(def.name, def.params, pos, named), call_site).inspect_err(|f| {
                    // `exec(argv, env: …)`, `exec(argv, cwd: …)`: what to do instead.
                    if let (Flow::Error(e), Some(hint)) = (f, guess.and_then(|g| crate::runtime::builtins::named_hint(def.name, &g))) {
                        if &*e.kind == "ArityError" {
                            let _ = e.hint.set(hint.into());
                        }
                    }
                })?;
                let r = (def.f)(self, args, call_site);
                self.at(r, call_site)
            }
            Callable::Proxy { session, unit, name } => {
                let target = serde_json::json!({"unit": &**unit, "name": &**name});
                self.foreign_call(*session, target, pos, named, &format!("a call to '{name}'"), call_site)
            }
            Callable::Route { route, .. } => self.call_route(*route, pos, named, call_site),
            Callable::Native(f) => self.call_native(f, &pos, !named.is_empty(), call_site),
            Callable::Carried(f) => crate::build::carried::call(self, f, pos, named, call_site),
            Callable::Waiting { .. } => {
                let target = self.settle(c, call_site)?;
                self.call_value(&target, pos, named, call_site)
            }
            Callable::Closure { decl, env, name } => {
                if named.is_empty() && decl.rest.is_some() && pos.len() >= decl.params.len() {
                    if let Some(code) = vm::compiled(decl) {
                        let mut pos = pos;
                        let rest = pos.split_off(decl.params.len());
                        pos.push(Value::list(rest));
                        return self.call_compiled_values(code, env, name, pos, call_site);
                    }
                }
                // Positional arguments that fit, the parameters left with defaults: the binder has
                // nothing to check, so they go straight in (a callback of map, filter or sort).
                if named.is_empty() && decl.rest.is_none() && pos.len() <= decl.params.len() && decl.params[pos.len()..].iter().all(|(_, d)| d.is_some()) {
                    if pos.len() == decl.params.len() {
                        if let Some(code) = vm::compiled(decl) {
                            return self.call_compiled_values(code, env, name, pos, call_site);
                        }
                    }
                    self.enter(name, call_site)?;
                    let frame = new_frame(&decl.layout, Some(env));
                    let r = self.fill_params(decl, &frame, pos.into_iter().map(Some)).and_then(|()| self.run_body(decl, &frame));
                    env::leave(frame);
                    self.end_call();
                    return r;
                }
                let params: Vec<Param> = decl
                    .params
                    .iter()
                    .map(|(n, d)| Param { name: &n.text, has_default: d.is_some(), rest: false })
                    .chain(decl.rest.iter().map(|r| Param { name: &r.text, has_default: false, rest: true }))
                    .collect();
                let bound = self.at(bind(name, &params, pos, named), call_site)?;
                self.enter(name, call_site)?;
                let r = self.run_closure(decl, env, bound);
                self.end_call();
                r
            }
        }
    }

    /// 5.7 step 4-5: the call frame, parameters (defaults evaluated in it), then the body.
    fn run_closure(&mut self, decl: &FuncDecl, env: &Env, bound: Vec<Option<Value>>) -> Exec<Value> {
        let frame = new_frame(&decl.layout, Some(env));
        let r = self.run_closure_in(decl, &frame, bound);
        env::leave(frame);
        r
    }

    fn run_closure_in(&mut self, decl: &FuncDecl, frame: &Env, mut bound: Vec<Option<Value>>) -> Exec<Value> {
        self.fill_params(decl, frame, bound.iter_mut().map(Option::take))?;
        if let Some(r) = &decl.rest {
            let v = bound.last_mut().and_then(Option::take).unwrap_or_else(|| Value::list(Vec::new()));
            declare_at(frame, r.slot, v, false);
        }
        self.run_body(decl, frame)
    }

    /// A function's body in its frame. One that ends in `return e`, as most do, gives `e`'s value
    /// at the end without going through `Flow::Return`.
    fn run_body(&mut self, decl: &FuncDecl, frame: &Env) -> Exec<Value> {
        // A compiled body that loops runs its code, the frame's values in registers meanwhile
        // (5.12); a short one costs less walked than moved. Framed code moves nothing, so it
        // always runs, its `func` statements hoisted first, as here.
        if let Some(code) = vm::code(decl).filter(|c| c.loops || c.framed) {
            if !code.framed {
                return self.run_in_frame(code, frame);
            }
            return self.run_framed_body(decl, code, frame);
        }
        let b = match &decl.body {
            FuncBody::Expr(e) => return self.eval(e, frame),
            FuncBody::Block(b) => b,
        };
        if !b.funcs.is_empty() {
            self.hoist(b.funcs.iter().map(|&i| &b.stmts[i]), frame);
        }
        let (tail, init) = match b.stmts.split_last() {
            Some((Stmt { kind: StmtKind::Return(Some(e)), .. }, init)) => (Some(e), init),
            _ => (None, &b.stmts[..]),
        };
        for s in init {
            // A guard clause, `if cond { return e }`, the base case of most recursions: the
            // condition, then `e`'s value, without the body's statement or `Flow::Return`.
            if let StmtKind::If { arms, else_: None } = &s.kind {
                if let [(cond, Body { stmts, layout: None, .. })] = &arms[..] {
                    if let [Stmt { kind: StmtKind::Return(Some(e)), .. }] = &stmts[..] {
                        if self.condition(cond, frame)? {
                            return self.leaf(e, frame);
                        }
                        continue;
                    }
                }
            }
            match self.exec(s, frame) {
                Ok(()) => {}
                Err(Flow::Return(v)) => return Ok(v),
                Err(other) => return Err(other),
            }
        }
        match tail {
            Some(e) => self.leaf(e, frame),
            None => Ok(Value::Null),
        }
    }

    /// Framed code run in its call frame, its `func` statements hoisted first (5.12).
    #[inline(never)]
    fn run_framed_body(&mut self, decl: &FuncDecl, code: &vm::Code, frame: &Env) -> Exec<Value> {
        if let FuncBody::Block(b) = &decl.body {
            if !b.funcs.is_empty() {
                self.hoist(b.funcs.iter().map(|&i| &b.stmts[i]), frame);
            }
        }
        self.run_framed(code, frame)
    }

    /// Whether `o.name(…)` finds a method: else the TypeError a call of it raises (a built
    /// program's compiled code asks, 23.6).
    pub(crate) fn check_method(&self, o: &Value, name: &Name) -> Exec<()> {
        self.method_target(o, name).map(|_| ())
    }

    /// `r.name(args)` (5.5): a dict key holding a function, or a handle (a foreign callable got as
    /// a value), wins over the dict methods. The callee is resolved before the arguments run (5.7).
    fn method_target(&self, o: &Value, name: &Name) -> Exec<MethodTarget> {
        if let Value::Handle(h) = o {
            return Ok(MethodTarget::Handle(h.clone()));
        }
        if let Value::Dict(d) = o {
            let f = d.borrow().get(&name.text).cloned();
            // A function, or a foreign one got as a value (DOCS 3.6); other handles are data.
            match f {
                Some(f @ Value::Func(_)) => return Ok(MethodTarget::Func(f)),
                Some(Value::Handle(h)) if h.callable => return Ok(MethodTarget::Func(Value::Handle(h))),
                _ => {}
            }
        }
        let Some(table) = methods::table(o) else {
            let msg = match o {
                Value::Null => format!("cannot read '{}' of null (use ?.)", name.text),
                other => no_member(other, "method", &name.text),
            };
            return self.fail_at("TypeError", msg, name.span);
        };
        // The table's place in `method_tables`, and the method's in it, from this name's last call.
        let kind = methods::table_kind(o);
        let cached = name.method.get();
        if cached >> 16 == kind {
            if let Some(def) = table.get((cached & 0xFFFF) as usize) {
                return Ok(MethodTarget::Method(def));
            }
        }
        let found = table.iter().position(|m| *m.name == *name.text);
        if let Some(i) = found {
            name.method.set(kind << 16 | i as u32);
        }
        let Some(def) = found.map(|i| &table[i]) else {
            let held = if let Value::Dict(d) = o { d.borrow().get(&name.text).map(Value::a_type_name) } else { None };
            let msg = match (held, habit(o, &name.text)) {
                (Some(kind), _) => format!("'{}' is {kind} here, not a function", name.text),
                (None, Some(h)) => format!("{} has no method '{}' — {h}", o.type_name(), name.text),
                // An imported .v2 file is a dict of its names: those are the likely ones.
                (None, None) => match o {
                    Value::Dict(d) => {
                        let keys: Vec<Rc<str>> = d.borrow().keys().cloned().collect();
                        let msg = format!("dict has no key or method '{}'", name.text);
                        with_suggestion(msg, &name.text, keys.iter().map(|k| &**k).chain(table.iter().map(|m| m.name)))
                    }
                    _ => with_suggestion(format!("{} has no method '{}'", o.type_name(), name.text), &name.text, table.iter().map(|m| m.name)),
                },
            };
            return self.fail_at("TypeError", msg, name.span);
        };
        Ok(MethodTarget::Method(def))
    }

    fn call_method(&mut self, o: &Value, name: &Name, target: MethodTarget, pos: Vec<Value>, named: Named) -> Exec<Value> {
        let def = match target {
            MethodTarget::Func(f) => return self.call_value(&f, pos, named, name.span),
            MethodTarget::Handle(h) => return self.handle_call(&h, Some(&name.text), pos, named, name.span),
            MethodTarget::Method(def) => def,
        };
        // `xs.push(a, b)`, the commonest call: the items appended as the binder's rest list would
        // append them, and counted as that list was (5.1), without making it.
        if let (Value::List(l), true) = (o, named.is_empty() && def.name == "push") {
            env::made(pos.len() + 1);
            l.borrow_mut().extend(pos);
            return Ok(Value::Null);
        }
        // The method's name (`str.split`) is for the binder's messages only: made when it checks.
        let mut args = match super::call::bind_plain(def.params, pos, named) {
            Ok(args) => args,
            Err((pos, named)) => {
                let fname = format!("{}.{}", o.type_name(), def.name);
                // `b.decode("latin-1")`: what to do instead; `b.decode("utf-8")`: no argument (5.4).
                let utf8 = def.params.is_empty() && methods::names_utf8(&pos, &named);
                self.at(bind_spec(&fname, def.params, pos, named), name.span).inspect_err(|f| methods::utf8_only(&fname, f, utf8))?
            }
        };
        let r = (def.f)(self, o, &mut args, name.span);
        self.at(r, name.span)
    }

    // -- members, indexing, slicing (5.4, 5.5) --------------------------------------------------

    fn member(&mut self, o: &Value, name: &Name) -> Exec<Value> {
        if let Some(target) = self.members_of(o, name.span)? {
            return self.member(&target, name);
        }
        let n = &name.text;
        match o {
            Value::Handle(h) => self.handle_getattr(h, n, name.span),
            Value::Dict(d) => {
                let found = {
                    let d = d.borrow();
                    d.find_near(n, &name.method).map(|i| d.at(i).clone())
                };
                match found {
                    Some(v) => Ok(v),
                    None => super::methods::member_key_error(n, d),
                }
            }
            Value::Error(e) => self.error_field(e, n),
            Value::Null => type_error(format!("cannot read '{n}' of null (use ?.)")),
            other => type_error(no_member(other, "field", n)),
        }
    }

    /// The fields of an error value (5.9).
    fn error_field(&self, e: &ErrorValue, n: &str) -> Exec<Value> {
        let span = e.span.get();
        Ok(match n {
            "type" => Value::Str(e.kind.clone().into()),
            "message" => Value::Str(e.message.clone()),
            "file" => span.map_or(Value::Null, |s| Value::Str(self.sm.file(s.file).display.clone().into())),
            "line" => span.map_or(Value::Null, |s| Value::Int(s.line as i64)),
            "col" => span.map_or(Value::Null, |s| Value::Int(s.col as i64)),
            "trace" => Value::list(e.trace.get().map_or_else(Vec::new, |t| t.iter().map(|f| Value::Str(f.clone().into())).collect())),
            "data" => e.data.clone(),
            "lang" => e.lang.clone().map_or(Value::Null, |s| Value::Str(s.into())),
            "foreign_type" => e.foreign_type.clone().map_or(Value::Null, |s| Value::Str(s.into())),
            "cause" => e.cause.clone(),
            // What an uncaught one prints after `hint:`, so a program that catches it can too.
            "hint" => e.hint.get().map_or(Value::Null, |h| Value::Str(h.clone().into())),
            _ => {
                const FIELDS: [&str; 11] = ["type", "message", "file", "line", "col", "trace", "data", "lang", "foreign_type", "cause", "hint"];
                return type_error(with_suggestion(format!("error has no field '{n}'"), n, FIELDS));
            }
        })
    }

    pub(crate) fn set_member(&mut self, o: &Value, name: &Name, v: Value) -> Exec<()> {
        if let Some(target) = self.members_of(o, name.span)? {
            return self.set_member(&target, name, v);
        }
        let n = &name.text;
        match o {
            Value::Handle(h) => self.handle_setattr(h, n, &v, name.span),
            Value::Dict(d) => {
                let mut d = d.borrow_mut();
                match d.find_near(n, &name.method) {
                    Some(i) => *d.at_mut(i) = v,
                    None => {
                        d.insert(n.clone(), v);
                        env::made(1);
                    }
                }
                Ok(())
            }
            Value::Str(_) | Value::Bytes(_) => type_error(format!("{} is immutable", o.type_name())),
            Value::Error(_) => type_error("error values are read-only"),
            Value::Null => type_error(format!("cannot set '{n}' of null")),
            other => type_error(format!("{} has no field '{n}'", other.type_name())),
        }
    }

    fn index_of(&self, k: &Value, what: &str) -> Exec<i64> {
        match k {
            Value::Int(i) => Ok(*i),
            other => Err(flow("TypeError", format!("{what} index must be an int, got {}", other.type_name())).hint(whole(other))),
        }
    }

    fn index(&mut self, o: &Value, k: &Value, at: Span) -> Exec<Value> {
        match o {
            Value::Handle(h) => self.handle_getitem(h, k, at),
            Value::List(l) => {
                let i = self.index_of(k, "list")?;
                let l = l.borrow();
                match normalize(i, l.len()) {
                    Some(n) => Ok(l[n].clone()),
                    None => index_error("list", i, l.len()),
                }
            }
            Value::Str(s) => {
                let i = self.index_of(k, "string")?;
                match self.chars.char_at(s, i) {
                    Some(c) => Ok(Value::Str(c)),
                    None => index_error("string", i, self.chars.len(s)),
                }
            }
            Value::Bytes(b) => {
                let i = self.index_of(k, "bytes")?;
                match normalize(i, b.len()) {
                    Some(n) => Ok(Value::Int(b[n] as i64)),
                    None => index_error("bytes", i, b.len()),
                }
            }
            Value::Dict(d) => match k {
                Value::Str(key) => {
                    let found = d.borrow().get(key).cloned();
                    match found {
                        Some(v) => Ok(v),
                        None => key_error(key, d).inspect_err(|f| {
                            // `counts[w] += 1` for a word not counted yet (5.5).
                            if let Flow::Error(e) = f {
                                if !e.message.contains("did you mean") {
                                    let _ = e.hint.set("when a key may be missing, read it with d.get(k, default), as in counts[w] = counts.get(w, 0) + 1, or test it first with k in d".into());
                                }
                            }
                        }),
                    }
                }
                other => type_error(format!("dict keys must be str, got {}", other.type_name())),
            },
            Value::Null => type_error("cannot index null"),
            other => type_error(format!("cannot index {}", other.type_name())),
        }
    }

    fn set_index(&mut self, o: &Value, k: &Value, v: Value, at: Span) -> Exec<()> {
        match o {
            Value::Handle(h) => self.handle_setitem(h, k, &v, at),
            Value::List(l) => {
                let i = self.index_of(k, "list")?;
                let mut l = l.borrow_mut();
                let len = l.len();
                match normalize(i, len) {
                    Some(n) => {
                        l[n] = v;
                        Ok(())
                    }
                    None => index_error("list", i, len),
                }
            }
            Value::Dict(d) => match k {
                Value::Str(key) => {
                    if d.borrow_mut().set(key, v).is_none() {
                        env::made(1);
                    }
                    Ok(())
                }
                other => type_error(format!("dict keys must be str, got {}", other.type_name())),
            },
            // `word[1] = "a"` in a hangman game.
            Value::Str(_) => Err(flow("TypeError", "str is immutable").hint(Some("build a new string instead, as in s = s[0:i] + \"a\" + s[i + 1:]"))),
            Value::Bytes(_) => type_error(format!("{} is immutable", o.type_name())),
            Value::Error(_) => type_error("error values are read-only"),
            Value::Null => type_error("cannot index null"),
            other => type_error(format!("cannot index {}", other.type_name())),
        }
    }

    /// `x[a:b]` like Python: missing bounds are 0 and the length, negative bounds add the
    /// length, both clamp (5.4).
    pub(crate) fn slice(&mut self, o: &Value, lo: Option<&Value>, hi: Option<&Value>, at: Span) -> Exec<Value> {
        let bound = |v: Option<&Value>| -> Exec<Option<i64>> {
            match v {
                None => Ok(None),
                Some(Value::Int(i)) => Ok(Some(*i)),
                Some(other) => Err(flow("TypeError", format!("slice bounds must be int, got {}", other.type_name())).hint(whole(other))),
            }
        };
        let (lo, hi) = (bound(lo)?, bound(hi)?);
        let range = |len: usize| -> (usize, usize) {
            let fix = |b: Option<i64>, default: usize| -> usize {
                match b {
                    None => default,
                    Some(i) if i < 0 => (i + len as i64).max(0) as usize,
                    Some(i) => (i as u64).min(len as u64) as usize,
                }
            };
            let (a, b) = (fix(lo, 0), fix(hi, len));
            (a, b.max(a))
        };
        match o {
            Value::List(l) => {
                let l = l.borrow();
                let (a, b) = range(l.len());
                Ok(Value::list(copied(&l[a..b])))
            }
            Value::Bytes(bytes) => {
                let (a, b) = range(bytes.len());
                Ok(Value::Bytes(bytes[a..b].into()))
            }
            Value::Str(s) => {
                let (a, b) = range(self.chars.len(s));
                let (x, y) = (self.chars.byte_of(s, a), self.chars.byte_of(s, b));
                Ok(Value::str(&s[x..y]))
            }
            Value::Handle(h) if h.is_native() => self.typed(at, || crate::ffi::mem::get_items(h, lo, hi)),
            h @ Value::Handle(_) => type_error(format!("cannot slice a handle{}", ops::handle_hint(h, "h[1:3]", "h.slice(1, 3)", "{table.unpack(h, 2, 3)}"))),
            other => type_error(format!("cannot slice {}", other.type_name())),
        }
    }

    // -- str() (5.10) -----------------------------------------------------------------------------

    /// `str(v)`: a str unchanged, anything else in its canonical form.
    pub fn str_of(&mut self, v: &Value, at: Span) -> Exec<String> {
        if let Value::Str(s) = v {
            return Ok(s.to_string());
        }
        let mut out = String::new();
        self.repr(v, &mut out, &mut Vec::new(), at)?;
        Ok(out)
    }

    /// The canonical text of `v` inside a container; `path` holds the containers being printed,
    /// so a cycle prints as `[...]`/`{...}` (5.2). A handle asks its worker (`op str`, 11.3).
    fn repr(&mut self, v: &Value, out: &mut String, path: &mut Vec<usize>, at: Span) -> Exec<()> {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Int(n) => super::value::push_int(out, *n),
        Value::Float(x) => out.push_str(&float_str(*x)),
        Value::Str(s) => quoted(s, out),
        Value::Bytes(b) => out.push_str(&bytes_repr(b)),
        Value::Handle(h) => out.push_str(&self.handle_str(h, at)?),
        Value::List(l) => {
            let id = l.addr();
            if path.contains(&id) {
                out.push_str("[...]");
                return Ok(());
            }
            if path.len() >= MAX_VALUE_DEPTH {
                return ops::too_deep();
            }
            // Clone the items out: no borrow is held while printing (5.11 borrow rule).
            let items = l.borrow().clone();
            path.push(id);
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                self.repr(x, out, path, at)?;
            }
            out.push(']');
            path.pop();
        }
        Value::Dict(d) => {
            let id = d.addr();
            if path.contains(&id) {
                out.push_str("{...}");
                return Ok(());
            }
            if path.len() >= MAX_VALUE_DEPTH {
                return ops::too_deep();
            }
            let entries: Vec<(Rc<str>, Value)> = d.borrow().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
            path.push(id);
            out.push('{');
            for (i, (k, x)) in entries.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                quoted(k, out);
                out.push_str(": ");
                self.repr(x, out, path, at)?;
            }
            out.push('}');
            path.pop();
        }
        Value::Func(c) => match &**c {
            Callable::Closure { name, .. } => out.push_str(&format!("<func {name}>")),
            Callable::Builtin(def) => out.push_str(&format!("<builtin {}>", def.name)),
            Callable::Carried(f) => out.push_str(&format!("<{} {}>", if f.builtin { "builtin" } else { "func" }, f.name)),
            Callable::Proxy { session, name, .. } => out.push_str(&format!("<func {name} ({})>", self.sessions[*session].key)),
            Callable::Route { name, .. } | Callable::Waiting { local: name, .. } => out.push_str(&format!("<func {name}>")),
            // 5.10: `(extern)`; compiled exports (2.3) will show their language, `(rust)`.
            Callable::Native(f) => out.push_str(&format!("<func {} ({})>", f.sig.name, f.label())),
        },
        Value::Error(e) => out.push_str(&format!("{}: {}", super::error::kind_text(e), e.message)),
    }
    Ok(())
    }
}

/// The usual ways to a null, where the code doesn't say which it was.
const NO_VALUE: &str = "a function without return gives null, and so does input() when the input has ended";

/// Where the null that `e` gave came from, as far as its code says (5.3): a call, input(), a list
/// method, a block, or what a variable was set from; `None` for anything else, such as an item or a member.
/// `v2 build` writes it into the program (23.2).
pub(crate) fn null_source(sm: &SourceMap, e: &Expr) -> Option<String> {
    if reads_input(e) {
        return Some("input() gives null when the input has ended: check it first, as in let line = input(); if line == null { break }".into());
    }
    Some(match &e.kind {
        ExprKind::Call { callee, args, .. } => match &callee.kind {
            ExprKind::Name(n, _) if &**n == "env" => {
                let var = match args.first() {
                    Some(Arg::Pos(Expr { kind: ExprKind::Str(s), .. })) => Some(&**s),
                    _ => None,
                };
                let call = var.map_or("env(…)".to_string(), |v| format!("env({})", quoted_text(v)));
                format!("{call} gave null: {}", getenv_advice(var))
            }
            ExprKind::Name(n, _) => match named_null_advice(n) {
                (true, what) => format!("{n}() gives null: {what}"),
                (false, what) => format!("{n}(…) gave null: {what}"),
            },
            ExprKind::Member { name, .. } if matches!(&*name.text, "sort" | "reverse" | "push" | "insert") => changes_the_list(&name.text),
            ExprKind::Member { name, .. } if &*name.text == "get" => GET_GAVE_NULL.into(),
            ExprKind::Member { name, .. } => format!("{}(…) gave null: {}", name.text, null_advice(&name.text)),
            _ => format!("the function called gave null: {}", null_advice("it")),
        },
        ExprKind::Block(_) => format!("the block gave null: a block's value is its last line, which {LAST_LINE}"),
        ExprKind::Name(n, _) => {
            // What each value that it can have says, where they say the same.
            let text = &sm.file(e.span.file).text;
            let say = |v: Span| {
                let mut lo = v.lo as usize;
                loop {
                    match null_from(n, &text[lo..v.hi as usize]) {
                        // `(a + b).sort()`: its span starts in the brackets.
                        None => lo = text[..lo].trim_end().strip_suffix('(')?.len(),
                        said => return said,
                    }
                }
            };
            let said = sm.setters(e.span.file).said(n, e.span.lo, say);
            said.map_or_else(|| format!("'{n}' is null here: {NO_VALUE}"), str::to_string)
        }
        _ => return None,
    })
}

/// Python's and JavaScript's names for what V2 spells differently, as a NameError says them (5.9).
pub(crate) fn name_habit(name: &str) -> Option<String> {
    match name {
        "True" | "False" => Some(format!("V2 writes {}", name.to_lowercase())),
        "None" | "undefined" | "nil" | "nul" | "NULL" => Some("V2 writes null".to_string()),
        "console" | "System" => Some("V2 prints with print(...)".to_string()),
        "require" => Some("V2 imports from a package with import NAME from js.package".to_string()),
        "open" | "readFile" | "readFileSync" => Some("V2 reads a file with read_file(path) and writes one with write_file(path, text)".to_string()),
        "sorted" => Some("V2 sorts a list with xs.sort()".to_string()),
        "process" => Some("V2 gets the script's arguments with args() and prints without a newline with print(x, end: \"\")".to_string()),
        "sys" => Some("V2 gets the script's arguments with args() and stops with exit(n); a Python module is imported with import py.sys as sys".to_string()),
        "Math" => Some("V2 has min, max, abs, round, sum and div(a, b) built in; JavaScript's Math works in a @js block".to_string()),
        "json" | "JSON" => Some("V2 reads JSON with from_json(text) and writes it with to_json(value)".to_string()),
        "os" => Some("V2 has env(name), list_dir(path), exists(path) and exec([...]) built in; a Python module is imported with import py.os as os".to_string()),
        "environ" | "ENV" => Some("V2 reads an environment variable with env(name)".to_string()),
        // The builtins' names before 11.4.
        "json_parse" => Some("V2 reads JSON with from_json(text) now".to_string()),
        "json_stringify" => Some("V2 writes JSON with to_json(value) now".to_string()),
        "to_v2" => Some("V2 makes plain data of a handle with to_data(h) now".to_string()),
        "getenv" => Some("V2 reads an environment variable with env(name) now".to_string()),
        // Before 11.6.
        "define_engine" => Some("V2 declares a language with a lang statement now: lang r { run: \"Rscript {file}\", ext: \"R\" }".to_string()),
        "engine_available" => Some("V2 checks for a language with has_lang(name) now".to_string()),
        // Python's and JavaScript's functions where V2 has a method or a literal.
        "map" => Some("V2 maps a list with xs.map(f)".to_string()),
        "filter" => Some("V2 filters a list with xs.filter(f)".to_string()),
        "enumerate" => Some("V2 loops with an index with for i, x in xs { ... }".to_string()),
        "zip" => Some("V2 has no zip: loop with for i in 0..len(xs) and read xs[i] and ys[i]".to_string()),
        "list" | "Array" => Some("V2 writes a list as [1, 2], and copies one with xs.copy()".to_string()),
        "dict" | "Object" => Some("V2 writes a dict as {a: 1}, and copies one with d.copy()".to_string()),
        "parseInt" | "parseFloat" | "Number" => Some("V2 converts with int(s) and float(s)".to_string()),
        "String" => Some("V2 converts with str(x)".to_string()),
        "floor" | "ceil" | "trunc" => Some("V2 has int(x) (toward zero), round(x) and div(a, b); Python's math and JavaScript's Math work in a block".to_string()),
        "isinstance" => Some("V2 checks a type with type(x) == \"int\", and an error's with e.type == \"ValueError\"".to_string()),
        // V2's error types (DOCS 3.9 and 10), which are classes in Python and JavaScript.
        "Error" | "TypeError" | "ValueError" | "KeyError" | "IndexError" | "NameError" | "ArityError" | "IOError" | "RecursionError" | "ImportError" | "AssertionError"
        | "UnknownLangError" | "LangNotFoundError" | "LangCrashError" | "TimeoutError" | "ExitError" | "ConvertError" | "BuildError" | "ForeignError" | "ProtocolError" | "LibraryError" => {
            Some(format!("V2 writes an error's type as text: e.type == \"{name}\", throw error(\"{name}\", \"text\")"))
        }
        // What a beginner's game or math exercise reaches for, from Python's library.
        "random" | "randint" | "randrange" | "choice" | "shuffle" | "uniform" => {
            Some("V2 gets random numbers from Python: import { randint, choice } from py.random".to_string())
        }
        "math" => Some("V2 has min, max, abs, round, sum and div(a, b) built in; for more, import py.math as math".to_string()),
        "sqrt" | "pi" | "pow" | "log" | "sin" | "cos" | "tan" | "exp" | "factorial" | "gcd" => {
            Some(format!("Python's math has it: import {name} from py.math"))
        }
        "datetime" | "date" | "Date" | "now" | "today" => {
            Some("V2's time() gives the seconds since 1970; dates come from Python: import py.datetime as dt, then dt.datetime.now()".to_string())
        }
        _ => None,
    }
}

/// The one of V2's words that `name` is with two neighbouring letters swapped: `true` for `ture`.
fn swapped_word(name: &str) -> Option<&'static str> {
    let word = super::error::reordered(name, ["true", "false", "null", "return"])?;
    let chars = |s: &str| s.chars().collect::<Vec<_>>();
    (super::error::osa(&chars(name), &chars(word), 1) == 1).then_some(word)
}

/// The message of the NameError for `name`, which no scope declares (5.9), after the cases that
/// know where it is declared: Python's and JavaScript's names, a block's export without its
/// `import`, then the did-you-mean. `own` are the names in scope, innermost first, `later` the
/// file's top-level names declared further on (with line and how), `builtins` the builtins (none
/// for an assignment). Shared by a run and `v2 check` (19.3).
pub(crate) fn undeclared_text(
    name: &str,
    assigning: bool,
    own: &[Rc<str>],
    later: &[(Rc<str>, u32, &'static str)],
    builtins: &[Rc<str>],
    import_hint: &dyn Fn() -> Option<String>,
) -> String {
    let base = format!("'{name}' is not declared");
    let habit = name_habit(name);
    if let Some(h) = habit {
        return format!("{base} — {h}");
    }
    // A block's export used without its import, or a block's label used as a name.
    if let Some(h) = (!assigning).then(import_hint).flatten() {
        return format!("{base} — {h}");
    }
    // The file's own names declared further on come before the builtins: `totl` is the
    // `total` of line 9, not `bool`.
    let names = own.iter().map(|n| &**n).chain(later.iter().map(|(n, ..)| &**n)).chain(builtins.iter().map(|n| &**n));
    // V2's own words come last: `retrun` is `return`, unless a name is as near (`treu`, with a `treue`).
    let near = super::error::did_you_mean(name, names.chain(swapped_word(name).filter(|_| !assigning)));
    if let Some((n, line, how)) = near.and_then(|s| later.iter().find(|(n, ..)| &**n == s)) {
        return format!("{base} — did you mean '{n}'? (its {how} is on line {line}, further on)");
    }
    match (near, assigning) {
        (Some(s), false) => format!("{base} — did you mean '{s}'?"),
        (Some(s), true) => format!("{base} — did you mean '{s}'? (or declare it with let)"),
        (None, false) => base,
        (None, true) => format!("{base} — declare it with let"),
    }
}
