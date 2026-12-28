//! Reaching blocks: definition and action units, their sessions and `load` frames (INTERNALS
//! 6.2, 6.3, ch. 12).

use std::collections::VecDeque;
use std::rc::Rc;
use std::time::Duration;

use serde_json::Value as Json;

use super::resolve::ResolvedEngine;
use super::session::{worker_command, SessionId, Timeouts};
use super::vep;
use crate::runtime::env::Env;
use crate::runtime::error::{flow, ErrorValue, Exec, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::value::Value;
use crate::syntax::ast::{EngineBlock, EngineImport, UnitId};
use crate::syntax::scan::canonical_tag;
use crate::syntax::span::{FileId, SourceMap, Span};

/// An export of a loaded unit (12.2, 13.2): a Proxy for a function, else the constant copied at
/// load.
#[derive(Clone)]
pub struct Export {
    pub name: Rc<str>,
    pub value: Value,
    pub func: bool,
}

/// A definition unit's state for the run (12.1); an action run leaves nothing behind but its
/// routes (13.6).
pub enum UnitState {
    /// In its language's line: reached, not run yet (12.7).
    Waiting,
    Loading,
    /// Its exports, which import resolution reads (13.3).
    Loaded(Rc<[Export]>),
    Failed(Rc<ErrorValue>),
}

/// What waits for its language: a definition block, or an `import` with the blocks its statement
/// saw (12.7).
pub enum Waiting {
    Block(Rc<EngineBlock>),
    Import(Rc<EngineImport>, Rc<[UnitId]>),
}

/// One place in the line.
struct Place {
    seq: u64,
    key: Rc<str>,
    item: Waiting,
}

/// What waits, in program order, across languages (12.7). `running`: the place being run now.
#[derive(Default)]
pub struct Line {
    places: VecDeque<Place>,
    next: u64,
    running: Option<u64>,
    /// What needed the language, while a waiting block of the line loads: the V2 frames below
    /// its foreign ones are the need's (2.5, 12.7).
    need: Option<Span>,
    /// A waiting compiled block being loaded by its first call: it doesn't wait again (12.7).
    loading: Option<UnitId>,
}

/// `startup_timeout` when the config gives none, in seconds (DOCS 14).
pub const STARTUP_DEFAULT: f64 = 30.0;

impl Line {
    pub fn push(&mut self, key: Rc<str>, item: Waiting) {
        self.places.push_back(Place { seq: self.next, key, item });
        self.next += 1;
    }

    fn holds(&self, key: &str) -> bool {
        self.places.iter().any(|p| &*p.key == key)
    }
}

/// A block's wire unit id: `"<FileId>:<byte offset of @>"` (9.4).
pub fn wire_unit(id: UnitId) -> String {
    format!("{}:{}", id.file.0, id.offset)
}

/// What a name a block's code used is in the block's V2 scope (DOCS 4.4).
#[derive(Clone, Copy, PartialEq)]
pub enum Held {
    /// V2's builtin of that name.
    Builtin,
    /// A `func` of the script.
    Func,
    /// A native pointer (16.6).
    Native,
    /// A function or an object of a language.
    Imported,
    Variable,
    /// Not V2's: a constant that another block exports.
    Constant,
}

impl Held {
    fn of(found: &Value, name: &str) -> Held {
        use crate::runtime::value::Callable;
        match found {
            // A name the script declared over a builtin (`let env = …`) is the script's variable.
            Value::Func(f) if matches!(&**f, Callable::Builtin(d) if d.name == name) => Held::Builtin,
            Value::Func(f) if matches!(&**f, Callable::Closure { .. }) => Held::Func,
            // A built program's (23.6).
            Value::Func(f) if matches!(&**f, Callable::Carried(c) if !c.builtin) => Held::Func,
            Value::Handle(h) if h.is_native() => Held::Native,
            Value::Func(_) | Value::Handle(_) => Held::Imported,
            _ => Held::Variable,
        }
    }
}

/// The name that `b`'s code doesn't have, by Python's NameError, JavaScript's ReferenceError or
/// Lua's call of a nil; none for one of the block's args.
fn missing_name<'e>(b: &EngineBlock, e: &'e ErrorValue) -> Option<&'e str> {
    if &*e.kind != "ForeignError" {
        return None;
    }
    let first = e.message.lines().next().unwrap_or_default();
    let name = match e.foreign_type.as_deref() {
        Some("NameError") => first.strip_prefix("name '").and_then(|rest| rest.split('\'').next()),
        Some("ReferenceError") => first.strip_suffix(" is not defined"),
        // Lua reads a missing name as nil: `attempt to call a nil value (global 'len')`.
        Some("error") if canonical_tag(&b.tag.text) == "lua" => first.rsplit_once("(global '").and_then(|(_, rest)| rest.strip_suffix("')")),
        _ => None,
    };
    name.filter(|n| crate::syntax::lexer::is_plain_name(n) && !b.args.iter().any(|(arg, _)| &*arg.text == *n))
}

/// A block's tag with its label: `py shop`.
pub(super) fn tag_shown(b: &EngineBlock) -> String {
    match &b.label {
        Some(l) => format!("{} {}", b.tag.text, l.text),
        None => b.tag.text.to_string(),
    }
}

/// How V2's `name`, which is `found`, gets into block `b` (DOCS 4.4).
fn way_in(b: &EngineBlock, name: &str, found: Held) -> String {
    let tag = tag_shown(b);
    match found {
        // V2's own functions (`print` in a @js block): the block's language has its own way.
        Held::Builtin => {
            let (own, lang) = match canonical_tag(&b.tag.text) {
                "py" => (python_way(name), "Python"),
                "lua" => (lua_way(name), "Lua"),
                _ => (javascript_way(name), "JavaScript"),
            };
            match own {
                Some(way) => format!("{name} is V2's function, which blocks don't see: in {lang}, write {way}"),
                None => format!("{name} is V2's function, which blocks don't see: use {lang}'s own, or pass it in, @{tag}({name}) {{ ... }}"),
            }
        }
        // A func of the file: what DOCS 6.2 shows for functions (round 16).
        Held::Func => {
            format!("'{name}' is a V2 function, and blocks don't see V2's names: import it in the block, @import {name} from v2, or pass it in, @{tag}({name}) {{ ... }}")
        }
        // A native pointer goes only to extern functions (16.6): a block can't have it.
        Held::Native => {
            format!("'{name}' is a native pointer, and native pointers go only to extern functions, not to blocks")
        }
        // What the file imported from a language: the block imports it its own way.
        Held::Imported => {
            format!("'{name}' is a name V2 imported, and blocks don't see V2's names: import it in the block, as its language does, or pass it in, @{tag}({name}) {{ ... }}")
        }
        Held::Variable => format!("'{name}' is a V2 variable, and blocks don't see V2 variables: pass it in, @{tag}({name}) {{ ... }}"),
        // `@import` brings in functions only (DOCS 6.2).
        Held::Constant => format!("'{name}' is a constant of another block: import it in V2 and pass it in, @{tag}({name}) {{ ... }}"),
    }
}

/// What Python writes for V2's builtin `name`, for the ones Python lacks.
fn python_way(name: &str) -> Option<&'static str> {
    Some(match name {
        "read_file" => "open(path).read()",
        "write_file" => "open(path, \"w\").write(text)",
        "exists" => "os.path.exists(path)",
        "list_dir" => "os.listdir(path)",
        "make_dir" => "os.makedirs(path, exist_ok=True)",
        "remove_file" => "os.remove(path)",
        "env" => "os.environ.get(name)",
        "args" => "sys.argv[1:]",
        "sleep" => "time.sleep(seconds)",
        "from_json" => "json.loads(text)",
        "to_json" => "json.dumps(value)",
        "div" => "a // b",
        _ => return None,
    })
}

/// What JavaScript writes for V2's builtin `name`.
fn javascript_way(name: &str) -> Option<&'static str> {
    Some(match name {
        "print" => "console.log(x)",
        "len" => "x.length",
        "str" => "String(x)",
        "int" => "Math.trunc(Number(x))",
        "float" => "Number(x)",
        "abs" | "min" | "max" | "round" => "Math.abs, Math.min, Math.max or Math.round",
        "read_file" => "require(\"fs\").readFileSync(path, \"utf8\")",
        "write_file" => "require(\"fs\").writeFileSync(path, text)",
        "exists" => "require(\"fs\").existsSync(path)",
        "env" => "process.env[name]",
        "args" => "process.argv.slice(2)",
        "from_json" => "JSON.parse(text)",
        "to_json" => "JSON.stringify(value)",
        "type" => "typeof x",
        _ => return None,
    })
}

/// Whether Lua code declares `name` local on a line of its own: `local function name`, or
/// `local a, name <const> = …` (14.6). A look at the text, for a message only.
fn lua_local(body: &str, name: &str) -> bool {
    body.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix("local").filter(|r| r.starts_with([' ', '\t'])) else { return false };
        let rest = rest.trim_start();
        let rest = rest.strip_prefix("function").filter(|r| r.starts_with([' ', '\t'])).map_or(rest, str::trim_start);
        let names = rest.split('=').next().unwrap_or_default();
        names.split(',').any(|n| n.trim_start().split(['<', '(', ' ', '\t']).next() == Some(name))
    })
}

/// What Lua writes for V2's builtin `name`, for the ones Lua lacks.
fn lua_way(name: &str) -> Option<&'static str> {
    Some(match name {
        "len" => "#x",
        "str" => "tostring(x)",
        "int" => "math.tointeger(x)",
        "float" => "tonumber(x)",
        "abs" | "min" | "max" => "math.abs, math.min or math.max",
        "read_file" => "io.open(path):read(\"a\")",
        "write_file" => "io.open(path, \"w\"):write(text)",
        "env" => "os.getenv(name)",
        "args" => "arg",
        "div" => "a // b",
        _ => return None,
    })
}

/// Whether a py block's text (its directive lines blank), read as Python reads names (NFKC),
/// holds `name` as a whole identifier (12.2). Any mention counts, so each way Python defines a
/// name does (`ﬁle, n = …`, `import os as ﬁle`, `for ﬁle in …`, under an `if`); a block that only
/// uses it gets the NFKC wording too, which beats a false "does not define it".
fn mentions_read(body: &str, name: &str) -> bool {
    use unicode_normalization::UnicodeNormalization;
    let text: String = body.nfkc().collect();
    let part = |c: char| c.is_alphanumeric() || c == '_';
    text.match_indices(name).any(|(i, _)| !text[..i].chars().next_back().is_some_and(part) && !text[i + name.len()..].chars().next().is_some_and(part))
}

/// `block 'stats'`, or `@py block at main.v2:12` without a label; tags print canonical (12.1).
pub(super) fn block_name(sm: &SourceMap, b: &EngineBlock) -> String {
    match &b.label {
        Some(label) => format!("block '{}'", label.text),
        None => format!("@{} block at {}:{}", canonical_tag(&b.tag.text), sm.file(b.span.file).display, b.span.line),
    }
}

impl Interp {
    /// `block_name`, for a block of this run.
    pub fn block_name(&self, b: &EngineBlock) -> String {
        block_name(&self.sm, b)
    }

    /// A block is reached (12.1): a definition block loads on its first reach, and later reaches
    /// do nothing or throw its stored load error; an action block runs on every reach.
    /// `want_value`: the block is in expression position (6.3).
    pub fn exec_block(&mut self, b: &Rc<EngineBlock>, env: &Env, want_value: bool) -> Exec<Value> {
        if let Some(v) = self.reach_block(b)? {
            return Ok(v);
        }
        self.run_block(b, env, want_value)
    }

    /// 12.1 up to the unit's start: a definition block reached before, or one that waits, is
    /// done here (its value). Else what waits for the language runs, and a definition block is
    /// `Loading` from here on.
    fn reach_block(&mut self, b: &Rc<EngineBlock>) -> Exec<Option<Value>> {
        let definition = b.directives.exports.is_some();
        // A copy `parallel` made runs no block; a definition block already reached does nothing
        // new, and a library (not Go's, whose threads aren't copied) loads there as anywhere (5.15).
        let library = || self.is_compiled(&b.tag.text) && canonical_tag(&b.tag.text) != "go";
        if crate::runtime::parallel::in_copy() && !(definition && (self.units.contains_key(&b.unit_id) || library())) {
            return Err(self.raise(crate::runtime::parallel::refused(&format!("run {}", self.block_name(b))), b.tag.span));
        }
        if definition {
            match self.units.get(&b.unit_id) {
                Some(UnitState::Loaded(_) | UnitState::Waiting) => return Ok(Some(Value::Null)),
                // Reached again: DOCS 4.3's ImportError, with the original error as its cause.
                Some(UnitState::Failed(e)) => {
                    let mut err = ErrorValue::new("ImportError", format!("{} failed to load: {}", self.block_name(b), e.message));
                    err.cause = Value::Error(e.clone());
                    return Err(self.raise(Flow::Error(Rc::new(err)), b.tag.span));
                }
                Some(UnitState::Loading) => {
                    let msg = format!("{} is still loading (reached again during its own load)", self.block_name(b));
                    return Err(self.raise(flow("ImportError", msg), b.tag.span));
                }
                None => {}
            }
            // A run engine has no session to wait for: its definition block fails here, on the
            // spec alone, with no probe, and stays failed (12.1 step 3, 12.7).
            if let Some(Err(Flow::Error(e))) = self.registry.canonical(&b.tag.text).map(|spec| self.run_directives(b, spec)) {
                self.units.insert(b.unit_id, UnitState::Failed(e.clone()));
                return Err(Flow::Error(e));
            }
            if let Some(key) = self.block_waits(b) {
                self.units.insert(b.unit_id, UnitState::Waiting);
                // A compiled block has no process and no line: it waits for the first call into
                // it (12.7).
                if !self.is_compiled(&b.tag.text) {
                    self.line.push(key, Waiting::Block(b.clone()));
                }
                return Ok(Some(Value::Null));
            }
        }
        // Before the unit counts as started, so an error from the line or the depth limit is not
        // stored as this block's (12.7).
        self.before_block(b)?;
        if definition {
            self.units.insert(b.unit_id, UnitState::Loading);
        }
        Ok(None)
    }

    /// 12.1 steps 2-8, the block reached: the unit runs, and a definition block is `Loaded` or
    /// `Failed` after it.
    pub(crate) fn run_block(&mut self, b: &Rc<EngineBlock>, env: &Env, want_value: bool) -> Exec<Value> {
        let definition = b.directives.exports.is_some();
        let ran = self.run_unit(b, env, want_value && !definition);
        self.unit_ran(b, env, ran)
    }

    /// What a unit's run leaves (12.1): a definition block's exports or its error, kept.
    pub(crate) fn unit_ran(&mut self, b: &EngineBlock, env: &Env, ran: Exec<(Value, Vec<Export>)>) -> Exec<Value> {
        let definition = b.directives.exports.is_some();
        match ran {
            Ok((value, exports)) => {
                if definition {
                    self.units.insert(b.unit_id, UnitState::Loaded(exports.into()));
                }
                Ok(value)
            }
            // Steps 2-7 fail the unit for good (12.1).
            Err(Flow::Error(e)) => {
                // A built program's scopes are its compiled code's (23.6).
                let carried = self.carried;
                self.hint_missing_name(b, &e, |name| if carried { crate::build::carried::held(name) } else { crate::runtime::env::lookup(env, name).map(|v| Held::of(&v, name)) });
                if definition {
                    self.units.insert(b.unit_id, UnitState::Failed(e.clone()));
                }
                Err(Flow::Error(e))
            }
            Err(other) => Err(other),
        }
    }

    /// Block `b`'s code used a name it doesn't have: the hint says how it gets there, from the V2
    /// scope of the code (`held` says what the name is in it) or from another block.
    pub(super) fn hint_missing_name(&self, b: &EngineBlock, e: &ErrorValue, held: impl FnOnce(&str) -> Option<Held>) {
        let Some(name) = missing_name(b, e).filter(|_| e.hint.get().is_none()) else { return };
        let constant = |u: &UnitState| matches!(u, UnitState::Loaded(all) if all.iter().any(|e| *e.name == *name && !e.func));
        let found = held(name).or_else(|| self.units.iter().any(|(id, u)| id.file == b.unit_id.file && constant(u)).then_some(Held::Constant));
        let block = self.files.get(&b.unit_id.file).filter(|_| matches!(found, None | Some(Held::Imported)));
        if let Some(hint) = block.and_then(|f| f.import_hint(name, &self.sm, Some(b))).or_else(|| Some(way_in(b, name, found?))) {
            let _ = e.hint.set(hint.into());
        }
    }

    /// What `name` is at the top level of `file` by now, else among V2's own functions.
    pub(super) fn held_at_top(&self, file: FileId, name: &str) -> Option<Held> {
        let own = self.top_value(file, name).map(|(v, _)| Held::of(&v, name));
        own.or_else(|| crate::runtime::builtins::BUILTINS.iter().any(|d| d.name == name).then_some(Held::Builtin))
    }

    /// What reaching `b` does before its args are evaluated (12.1), for the compiled code of a
    /// built program, which evaluates them itself and then calls `run_block` (23.6): `false`
    /// when the reach is over (a definition block reached before: its args aren't evaluated).
    /// Else what waits for the language runs, the language is resolved and a run language's
    /// block with directives fails, as `run_unit` does them before the args.
    pub(crate) fn block_begin(&mut self, b: &Rc<EngineBlock>) -> Exec<bool> {
        if self.reach_block(b)?.is_some() {
            return Ok(false);
        }
        if let Err(f) = self.block_engine(b).and_then(|engine| self.run_directives(b, &engine.spec)) {
            let frame = self.files[&b.unit_id.file].frame.clone();
            return self.unit_ran(b, &frame, Err(f)).map(|_| false);
        }
        Ok(true)
    }

    /// 12.1 step 3 for a run engine's block: `@export` or an inner `@import` is an ImportError, at
    /// the directive, as it has no namespace to export from or import into.
    fn run_directives(&self, b: &EngineBlock, spec: &crate::engines::spec::EngineSpec) -> Exec<()> {
        let d = &b.directives;
        if spec.kind != crate::engines::spec::EngineKind::Run || (d.exports.is_none() && d.imports.is_empty()) {
            return Ok(());
        }
        let span = d.exports.as_ref().and_then(|e| e.at).or_else(|| d.imports.first().map(|i| self.selector_span(&i.selector))).unwrap_or(b.tag.span);
        self.fail_at("ImportError", format!("@{0} blocks cannot @export or @import — '{0}' is a run language", spec.id), span)
    }

    /// A compiled engine's tag (ch. 15): its blocks have no session and no line.
    pub(crate) fn is_compiled(&self, tag: &str) -> bool {
        self.registry.canonical(tag).is_some_and(|s| s.kind == crate::engines::spec::EngineKind::Compiled)
    }

    /// The first call into a waiting compiled definition block (12.7): it loads now, with the
    /// build's errors stored as its own (12.1).
    pub(crate) fn load_waiting(&mut self, b: &Rc<EngineBlock>) -> Exec<()> {
        if !matches!(self.units.get(&b.unit_id), Some(UnitState::Waiting)) {
            return Ok(());
        }
        self.units.remove(&b.unit_id);
        let frame = self.files[&b.unit_id.file].frame.clone();
        let outer = self.line.loading.replace(b.unit_id);
        let r = self.exec_block(b, &frame, false).map(|_| ());
        self.line.loading = outer;
        r
    }

    /// Whether a session exists for `key`, a dead one included (12.7).
    pub(crate) fn running(&self, key: &str) -> bool {
        self.sessions.iter().any(|s| &*s.key == key)
    }

    /// The line `b` joins instead of running now (12.7).
    fn block_waits(&self, b: &EngineBlock) -> Option<Rc<str>> {
        if !self.files[&b.unit_id.file].waiting.contains(&b.unit_id) || self.line.loading == Some(b.unit_id) {
            return None;
        }
        self.engine_key(&b.tag.text).filter(|key| !self.running(key))
    }

    /// A reached block is about to need its language: nothing starts at the depth limit, and what
    /// waits for the language runs first (12.7).
    fn before_block(&mut self, b: &EngineBlock) -> Exec<()> {
        let Some(key) = self.engine_key(&b.tag.text) else { return Ok(()) };
        if !self.running(&key) {
            self.check_depth(b.tag.span)?;
        }
        if self.line.holds(&key) {
            self.start_engine(&b.tag.text, b.tag.span)?;
        }
        Ok(())
    }

    /// Run the line (12.7): the first place, in program order, whose language is running, again and
    /// again. While a place runs, only places before it may go, because what comes after it comes
    /// after it in the program too. A failed place doesn't stop the rest; the first error is
    /// returned at the end. The depth limit belongs to the caller's chain, so each place starts
    /// from zero.
    fn run_line(&mut self, need: Span) -> Exec<()> {
        let mut outcome = Ok(());
        loop {
            let limit = self.line.running;
            let next = self.line.places.iter().position(|p| limit.is_none_or(|l| p.seq < l) && self.running(&p.key));
            let Some(place) = next.and_then(|i| self.line.places.remove(i)) else { return outcome };
            let outer = self.line.running.replace(place.seq);
            let depth = std::mem::replace(&mut self.xdepth, 0);
            let done = match &place.item {
                Waiting::Block(b) => {
                    self.units.remove(&b.unit_id);
                    let frame = self.files[&b.unit_id.file].frame.clone();
                    self.line.need = Some(need);
                    let done = self.exec_block(b, &frame, false).map(|_| ());
                    self.line.need = None;
                    done
                }
                // At its own place, with what needed the language below it, as a block's (12.7).
                Waiting::Import(imp, seen) => self.run_for(need, |it| it.resolve_import(imp, Some(seen))).map(|_| ()),
            };
            self.line.running = outer;
            self.xdepth = depth;
            match done {
                Ok(()) => {}
                Err(Flow::Error(e)) => {
                    if outcome.is_ok() {
                        outcome = Err(Flow::Error(e));
                    }
                }
                Err(other) => return Err(other),
            }
        }
    }

    /// A block's language, resolved (12.1 step 2). A built program runs what `v2 build`
    /// compiled with a `build:` command, so that language's programs aren't looked for (23.6).
    fn block_engine(&self, b: &EngineBlock) -> Exec<Rc<crate::engines::resolve::ResolvedEngine>> {
        use crate::engines::spec::CustomKind;
        let built = self.carried.then(|| self.registry.canonical(&b.tag.text).filter(|s| s.custom.as_ref().is_some_and(|c| c.kind == CustomKind::Build || c.build.is_some())).cloned()).flatten();
        match built {
            Some(spec) => Ok(Rc::new(crate::engines::resolve::ResolvedEngine { spec, origin: crate::engines::resolve::Origin::Path, argv: Vec::new(), version: None, skipped: Vec::new() })),
            None => self.registry.resolve_tag(&b.tag.text).map_err(|f| self.raise(f, b.tag.span)),
        }
    }

    /// 12.1 steps 2-8 for one run of the unit.
    fn run_unit(&mut self, b: &Rc<EngineBlock>, env: &Env, want_value: bool) -> Exec<(Value, Vec<Export>)> {
        let at = b.tag.span;
        let need = self.line.need.take();
        // A built program's compiled code evaluated the args (23.6).
        let mut given = self.block_args.take();
        // Compiled: the cache comes before the toolchain, so a cached block needs no compiler
        // (15.1); compiled blocks take no args (4.4).
        if let Some(spec) = self.registry.canonical(&b.tag.text).filter(|s| s.kind == crate::engines::spec::EngineKind::Compiled) {
            let tag = crate::build::compiled_tag(&spec.id);
            return self.run_compiled(b, tag, want_value);
        }
        let engine = self.block_engine(b)?;
        // 12.1 step 3, after the tag is resolved and before the args.
        self.run_directives(b, &engine.spec)?;
        let mut args = Vec::with_capacity(b.args.len());
        for (i, (name, expr)) in b.args.iter().enumerate() {
            let value = match &mut given {
                Some(values) => std::mem::replace(&mut values[i], Value::Null),
                None => self.eval(expr, env)?,
            };
            args.push((name.text.clone(), value, expr.span));
        }
        if engine.spec.kind == crate::engines::spec::EngineKind::Run {
            let value = self.run_engine_block(&engine, b, &args, want_value, at)?;
            return Ok((value, Vec::new()));
        }
        let key = engine.spec.session_of.clone().unwrap_or_else(|| engine.spec.id.clone());
        let imports = self.inner_imports(b, &key)?;
        let s = self.session_for(&engine, at)?;
        self.check_alive(s, at)?;
        // A route-only entry (a V2 function, another language) can only be served by calling back
        // into the host, which needs `reverse` (17.5); before `load`. An entry with a `unit` is
        // this session's own, which the adapter looks up itself.
        if !self.sessions[s].caps.reverse && imports.iter().any(|e| e.get("route").is_some() && e.get("unit").is_none()) {
            let span = b.directives.imports.first().map_or(at, |imp| self.selector_span(&imp.selector));
            let msg = format!("@import inside @{key} blocks needs the 'reverse' capability");
            return Err(self.raise(flow("ImportError", msg), span));
        }
        let mut encoded = Vec::with_capacity(args.len());
        for (name, value, span) in args {
            match self.wire(s).encode(&value, &name) {
                Ok(j) => encoded.push((name.to_string().into(), j)),
                Err(flow) => {
                    // The frame is never sent: the args before this one give their counts back (10.1).
                    self.sessions[s].callables.release(&crate::codec::vep::fn_ids(&vep::Part::Map(encoded)));
                    return Err(self.raise(flow, span));
                }
            };
        }
        let unit = wire_unit(b.unit_id);
        let file = self.sm.file(b.unit_id.file).path.to_string_lossy().into_owned();
        let exports: Vec<Json> = match &b.directives.exports {
            Some(ex) => ex.items.iter().map(|i| Json::from(&*i.text)).chain(ex.star.map(|_| Json::from("*"))).collect(),
            None => Vec::new(),
        };
        let frame = vep::load(vep::Load {
            unit: &unit,
            definition: b.directives.exports.is_some(),
            lang: &engine.spec.id,
            file: &file,
            line: b.loc.body_first_line,
            source: &b.body,
            args: encoded,
            imports,
            exports,
            want_value,
        });
        // For crash and timeout messages, which add the place themselves (8.5, 8.6).
        let during = match &b.label {
            Some(label) => format!("block '{}'", label.text),
            None => format!("a @{} block", engine.spec.id),
        };
        let reply = self.request(s, frame, &during, need.unwrap_or(at))?;
        // Only a definition's reply lists missing names (12.2); an action's are ignored.
        if let (Some(missing), Some(ex)) = (reply.missing.first(), b.directives.exports.as_ref()) {
            let span = ex.items.iter().find(|i| i.text == *missing).map_or(ex.at.unwrap_or(at), |i| i.span);
            let msg = self.missing_export(b, missing, &engine.spec.id);
            return Err(self.raise(flow("ImportError", msg), span));
        }
        let unit: Rc<str> = unit.into();
        let exports = reply.exports.into_iter().map(|(name, v)| super::imports::export(s, &unit, name, v)).collect();
        Ok((if want_value { reply.value } else { Value::Null }, exports))
    }

    /// 12.2's message for an `@export` name block `b` (of engine `lang`) doesn't define. Python
    /// reads a name in its NFKC form, so a block that defines `ｈｅｌｌｏ` defines `hello`: when its
    /// text, read so, mentions that name (`mentions_read`), that name, with the code points of
    /// the first character that changes (`(U+FF48 …)`: more change).
    fn missing_export(&self, b: &EngineBlock, missing: &str, lang: &str) -> String {
        use unicode_normalization::UnicodeNormalization;
        // Lua's `local function helper`: gone when the chunk ends, so not the block's (14.6).
        if lang == "lua" && lua_local(&b.body, missing) {
            return format!("@export lists '{missing}', which {} declares local: @export takes the block's globals, so drop local before it", self.block_name(b));
        }
        let read: String = missing.nfkc().collect();
        let name = read.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_') && read.chars().all(|c| c.is_alphanumeric() || c == '_');
        if lang != "py" || read == missing || !name || !mentions_read(&b.body, &read) {
            return format!("@export lists '{missing}' but {} does not define it", self.block_name(b));
        }
        let changed: Vec<char> = missing.chars().filter(|&c| std::iter::once(c).nfkc().ne(std::iter::once(c))).collect();
        let points = match changed.as_slice() {
            [] => missing.chars().map(|c| format!("U+{:04X}", c as u32)).collect::<Vec<_>>().join(" "),
            [one] => format!("U+{:04X}", *one as u32),
            [first, ..] => format!("U+{:04X} …", *first as u32),
        };
        // A block without a label is reached as `from @py` (DOCS 6.2).
        let from = b.label.as_ref().map_or_else(|| format!("@{lang}"), |l| l.text.to_string());
        format!("@export lists '{missing}' ({points}), which Python reads as '{read}': export {read}, and import it with import {read} as {missing} from {from}")
    }

    /// The session of `e`'s engine, started at its first use (8.2, 8.3); a ts block starts the
    /// js engine's. A session that failed to start stays, so each later use raises its error
    /// again (8.2).
    pub(crate) fn session_for(&mut self, e: &Rc<ResolvedEngine>, at: Span) -> Exec<SessionId> {
        let key = e.spec.session_of.clone().unwrap_or_else(|| e.spec.id.clone());
        // A run engine has no session: a block of one runs a program (17.3), and nothing can be
        // imported from it.
        if e.spec.kind == crate::engines::spec::EngineKind::Run {
            return Err(self.raise(flow("ImportError", format!("@{key} blocks cannot @export or @import — '{key}' is a run language")), at));
        }
        let s = match self.sessions.iter().position(|s| s.key == key) {
            Some(s) => s,
            None => {
                // Before the adapter is written: a refused start must leave nothing behind.
                self.check_depth(at)?;
                let engine = match &e.spec.session_of {
                    Some(owner) => self.registry.resolve_tag(owner).map_err(|f| self.raise(f, at))?,
                    None => e.clone(),
                };
                // The same: a copy has the run's own run dir (5.15, 20.3).
                if crate::runtime::parallel::in_copy() {
                    let what = format!("start {}'s worker", engine.spec.id);
                    return Err(self.raise(crate::runtime::parallel::refused(&what), at));
                }
                // A custom bridged engine's command is its adapter (17.5): its argv as resolved,
                // nothing written to the run dir, no variables added.
                let (argv, env) = if engine.spec.is_bridged_custom() {
                    (self.registry.run_command(&engine), Vec::new())
                } else {
                    let (file, text) = crate::adapters::for_session(&key).expect("a built-in language with an adapter");
                    let mut adapter = crate::adapters::materialize(file, text);
                    // Python starts from boot.py, which runs py.py's code from the cache (14.1).
                    if &*key == "py" {
                        adapter = adapter.and_then(|_| crate::adapters::materialize("boot.py", &crate::adapters::py_boot()));
                    }
                    worker_command(&engine, &adapter.map_err(|msg| self.raise(flow("IOError", msg), at))?)
                };
                let timeouts = self.timeouts(&key);
                match self.start_session(engine, &argv, &env, timeouts, at) {
                    Ok(s) => s,
                    Err(flow) => {
                        // A dead engine counts as running: what waited for it fails at this need,
                        // not at another language's (12.7). The start's error is the one raised.
                        let _ = self.run_line(at);
                        return Err(flow);
                    }
                }
            }
        };
        self.run_line(at).map_err(|f| self.raise(f, at))?;
        Ok(s)
    }

    /// The session of the engine that `tag` runs on, started if needed: its first need (12.7).
    pub(crate) fn start_engine(&mut self, tag: &str, at: Span) -> Exec<SessionId> {
        if let Some(s) = self.engine_key(tag).and_then(|key| self.sessions.iter().position(|s| s.key == key)) {
            self.run_line(at).map_err(|f| self.raise(f, at))?;
            return Ok(s);
        }
        let engine = self.registry.resolve_tag(tag).map_err(|f| self.raise(f, at))?;
        self.session_for(&engine, at)
    }

    /// `[lang.<key>] startup_timeout` (default 30 s) and `call_timeout` (default none); 0 is
    /// none (18.2).
    pub(crate) fn timeouts(&self, key: &str) -> Timeouts {
        let limit = |secs: f64| Duration::try_from_secs_f64(secs).ok().filter(|d| !d.is_zero());
        // A custom engine's timeouts live in its spec (17.1): a `lang` statement's has no table.
        if let Some(c) = self.registry.canonical(key).and_then(|spec| spec.custom.clone()) {
            return Timeouts { startup: limit(c.startup_timeout.unwrap_or(STARTUP_DEFAULT)), call: c.call_timeout.and_then(limit) };
        }
        let cfg = self.registry.config().engines.get(key);
        Timeouts {
            startup: limit(cfg.and_then(|c| c.startup_timeout.as_ref()).map_or(STARTUP_DEFAULT, |t| t.value)),
            call: cfg.and_then(|c| c.call_timeout.as_ref()).and_then(|t| limit(t.value)),
        }
    }
}
