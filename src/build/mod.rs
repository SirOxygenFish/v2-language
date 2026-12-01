//! Compiled blocks: the build bridge (INTERNALS ch. 15).
//!
//! `@c` blocks (2.3; C++ and Rust come with 2.4 and 2.5): a definition block is built into a
//! native library, cached under `~/.v2/cache/build`, loaded and its exports called through
//! `ffi/call`; a block without `@export` is built into a program and run (15.5). The pipeline is
//! 15.1's: body, signatures (no toolchain), generation, the cache, and only on a miss the
//! toolchain and the build; then load and bind, or run.

pub mod c;
pub mod cache;
pub mod cpp;
pub mod rust;
pub mod shims;

use std::collections::HashMap;
use std::ffi::{c_char, c_void, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::engines::units::Export;
use crate::ffi::call::{Compiled, NativeFn};
use crate::ffi::types::Sig;
use crate::runtime::error::{ErrorValue, Exec, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::value::{Callable, DictMap, Value};
use crate::syntax::ast::{EngineBlock, UnitId};
use crate::syntax::span::Span;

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
    /// What `@export { * }` left out of each block, and why (15.2).
    pub skipped: HashMap<UnitId, Vec<(String, String)>>,
}

/// A built (or cached) library or program.
pub struct Artifact {
    path: PathBuf,
    entry: PathBuf,
    /// From `~/.v2/cache`, so a damaged one is evicted and rebuilt once (15.8).
    cached: bool,
    /// Built by this run.
    fresh: bool,
    library: bool,
    exports: Vec<(Rc<str>, Sig)>,
}

/// One mapped compiler diagnostic (15.7).
struct Diagnostic {
    span: Option<Span>,
    file: String,
    line: u32,
    col: u32,
    severity: String,
    message: String,
}

fn raise_new(kind: &str, message: impl Into<Rc<str>>) -> Flow {
    Flow::Error(Rc::new(ErrorValue::new(kind, message)))
}

/// 15.7's command line for gcc and clang on Linux, with `{src}` and `{out}` for the files, the
/// user's flags after the source (so they win, and `-lfoo` links).
fn compile_args(library: bool, dir: &Path, flags: &[String]) -> Vec<String> {
    let dir = dir.display().to_string();
    let mut args: Vec<String> = vec!["-std=gnu11".into(), "-O2".into()];
    if library {
        args.extend(["-shared".into(), "-fPIC".into(), "-fvisibility=hidden".into(), "-Wl,--no-undefined".into()]);
        args.push(format!("-I{dir}"));
        args.push(format!("-Wl,-rpath,{dir}"));
    } else {
        args.push(format!("-I{dir}"));
    }
    args.push("{src}".into());
    args.extend(flags.iter().cloned());
    args.extend(["-o".into(), "{out}".into(), "-lm".into()]);
    args
}

/// 15.7: `__v2_body:12:5: error: …` and `__v2_gen:3: warning: …`, as (generated part, line,
/// column, severity, message).
fn parse_gcc_line(line: &str) -> Option<(bool, u32, Option<u32>, &str, &str)> {
    let (gen, rest) = if let Some(r) = line.strip_prefix("__v2_body:") {
        (false, r)
    } else {
        (true, line.strip_prefix("__v2_gen:")?)
    };
    let (num, rest) = rest.split_once(':')?;
    let line_no: u32 = num.parse().ok()?;
    let (col, rest) = match rest.split_once(':') {
        Some((c, r)) if !c.is_empty() && c.bytes().all(|b| b.is_ascii_digit()) => (c.parse().ok(), r),
        _ => (None, rest),
    };
    let rest = rest.strip_prefix(' ')?;
    for severity in ["fatal error", "error", "warning", "note"] {
        if let Some(message) = rest.strip_prefix(severity).and_then(|r| r.strip_prefix(": ")) {
            return Some((gen, line_no, col, severity, message));
        }
    }
    None
}

impl Interp {
    /// A `@c` block reached (12.1 step 6, ch. 15): a definition block's exports, or a program's
    /// value.
    pub(crate) fn run_compiled(&mut self, b: &Rc<EngineBlock>, tag: &'static str, want_value: bool) -> Exec<(Value, Vec<Export>)> {
        let at = b.tag.span;
        // Calls into V2 from compiled code come with 2.6.
        if let Some(imp) = b.directives.imports.first() {
            let msg = "@import inside compiled blocks isn't in this version of V2 yet";
            return Err(self.raise(raise_new("Error", msg), self.selector_span(&imp.selector)));
        }
        let art = self.artifact(b, tag)?;
        if !art.library {
            let argv = [art.path.clone().into_os_string()];
            let limit = self.call_limit(tag);
            let value = self.run_program(tag, &argv, &[], want_value, limit, at)?;
            return Ok((value, Vec::new()));
        }
        let exports = self.load_library(b, tag, &art)?;
        Ok((Value::Null, exports))
    }

    /// Steps 1-4, memoized for the run (15.1).
    fn artifact(&mut self, b: &EngineBlock, tag: &'static str) -> Exec<Rc<Artifact>> {
        if let Some(done) = self.compiled.memo.get(&b.unit_id) {
            return done.clone().map_err(Flow::Error);
        }
        let r = self.build(b, tag);
        match &r {
            Ok(a) => {
                self.compiled.memo.insert(b.unit_id, Ok(a.clone()));
            }
            Err(Flow::Error(e)) => {
                self.compiled.memo.insert(b.unit_id, Err(e.clone()));
            }
            Err(_) => {}
        }
        r
    }

    fn build(&mut self, b: &EngineBlock, tag: &'static str) -> Exec<Rc<Artifact>> {
        let at = b.tag.span;
        let script = self.sm.file(b.unit_id.file).path.clone();
        let dir = std::path::absolute(script.parent().unwrap_or(&script)).unwrap_or_else(|_| script.parent().unwrap_or(&script).to_path_buf());
        // Steps 1-2: the body and its signatures, text only.
        let defs = c::definitions(&b.body);
        let library = b.directives.exports.is_some();
        let (gen, exports) = if library {
            let exports = self.export_list(b, &defs)?;
            let named: Vec<(&str, &Sig)> = exports.iter().map(|(n, s, _)| (&**n, s)).collect();
            (shims::c_library(&b.body, &named), exports)
        } else {
            let has_main = defs.iter().any(|d| d.name == "main");
            if !has_main && !defs.is_empty() {
                let msg = format!("{} defines functions but no main — write main yourself to use helper functions", self.block_name(b));
                return Err(self.raise(raise_new("BuildError", msg), at));
            }
            (shims::c_program(&b.body, has_main), Vec::new())
        };
        // Step 3: the cache.
        let cfg = self.registry.config();
        let engine_cfg = cfg.engines.get(tag);
        let flags = engine_cfg.and_then(|e| e.flags.as_ref()).map(|f| f.value.clone()).unwrap_or_default();
        let command = engine_cfg.and_then(|e| e.command.as_ref()).map(|c| c.value.clone());
        let tail = compile_args(library, &dir, &flags);
        let headers = cache::local_headers(&b.body, &dir);
        let mut parts = cache::KeyParts { engine: tag, mode: if library { "lib" } else { "prog" }, command: command.as_deref(), flags: &tail, prelude: &gen.prelude, source: &b.body, ordinal: 0, headers: &headers };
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
        let (root, cached) = match cache::root() {
            Some(r) => (r, true),
            None => {
                let run = crate::config::rundir::run_dir().map_err(|m| self.raise(raise_new("IOError", m), at))?.join("build");
                std::fs::create_dir_all(&run).map_err(|e| self.raise(raise_new("IOError", format!("cannot make {}: {}", run.display(), crate::syntax::span::os_message(&e))), at))?;
                (run, false)
            }
        };
        let name = cache::artifact_name(&k, library);
        let entry = root.join(&k);
        let exports: Vec<(Rc<str>, Sig)> = exports.into_iter().map(|(n, s, _)| (n, s)).collect();
        if entry.join(&name).is_file() {
            return Ok(Rc::new(Artifact { path: entry.join(&name), entry, cached, fresh: false, library, exports }));
        }
        // Step 4: the toolchain, only now, and the build.
        let engine = self.registry.resolve_tag(tag).map_err(|f| self.raise(f, at))?;
        self.compile(b, &engine.argv, &root, &k, &gen, &tail, &name)?;
        Ok(Rc::new(Artifact { path: entry.join(&name), entry, cached, fresh: true, library, exports }))
    }

    /// 15.2: each export's name, lowered signature and the item it came from; what `*` leaves out
    /// is recorded with why.
    fn export_list(&mut self, b: &EngineBlock, defs: &[c::Def]) -> Exec<Vec<(Rc<str>, Sig, Span)>> {
        let ex = b.directives.exports.as_ref().expect("a definition block");
        let block = self.block_name(b);
        let of = |name: &str| -> Vec<&c::Def> { defs.iter().filter(|d| d.name == name).collect() };
        let mut out = Vec::new();
        for item in &ex.items {
            let ds = of(&item.text);
            if ds.is_empty() {
                let msg = format!("{block} exports '{}', but does not define it as a function", item.text);
                return Err(self.raise(raise_new("ImportError", msg), item.span));
            }
            let name = &item.text;
            let msg = match c::lowered(&ds) {
                Ok(sig) => {
                    out.push((item.text.clone(), sig, item.span));
                    continue;
                }
                Err(c::Unexportable::Unreadable) => format!("cannot read the signature of '{name}' — write a wrapper with a plain signature"),
                Err(c::Unexportable::Several) => format!("'{name}' has several definitions — write a wrapper with a plain signature"),
                Err(c::Unexportable::Type(why)) => format!("'{name}' can't be exported: {why} — write a wrapper with a plain signature"),
            };
            return Err(self.raise(raise_new("BuildError", msg), item.span));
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
                    None => out.push((d.name.as_str().into(), c::lowered(&ds).ok().expect("star_skip checked it"), star)),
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
    fn compile(&mut self, b: &EngineBlock, program: &[OsString], root: &Path, k: &str, gen: &shims::Generated, tail: &[String], name: &str) -> Exec<()> {
        let at = b.tag.span;
        let io = |what: &str, e: std::io::Error| raise_new("IOError", format!("cannot build {}: {what}: {}", "the block", crate::syntax::span::os_message(&e)));
        cache::sweep(root);
        let tmp = cache::temp_dir(root, k).map_err(|e| self.raise(io("cannot make a build folder", e), at))?;
        let cleanup = |tmp: &Path| {
            let _ = std::fs::remove_dir_all(tmp);
        };
        let written = std::fs::write(tmp.join("unit.c"), &gen.source).and_then(|()| match &gen.header {
            Some(h) => std::fs::write(tmp.join("v2.h"), h),
            None => Ok(()),
        });
        if let Err(e) = written {
            cleanup(&tmp);
            return Err(self.raise(io("cannot write its source", e), at));
        }
        let mut argv: Vec<OsString> = program.to_vec();
        argv.extend(tail.iter().map(|a| OsString::from(a.replace("{src}", "unit.c").replace("{out}", name))));
        // Diagnostics in English, whatever the user's locale (15.7).
        let env = [(OsString::from("LC_ALL"), OsString::from("C"))];
        let ran = crate::engines::process::run_captured_in(&argv, &tmp, &env, None);
        crate::engines::process::stop_if_interrupted();
        let done = match ran {
            Ok(d) => d,
            Err(spawn) => {
                cleanup(&tmp);
                return Err(self.raise(raise_new("EngineNotFound", spawn.message), at));
            }
        };
        let shown: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
        let output = format!("{}{}", String::from_utf8_lossy(&done.stdout), String::from_utf8_lossy(&done.stderr));
        let _ = std::fs::write(tmp.join("build.log"), format!("{}\n\n{output}", shown.join(" ")));
        if !done.status.success() || !tmp.join(name).is_file() {
            cleanup(&tmp);
            return Err(self.build_error(b, gen, &output, done.status.describe()));
        }
        // Only the artifact and build.log stay (15.6).
        if let Ok(files) = std::fs::read_dir(&tmp) {
            for f in files.flatten() {
                let n = f.file_name();
                if n != name && n != "build.log" {
                    let _ = std::fs::remove_file(f.path());
                }
            }
        }
        if let Err(e) = cache::commit(root, &tmp, k) {
            cleanup(&tmp);
            return Err(self.raise(io("cannot store it in the build cache", e), at));
        }
        Ok(())
    }

    /// 15.7: the compiler's output mapped to `.v2` positions; the first error is the message and
    /// the span; `data` holds every mapped diagnostic and the raw output.
    fn build_error(&self, b: &EngineBlock, gen: &shims::Generated, output: &str, status: String) -> Flow {
        let file = b.unit_id.file;
        let display = self.sm.file(file).display.clone();
        let mut diags: Vec<Diagnostic> = Vec::new();
        for line in output.lines() {
            let Some((generated, n, col, severity, message)) = parse_gcc_line(line) else { continue };
            let (span, message) = if generated {
                // A shim's line: the `@export` item that made it (15.7).
                let item = gen.shim_lines.iter().find(|(lo, hi, _)| (*lo..=*hi).contains(&n)).map(|&(_, _, i)| i);
                let ex = b.directives.exports.as_ref();
                let name = item.and_then(|i| ex.and_then(|e| e.items.get(i)).map(|it| it.text.to_string()));
                let span = item.and_then(|i| ex.and_then(|e| e.items.get(i).map(|it| it.span).or(e.star)));
                match name {
                    Some(name) => (span, format!("in generated wrapper for '{name}': {message}")),
                    None => (span.or(Some(b.tag.span)), format!("in generated code: {message}")),
                }
            } else if n >= 1 && n <= b.loc.line_count {
                let line = b.loc.body_first_line + n - 1;
                let col = col.and_then(|c| b.loc.col(n, c)).unwrap_or_else(|| {
                    let text = self.sm.line_text(file, line);
                    text.chars().take_while(|c| c.is_whitespace()).count() as u32 + 1
                });
                (self.sm.span_at(file, line, col), message.to_string())
            } else {
                (None, message.to_string())
            };
            let (line, col) = span.map_or((0, 0), |s| (s.line, s.col));
            diags.push(Diagnostic { span, file: display.to_string(), line, col, severity: severity.to_string(), message });
        }
        let first = diags.iter().find(|d| d.severity.ends_with("error"));
        let reason = match first {
            Some(d) => d.message.clone(),
            // A linker's error (`undefined reference to 'sqrt'`) names no line of the block.
            None => output.lines().map(str::trim).find(|l| l.contains("error")).or_else(|| output.lines().map(str::trim).rfind(|l| !l.is_empty())).map_or_else(|| format!("the compiler {status}"), str::to_string),
        };
        let mut e = ErrorValue::new("BuildError", format!("{} failed to compile: {reason}", self.block_name(b)));
        let list: Vec<Value> = diags
            .iter()
            .map(|d| {
                let mut m = DictMap::new();
                m.insert("file".into(), Value::str(&d.file));
                m.insert("line".into(), Value::Int(d.line.into()));
                m.insert("col".into(), Value::Int(d.col.into()));
                m.insert("severity".into(), Value::str(&d.severity));
                m.insert("message".into(), Value::str(&d.message));
                Value::dict(m)
            })
            .collect();
        let mut cut = output.len().min(MAX_OUTPUT);
        while !output.is_char_boundary(cut) {
            cut -= 1;
        }
        let mut data = DictMap::new();
        data.insert("diagnostics".into(), Value::list(list));
        data.insert("output".into(), Value::str(&output[..cut]));
        e.data = Value::dict(data);
        // Uncaught, it prints its diagnostics after the excerpt; warnings never (2.4, 15.7).
        let printed: Vec<String> = diags.iter().filter(|d| d.severity != "warning").take(MAX_PRINTED).map(|d| format!("  {}:{}:{}: {}: {}\n", d.file, d.line, d.col, d.severity, d.message)).collect();
        if !printed.is_empty() {
            let _ = e.detail.set(printed.concat().into());
        }
        let span = first.and_then(|d| d.span).unwrap_or(b.tag.span);
        self.raise(Flow::Error(Rc::new(e)), span)
    }

    /// 15.8: load and bind; a library from the cache whose image is damaged, or that lacks a
    /// symbol, is evicted and rebuilt once.
    fn load_library(&mut self, b: &EngineBlock, tag: &'static str, art: &Rc<Artifact>) -> Exec<Vec<Export>> {
        match self.bind_library(b, tag, art) {
            Ok(exports) => Ok(exports),
            Err((_, damaged)) if damaged && art.cached && !art.fresh => {
                let _ = std::fs::remove_dir_all(&art.entry);
                self.compiled.memo.remove(&b.unit_id);
                let fresh = self.artifact(b, tag)?;
                self.bind_library(b, tag, &fresh).map_err(|(why, _)| self.raise(raise_new("FFILoadError", why), b.tag.span))
            }
            Err((why, _)) => Err(self.raise(raise_new("FFILoadError", why), b.tag.span)),
        }
    }

    /// The library loaded, its `__v2_*` functions found and `__v2_init` called, each export bound
    /// as a native function; or why not, and whether a rebuild would help.
    fn bind_library(&mut self, b: &EngineBlock, tag: &'static str, art: &Artifact) -> Result<Vec<Export>, (String, bool)> {
        let lib = crate::ffi::lib::load_path(&art.path).map_err(|text| {
            let damaged = ["invalid ELF header", "file too short", "not a mach-o file", "(os error 193)", "(os error 1006)"].iter().any(|m| text.contains(m));
            (format!("cannot load the library of {}: {text}", self.block_name(b)), damaged)
        })?;
        let mut missing = Vec::new();
        let mut find = |name: &str| {
            let p = lib.symbol(name);
            if p.is_none() {
                missing.push(name.to_string());
            }
            p
        };
        let init = find("__v2_init");
        let free = find("__v2_free");
        let flush = find("__v2_flush");
        let codes: Vec<Option<*mut c_void>> = art.exports.iter().map(|(n, _)| find(&format!("__v2x_{n}"))).collect();
        if !missing.is_empty() {
            return Err((format!("not found in library '{}' ({}): {}", self.block_name(b), lib.shown, missing.join(", ")), true));
        }
        // SAFETY: the generated tail defines these with exactly these signatures (15.4).
        let (init, free, flush) = unsafe {
            (
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*const HostApi)>(init.expect("checked")),
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_char)>(free.expect("checked")),
                std::mem::transmute::<*mut c_void, unsafe extern "C" fn()>(flush.expect("checked")),
            )
        };
        let api: &'static HostApi = Box::leak(Box::new(HostApi { unit: 0, call: host_call, last_error: host_last_error }));
        // SAFETY: the library stores the pointer, which lives for the rest of the process.
        unsafe { init(api) };
        let compiled = Compiled { tag, free, flush };
        Ok(art
            .exports
            .iter()
            .zip(codes)
            .map(|((name, sig), code)| {
                let f = NativeFn::compiled(lib, sig.clone(), code.expect("checked"), compiled);
                Export { name: name.clone(), value: Value::func(Callable::Native(Rc::new(f))), func: true }
            })
            .collect())
    }
}

/// The host API a library's `__v2_init` receives (15.4). Calls into V2 from compiled code come
/// with 2.6; until then `call` fails, saying so.
#[repr(C)]
struct HostApi {
    unit: u64,
    call: unsafe extern "C" fn(u64, *const c_char, *const c_char) -> *const c_char,
    last_error: unsafe extern "C" fn() -> *const c_char,
}

unsafe extern "C" fn host_call(_unit: u64, _route: *const c_char, _args: *const c_char) -> *const c_char {
    std::ptr::null()
}

unsafe extern "C" fn host_last_error() -> *const c_char {
    c"calling V2 from compiled code isn't in this version of V2 yet".as_ptr()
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
    fn command_lines_put_user_flags_after_the_source() {
        let args = compile_args(true, Path::new("/proj"), &["-O3".into(), "-lfoo".into()]);
        assert_eq!(args.join(" "), "-std=gnu11 -O2 -shared -fPIC -fvisibility=hidden -Wl,--no-undefined -I/proj -Wl,-rpath,/proj {src} -O3 -lfoo -o {out} -lm");
        assert_eq!(compile_args(false, Path::new("/proj"), &[]).join(" "), "-std=gnu11 -O2 -I/proj {src} -o {out} -lm");
    }
}
