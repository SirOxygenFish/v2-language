//! `v2 build` (DOCS 15.1, INTERNALS 19.5, ch. 23): a plain V2 program compiled into C that runs
//! on the C runtime `v2rt` (`src/build/v2rt/`), built by the C compiler into one executable.
//!
//! The generated code follows the walker (5.6-5.8): frames with layouts and slots by position,
//! by name when a slot is empty; the binder for calls; errors as a status with the error in
//! `v2_err`. Each function body is a C function with an array of temporaries `t` (each owned,
//! null when free) and its open frames `F`; an error jumps to the innermost handler, which
//! releases what is live above it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use indexmap::{IndexMap, IndexSet};

mod calls;
mod known;
mod lent;
mod texts;

use super::packed::Ask;
use super::typed::{infer, int_lit, sign, Held};
use crate::engines::handles::has_operators;
use crate::engines::imports::FileScope;
use crate::runtime::builtins::BUILTINS;
use crate::runtime::interp::{index_null_hint, lines_of, loop_null_hint, null_hint, null_source, pairs_texts, target_null_hint};
use crate::runtime::methods::{MethodDef, BYTES_METHODS, DICT_METHODS, LIST_METHODS, STR_METHODS};
use crate::runtime::value::Value;
use crate::syntax::ast::*;
use crate::runtime::module::Parsed;
use crate::syntax::scan::canonical_tag;
use crate::syntax::span::{shown_path, shown_text, FileId, LoadError, SourceMap, Span};

/// The runtime, written out with the generated code.
const RUNTIME: &[(&str, &str)] = &[
    ("v2rt.h", include_str!("v2rt/v2rt.h")),
    ("bytes.h", include_str!("v2rt/bytes.h")),
    ("value.c", include_str!("v2rt/value.c")),
    ("ops.c", include_str!("v2rt/ops.c")),
    ("access.c", include_str!("v2rt/access.c")),
    ("error.c", include_str!("v2rt/error.c")),
    ("frame.c", include_str!("v2rt/frame.c")),
    ("call.c", include_str!("v2rt/call.c")),
    ("builtins.c", include_str!("v2rt/builtins.c")),
    ("methods.c", include_str!("v2rt/methods.c")),
    ("gc.c", include_str!("v2rt/gc.c")),
    ("unicode_tables.h", include_str!("v2rt/unicode_tables.h")),
    ("unicode.c", include_str!("v2rt/unicode.c")),
    ("io.c", include_str!("v2rt/io.c")),
    ("json.c", include_str!("v2rt/json.c")),
    ("files.c", include_str!("v2rt/files.c")),
    ("exec.c", include_str!("v2rt/exec.c")),
    ("parallel.c", include_str!("v2rt/parallel.c")),
    ("numbers.c", include_str!("v2rt/numbers.c")),
];

/// What the runtime of a program that carries `v2` has more (23.6).
const CARRIED: &[(&str, &str)] = &[("v2host.h", include_str!("v2rt/v2host.h")), ("host.c", include_str!("v2rt/host.c"))];

/// Past this many temporaries a function keeps them on the heap (`Gen::locals`).
const BIG_TEMPS: usize = 64;

/// About how many bytes of C a piece of a file's top level takes (`Gen::module`).
const PIECE: usize = 16_000;
/// Generated C past which its functions go in files compiled at once (`split`).
const SPLIT: usize = 256 << 10;

/// The builtins a built program has only when it carries the runtime (23.6).
const ENGINE_BUILTINS: [&str; 1] = ["has_lang"];

/// The builtins a built program has, in its table's order: the engine builtins only when it
/// carries the runtime, which answers them (23.6).
fn built_builtins(carried: bool) -> impl Iterator<Item = &'static crate::runtime::builtins::BuiltinDef> {
    BUILTINS.iter().filter(move |d| carried || !ENGINE_BUILTINS.contains(&d.name))
}

/// `v2 build FILE`, `pack` with `--pack` (23.7): the exit code (19.5).
pub fn build(path: &str, pack: Option<&Ask>, cfg: Rc<crate::config::Config>) -> i32 {
    // A build a run started (23.5): its lock goes, and a failure is marked, however it ends.
    let for_run = super::runs::for_run();
    let code = build_to(path, pack, cfg, for_run.as_deref());
    if let Some(exe) = &for_run {
        super::runs::finished(exe, code);
    }
    code
}

fn build_to(path: &str, pack: Option<&Ask>, cfg: Rc<crate::config::Config>, for_run: Option<&Path>) -> i32 {
    if let Some(msg) = crate::cli::entry_error(path, &[], "v2 build") {
        stderrln!("v2: {msg}");
        return 2;
    }
    let mut sm = SourceMap::new();
    let (file, program, parsed) = match crate::runtime::module::load_entry(&mut sm, path, &|| {}) {
        Ok(loaded) => loaded,
        Err(code) => return code,
    };
    // What each import statement finds.
    let (outcomes, order, broken) = import_outcomes(&mut sm, file, &program, &parsed);
    if for_run.is_none() {
        for line in broken {
            stderrln!("{}", shown_text(&line));
        }
    }
    let programs: Vec<(FileId, &[Stmt])> = std::iter::once((file, &program[..])).chain(order.iter().filter_map(|p| match parsed.get(p) {
        Some(Parsed::Ok { file, program }) => Some((*file, &program[..])),
        _ => None,
    })).collect();
    // A program with a block carries the runtime (23.6), which then does what its blocks need.
    let carried = programs.iter().any(|(_, p)| has_block(p));
    let reg = carried.then(|| crate::engines::registry::Registry::real(cfg.clone(), crate::engines::resolve::CacheMode::ReadWrite));
    // What a built program can't hold, the first in source order, the entry file first (23.1).
    for (_, prog) in &programs {
        if let Some(span) = computed_lang(prog) {
            let f = sm.file(span.file);
            stderrln!("{}:{}:{}: v2 build can't build a lang statement's value that isn't a literal: run the script with v2 {}", f.display, span.line, span.col, shown_path(path));
            return 1;
        }
    }
    // A build a run started: only of the files that run hashed (one may have changed since).
    if let Some(exe) = for_run {
        if super::runs::name(&sm, file, cfg.recursion_limit()).is_none_or(|n| exe.file_name() != Some(n.as_ref())) {
            return super::runs::CHANGED;
        }
    }
    let mut gen = Gen::new(&sm, &parsed, &outcomes);
    gen.carried = carried;
    // A build a run started (23.5): each file's folder is script_dir(), as in the run.
    gen.absolute_dirs = for_run.is_some();
    gen.max_calls = cfg.recursion_limit();
    // The file each import statement finds.
    let entry = &sm.file(file).path;
    let finds = outcomes.iter().filter_map(|(&at, found)| match found {
        Found::Module(p) if p == entry => Some((at, file.0)),
        Found::Module(p) => match parsed.get(p) {
            Some(Parsed::Ok { file, .. }) => Some((at, file.0)),
            _ => None,
        },
        _ => None,
    });
    gen.asks = programs.iter().any(|(_, p)| has_asked(p));
    gen.typed = super::typed::Plan::new(&programs, &finds.collect(), gen.asks);
    let c = gen.program(file, &program);
    let nfiles = gen.files.len();
    // Next to the script as it was named (a link's own folder, not its target's: DOCS 15.1).
    let mut out = output_path(Path::new(path));
    // Debug builds: where the test harness wants the program (`V2_TEST_BUILD`, 22.2).
    if cfg!(debug_assertions) {
        if let Some(p) = std::env::var_os("V2_TEST_BUILD_OUT") {
            out = PathBuf::from(p);
        }
    }
    if let Some(exe) = for_run {
        return if compile(&c, exe, cfg, None, None).is_ok() { 0 } else { 1 };
    }
    // The sources a carried runtime reads again (23.6): every file, in the order of their ids,
    // each with its path from the script's folder; and which of them is the script.
    let mut sources: Option<Vec<(String, Vec<u8>)>> = reg.is_some().then(|| {
        let entry = &sm.file(file).path;
        let rel = |path: &Path| {
            let (dir, name) = (relative_dir(entry, path), path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
            if dir.is_empty() { name } else { format!("{dir}/{name}") }
        };
        let files = sm.files().iter().enumerate().map(|(id, f)| (format!("src/{id}"), super::carried::source_entry(&rel(&f.path), &f.display, &f.text)));
        std::iter::once(("entry".to_string(), rel(entry).into_bytes())).chain(files).collect()
    });
    // And what its compiled blocks and `build:` languages' blocks compile to, compiled now, so
    // no toolchain is looked for when it runs.
    let (mut needs, mut loads) = (Vec::new(), false);
    if let Some(entries) = sources.as_mut() {
        match super::carried::compile_blocks(&sm, &sm.file(file).path, cfg.clone(), path) {
            Ok(built) => {
                entries.extend(built.entries);
                (needs, loads) = (built.needs, built.loads);
            }
            Err(code) => return code,
        }
    }
    let packing = match pack.map(|ask| Packing::new(ask, &needs, reg.as_ref(), sm.file(file).path.parent().unwrap_or(Path::new("/")), &out, &cfg)) {
        Some(Err(msg)) => {
            stderrln!("v2: {}", shown_path(&msg));
            return 2;
        }
        Some(Ok(p)) if p.needs.is_empty() && !loads => {
            stderrln!("v2: nothing to pack: {} uses no language that needs a program where it runs", sm.file(file).display);
            None
        }
        p => p.and_then(Result::ok),
    };
    match compile(&c, &out, cfg.clone(), sources.as_deref(), packing.as_ref()) {
        Ok((report, not_listed)) => {
            let name = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            stdoutln!("built {} ({nfiles} file{})", shown_path(&name), if nfiles == 1 { "" } else { "s" });
            stdout!("{report}");
            if let Some(msg) = not_listed {
                stderrln!("v2: {}: the next build won't know what this trial run used", shown_path(&msg));
                return 1;
            }
            0
        }
        Err(Failure::NotPacked(msg)) => {
            stderrln!("v2: nothing is built: {}", shown_path(&msg));
            1
        }
        Err(Failure::NoCompiler(msg)) => {
            stderrln!("v2: {}", shown_text(&msg));
            3
        }
        // The machine's limits, not V2's mistakes: a very big script makes a lot of C (23.2).
        Err(Failure::Refused(text)) if ["out of memory", "memory exhausted", "Killed signal terminated program", "Cannot allocate memory"].iter().any(|m| text.contains(m)) => {
            stderr!("{text}");
            let size: usize = c.iter().map(|(_, text)| text.len()).sum();
            stderrln!("v2: the C compiler ran out of memory on the generated code ({} MB of C): split the script into smaller files, or build it where the compiler has more memory", size.div_ceil(1 << 20));
            1
        }
        Err(Failure::Refused(text)) if ["No space left on device", "Disk quota exceeded"].iter().any(|m| text.contains(m)) => {
            stderr!("{text}");
            stderrln!("v2: the C compiler ran out of disk space");
            1
        }
        // V2's own headers are beside the code, so a header is one of the C library's: gcc's words, then clang's. Else it is
        // the compiler's `cc1`, `as` or `ld`: gcc's words, those of gcc 11 last.
        Err(Failure::Refused(text)) if ["h: No such file or directory", "h' file not found", "fatal error: cannot execute '", "fatal error: cannot find '", "error trying to exec '"].iter().any(|m| text.contains(m)) => {
            stderr!("{text}");
            stderrln!("v2: a part of the C compiler or of the C library is missing; install them: {}", crate::engines::spec::install_hint("c"));
            1
        }
        Err(Failure::Refused(text)) => {
            stderr!("{text}");
            stderrln!("v2: internal error: the C compiler refused the generated code");
            101
        }
        Err(Failure::Io(msg)) => {
            stderrln!("v2: {}", shown_path(&msg));
            1
        }
    }
}

/// `app.v2` → `app` next to it; a name without `.v2` gets `.bin` added, so the script stays.
fn output_path(source: &Path) -> PathBuf {
    let name = source.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let stem = match name.len().checked_sub(3) {
        Some(k) if name.is_char_boundary(k) && name[k..].eq_ignore_ascii_case(".v2") && k > 0 => name[..k].to_string(),
        _ => format!("{name}.bin"),
    };
    source.with_file_name(stem)
}

/// What `--pack` packs, and how its trial run goes (23.7).
struct Packing<'a> {
    ask: &'a Ask,
    /// The program's languages that need a program where they run, by id.
    needs: IndexSet<String>,
    /// Those `--pack=…` names, else none: all of them.
    chosen: IndexSet<String>,
    /// The program V2 would start for each now, and its version, if it finds one.
    engines: Vec<(String, super::packed::Now)>,
    /// The script's folder.
    script: PathBuf,
    /// The program's name in its trial run.
    name: OsString,
    /// What the trial runs before this one packed.
    list: super::packlist::List,
    cfg: &'a crate::config::Config,
}

impl<'a> Packing<'a> {
    fn new(ask: &'a Ask, needs: &[(String, String)], reg: Option<&crate::engines::registry::Registry>, script: &Path, out: &Path, cfg: &'a crate::config::Config) -> Result<Packing<'a>, String> {
        let mut chosen = IndexSet::new();
        for tag in &ask.langs {
            let spec = reg.and_then(|r| r.canonical(tag));
            let id = spec.map(|s| s.session_of.as_ref().unwrap_or(&s.id).to_string());
            match needs.iter().find(|(t, l)| t == tag || Some(l) == id.as_ref()) {
                Some((_, id)) => chosen.insert(id.clone()),
                None if spec.is_some_and(|s| s.kind == crate::engines::spec::EngineKind::Compiled) => return Err(format!("--pack={tag}: v2 build compiles {tag} blocks into the program, so there is nothing to pack")),
                None => return Err(format!("--pack={tag}: the script uses no {tag}")),
            };
        }
        let ids: IndexSet<String> = needs.iter().map(|(_, id)| id.clone()).collect();
        let now = |id: &String| reg.and_then(|r| r.canonical(id).and_then(|s| r.resolve(s).ok())).map(|e| (e.argv.first().map(PathBuf::from), e.version)).unwrap_or_default();
        let engines = ids.iter().map(|id| (id.clone(), now(id))).collect();
        let list = super::packlist::List::read(out, &std::fs::canonicalize(&cfg.root).unwrap_or_else(|_| cfg.root.clone()))?;
        Ok(Packing { ask, needs: ids, chosen, engines, script: script.to_path_buf(), name: out.into(), list, cfg })
    }

    /// The trial run of `exe`, and what goes into the program from it.
    fn trial(&self, exe: &Path) -> Result<super::packed::Chosen, String> {
        stderrln!("v2: trial run: what the script's languages use now goes into the program");
        let args: Vec<OsString> = std::iter::once(self.name.clone()).chain(self.ask.args.iter().map(OsString::from)).collect();
        let trial = super::trial::of(exe, &args)?;
        let now = |id: &str| self.engines.iter().find(|(l, _)| l == id).map(|(_, now)| now.clone()).unwrap_or_default();
        super::packed::choose(&trial, &self.list, &self.needs, &self.chosen, self.ask, &self.script, self.cfg, now)
    }
}

enum Failure {
    NoCompiler(String),
    /// `--pack`'s trial run failed.
    NotPacked(String),
    Refused(String),
    Io(String),
}

/// The generated C and the runtime, compiled: the runtime's objects once per compiler and
/// runtime text (cached in `~/.v2/cache/build/rt-<key>`), then the program, into `out` through a
/// temp name and a rename.
/// `carry`: the program carries the runtime (23.6): its code is a shared object with the same
/// runtime built as one (`-fPIC`, a cache key of its own), and `out` is this `v2`, then the
/// shared object and `carry`'s entries, then the trailer. `packing`: the program is run once from
/// the build's temp folder, and what that run used goes into `out` too; returned is what to say
/// about it.
fn compile(files: &[(String, String)], out: &Path, cfg: Rc<crate::config::Config>, carry: Option<&[(String, Vec<u8>)]>, packing: Option<&Packing>) -> Result<(String, Option<String>), Failure> {
    let max_calls = cfg.recursion_limit();
    let reg = crate::engines::registry::Registry::real(cfg, crate::engines::resolve::CacheMode::ReadWrite);
    let cc: Vec<OsString> = match reg.resolve_tag("c") {
        Ok(e) => e.argv.clone(),
        Err(crate::runtime::error::Flow::Error(e)) => return Err(Failure::NoCompiler(format!("v2 build needs a C compiler: {}", e.message))),
        Err(_) => return Err(Failure::NoCompiler("v2 build needs a C compiler".into())),
    };
    // `a * b - c` is rounded twice, as in a run: clang makes one step of it when it may, gcc with -march=native.
    // `x ** -1.0` is the C library's `pow`, as there: gcc divides, and clang takes `exp2` for `2.0 ** x`, whose last
    // bit can be another.
    // The stack protector for functions with text buffers, as gcc and clang have it: a distribution's default (-strong)
    // also checks each function that hands on the address of a value.
    // Each function and table in a section of its own: the link leaves out those that nothing in the program reaches.
    let mut flags: Vec<&str> = vec!["-O2", "-std=gnu11", "-ffp-contract=off", "-fno-builtin-pow", "-fstack-protector", "-ffunction-sections", "-fdata-sections", "-w"];
    // Debug builds of v2 make programs that take its test switches (V2_TEST_MAX_READ).
    if cfg!(debug_assertions) {
        flags.push("-DV2_DEBUG");
    }
    // Hidden symbols: the code reaches its own globals and functions directly, as a program's does.
    if carry.is_some() {
        flags.extend(["-fPIC", "-fvisibility=hidden", "-DV2_CARRIED"]);
    }
    let flags = &flags[..];
    let runtime: Vec<(&str, &str)> = RUNTIME.iter().chain(if carry.is_some() { CARRIED } else { &[] }).copied().collect();
    let mut hasher_input = Vec::new();
    for a in &cc {
        hasher_input.extend_from_slice(a.to_string_lossy().as_bytes());
        hasher_input.push(0);
    }
    for f in flags.iter() {
        hasher_input.extend_from_slice(f.as_bytes());
        hasher_input.push(0);
    }
    for (name, text) in &runtime {
        hasher_input.extend_from_slice(name.as_bytes());
        hasher_input.push(0);
        hasher_input.extend_from_slice(text.as_bytes());
    }
    let key = super::cache::sha256_hex(&hasher_input);
    let root = match super::cache::root() {
        Some(r) => r,
        None => crate::config::rundir::run_dir().map(Path::to_path_buf).map_err(Failure::Io)?,
    };
    let rt_name = format!("rt-{}", &key[..16]);
    let rt = root.join(&rt_name);
    let objects: Vec<String> = runtime.iter().filter(|(n, _)| n.ends_with(".c")).map(|(n, _)| n.replace(".c", ".o")).collect();
    // Temp folders a killed build left behind, a day old (15.7).
    super::cache::sweep(&root);
    if !objects.iter().all(|o| super::cache::held(&root, &rt_name, o).is_some()) {
        let tmp = super::cache::temp_dir(&root, &rt_name).map_err(|e| Failure::Io(format!("cannot make a build folder in {}: {e}", root.display())))?;
        for (name, text) in &runtime {
            std::fs::write(tmp.join(name), text).map_err(|e| Failure::Io(format!("cannot write {name}: {e}")))?;
        }
        let names: Vec<&str> = runtime.iter().map(|(n, _)| *n).filter(|n| n.ends_with(".c")).collect();
        compile_each(&cc, flags, &names, &tmp)?;
        for (name, _) in &runtime {
            let _ = std::fs::remove_file(tmp.join(name));
        }
        super::cache::commit(&root, &tmp, &rt_name, &objects).map_err(|e| Failure::Io(format!("cannot keep the runtime's build: {e}")))?;
    }
    let mut tmp = super::cache::temp_dir(&root, "prog").map_err(|e| Failure::Io(format!("cannot make a build folder in {}: {e}", root.display())))?;
    if cfg!(debug_assertions) && std::env::var_os("V2_TEST_BUILD_KEEP").is_some() {
        stderrln!("v2: kept {}", tmp.display());
        tmp.keep = true;
    }
    let headers = runtime.iter().copied().filter(|(n, _)| *n == "v2rt.h" || *n == "v2host.h");
    for (name, text) in headers.chain(files.iter().map(|(n, c)| (n.as_str(), c.as_str()))) {
        std::fs::write(tmp.join(name), text).map_err(|e| Failure::Io(format!("cannot write {name}: {e}")))?;
    }
    // Several files: each compiled at once, then linked.
    let sources: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).filter(|n| n.ends_with(".c")).collect();
    let mut inputs: Vec<OsString> = sources.iter().map(OsString::from).collect();
    if sources.len() > 1 {
        compile_each(&cc, flags, &sources, &tmp)?;
        inputs = sources.iter().map(|n| OsString::from(n.replace(".c", ".o"))).collect();
    }
    let mut argv = cc.clone();
    argv.extend(flags.iter().map(OsString::from));
    if carry.is_some() {
        argv.push("-shared".into());
    }
    argv.extend(inputs);
    argv.extend(objects.iter().map(|o| rt.join(o).into_os_string()));
    argv.extend(["-o", "prog", "-lm", "-lpthread", "-Wl,--gc-sections"].map(OsString::from));
    // (Debug builds of v2 leave the names, for perf and gdb.)
    if !cfg!(debug_assertions) {
        argv.push("-s".into());
    }
    run_cc(&argv, &tmp)?;
    let prog = tmp.join("prog");
    let unwritten = |to: &Path, e: std::io::Error| Failure::Io(format!("cannot write {}: {e}", to.display()));
    let mut chosen = None;
    if let (Some(entries), Some(packing)) = (carry, packing) {
        let exe = tmp.join("trial");
        let trial = [entries, &[("trial".to_string(), packing.script.as_os_str().as_encoded_bytes().to_vec())]].concat();
        carry_in_place(&prog, &trial, None, max_calls, &exe).map_err(|e| unwritten(&exe, e))?;
        chosen = Some(packing.trial(&exe).map_err(Failure::NotPacked)?);
    }
    match carry {
        None => put_in_place(&prog, out),
        Some(entries) if chosen.as_ref().is_some_and(super::packed::Chosen::any) => {
            // Made in the temp folder: a build that is ended while it compresses leaves nothing beside `out`.
            let whole = tmp.join("whole");
            carry_in_place(&prog, entries, chosen.as_ref(), max_calls, &whole).map_err(|e| unwritten(&whole, e))?;
            put_in_place(&whole, out)
        }
        Some(entries) => carry_in_place(&prog, entries, None, max_calls, out),
    }
    .map_err(|e| unwritten(out, e))?;
    // After the program: a build that made none adds nothing.
    let (mut report, mut not_listed) = (String::new(), None);
    if let (Some(c), Some(packing)) = (&chosen, packing) {
        report.push_str(&c.report);
        match packing.list.add(&c.new) {
            Ok(0) => {}
            Ok(n) => report.push_str(&format!("{}: {n} line{} added\n", shown_path(&packing.list.name()), if n == 1 { "" } else { "s" })),
            Err(e) => not_listed = Some(e),
        }
    }
    Ok((report, not_listed))
}

/// `prog` copied next to `out` under a new name, then renamed over it, so `out` is never half
/// written. The name is a new file of V2's own (`create_new`: O_EXCL, never a file or a link
/// another user put there first, as in a shared folder), the next number when it is taken.
fn put_in_place(prog: &Path, out: &Path) -> std::io::Result<()> {
    place(prog, out, |from, to| std::io::copy(from, to).map(|_| ()))
}

/// `put_in_place` for a program that carries the runtime (23.6): this `v2` as it is on disk,
/// then the packed files (23.7), the payload (`prog`, the shared object, `entries` and the packed
/// files' list), and the trailer.
fn carry_in_place(prog: &Path, entries: &[(String, Vec<u8>)], packed: Option<&super::packed::Chosen>, max_calls: usize, out: &Path) -> std::io::Result<()> {
    use std::io::{Read, Seek, Write};
    place(prog, out, |from, to| {
        std::io::copy(&mut std::fs::File::open(std::env::current_exe()?)?, to)?;
        let list = packed.map(|p| p.write(to)).transpose()?;
        let offset = to.stream_position()?;
        let mut so = Vec::new();
        from.read_to_end(&mut so)?;
        let all: Vec<(String, Vec<u8>)> = std::iter::once(("prog.so".to_string(), so)).chain(entries.iter().cloned()).chain(list.map(|l| ("packed".to_string(), l))).collect();
        let payload = super::carried::pack(&all);
        to.write_all(&payload)?;
        to.write_all(&super::carried::trailer(offset, &payload, max_calls))
    })
}

/// A new file next to `out` that `write` fills from `prog` (open), with `prog`'s mode, renamed
/// over `out`.
fn place(prog: &Path, out: &Path, write: impl FnOnce(&mut std::fs::File, &mut std::fs::File) -> std::io::Result<()>) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut from = std::fs::File::open(prog)?;
    let mode = from.metadata()?.permissions();
    let name = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut n = 0;
    let (staged, mut to) = loop {
        let staged = out.with_file_name(format!(".{name}.tmp{}-{n}", std::process::id()));
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o700).open(&staged) {
            Ok(f) => break (staged, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 100 => n += 1,
            Err(e) => return Err(e),
        }
    };
    let moved = write(&mut from, &mut to).and_then(|_| to.set_permissions(mode)).and_then(|_| std::fs::rename(&staged, out));
    if moved.is_err() {
        let _ = std::fs::remove_file(&staged);
    }
    moved
}

/// `cc -c` for each of `names` in `dir`, all at once (a helper thread each); the first failure,
/// in their order.
fn compile_each(cc: &[OsString], flags: &[&str], names: &[&str], dir: &Path) -> Result<(), Failure> {
    let jobs: Vec<_> = names.iter().map(|name| {
        let mut argv = cc.to_vec();
        argv.extend(flags.iter().map(OsString::from));
        argv.extend(["-c", name, "-o", &name.replace(".c", ".o")].map(OsString::from));
        let dir = dir.to_path_buf();
        crate::engines::process::spawn_helper(std::thread::Builder::new(), move || run_cc(&argv, &dir))
    })
    .collect();
    let mut r = Ok(());
    for job in jobs {
        let done = match job {
            Ok(h) => h.join().unwrap_or_else(|_| Err(Failure::Io("a C compiler's thread failed".into()))),
            Err(e) => Err(Failure::Io(format!("cannot start a thread for the C compiler: {e}"))),
        };
        if r.is_ok() {
            r = done;
        }
    }
    r
}

fn run_cc(argv: &[OsString], dir: &Path) -> Result<(), Failure> {
    let env = [(OsString::from("LC_ALL"), OsString::from("C"))];
    match crate::engines::process::run_captured_as(argv, None, Some(dir), &env, None, None) {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => {
            let mut text = String::from_utf8_lossy(&out.stderr).into_owned();
            text.push_str(&String::from_utf8_lossy(&out.stdout));
            Err(Failure::Refused(text))
        }
        Err(e) => Err(Failure::NoCompiler(format!("cannot start the C compiler: {}", e.message))),
    }
}

// -- imports (6.4) --------------------------------------------------------------------------------

/// What an `import` statement finds, as a run's `import` finds it (6.4).
enum Found {
    /// A file that parsed (or the entry, whose import is circular).
    Module(PathBuf),
    /// A file whose parse failed: its ImportError, made once.
    Failed(PathBuf),
    /// An ImportError made at the statement each time (a file that isn't there, a link that
    /// leads nowhere): its message and hint.
    Error(String, Option<String>),
}

/// What each import statement finds, by its file and offset.
type Outcomes = HashMap<(u32, u32), Found>;

/// Every import statement's outcome, by file and offset, the files parsed in the order a
/// depth-first walk from the entry meets them, and a line for each import that fails in the program.
fn import_outcomes(sm: &mut SourceMap, entry: FileId, program: &[Stmt], parsed: &HashMap<PathBuf, Parsed>) -> (Outcomes, Vec<PathBuf>, Vec<String>) {
    let mut outcomes = HashMap::new();
    let mut order: Vec<PathBuf> = Vec::new();
    let mut broken = Vec::new();
    let entry_path = sm.file(entry).path.clone();
    // Each file on the walk, its import sites and the next one to follow.
    type Walk = (FileId, Vec<(Rc<str>, Span)>, usize);
    let mut stack: Vec<Walk> = vec![(entry, crate::runtime::module::import_sites(program), 0)];
    while let Some((importer, sites, next)) = stack.last_mut() {
        let importer = *importer;
        let Some((spec, at)) = sites.get(*next).cloned() else {
            stack.pop();
            continue;
        };
        *next += 1;
        let found = match crate::runtime::module::locate(sm, importer, &spec) {
            Err((msg, hint)) => Found::Error(msg, hint),
            Ok(path) if path == entry_path => Found::Module(path),
            Ok(path) => match parsed.get(&path) {
                Some(Parsed::Ok { file, program }) => {
                    if !order.contains(&path) {
                        order.push(path.clone());
                        stack.push((*file, crate::runtime::module::import_sites(program), 0));
                    }
                    Found::Module(path)
                }
                Some(Parsed::Failed(_)) => {
                    if !order.contains(&path) {
                        order.push(path.clone());
                    }
                    Found::Failed(path)
                }
                // Not read at startup: why it can't be, as the run's import says it.
                None => match crate::runtime::module::parse_file(sm, &path) {
                    Err(e) => {
                        let (msg, hint) = match e {
                            LoadError::Io(m, hint) => (m, hint),
                            LoadError::NotUtf8 { message, .. } => (message.into(), None),
                        };
                        Found::Error(shown_path(&format!("cannot import '{spec}': {msg}")), hint.map(str::to_string))
                    }
                    Ok(_) => Found::Error(format!("cannot import '{spec}': it changed while it was being built"), None),
                },
            },
        };
        let why = match &found {
            Found::Error(msg, _) => Some(msg.clone()),
            Found::Failed(p) => match &parsed[p] {
                Parsed::Failed(d) => Some(format!("{}:{}:{}: SyntaxError: {}", d[0].display, d[0].line, d[0].col, d[0].message)),
                Parsed::Ok { .. } => None,
            },
            // (It is running for as long as the program does.)
            Found::Module(p) if *p == entry_path => Some(format!("circular import: {} is the program itself", sm.file(entry).display)),
            Found::Module(_) => None,
        };
        broken.extend(why.map(|why| format!("{}:{}:{}: this import will fail in the program: {why}", sm.file(at.file).display, at.line, at.col)));
        outcomes.insert((at.file.0, at.lo), found);
    }
    (outcomes, order, broken)
}

// -- what a built program can't hold (23.1) ------------------------------------------------------

/// The first value of a `lang` statement that V2 code computes: the runtime a program carries reads
/// them without running any (23.6).
fn computed_lang(program: &[Stmt]) -> Option<Span> {
    let mut found = None;
    walk_stmts(program, &mut |s| if let StmtKind::Lang { entries, .. } = &s.kind {
        found = found.or_else(|| entries.iter().find(|(_, e)| super::carried::literal(e).is_none()).map(|(_, e)| e.span));
    }, &mut |_| {});
    found
}

/// Whether a program has a block, an `import` from blocks or packages, an `extern`, a `lang`
/// statement or an engine builtin: built, it carries the runtime (23.6).
pub(super) fn has_block(program: &[Stmt]) -> bool {
    let (mut stmt, mut expr) = (false, false);
    walk_stmts(program, &mut |s| stmt |= matches!(s.kind, StmtKind::Block(_) | StmtKind::EngineImport(_) | StmtKind::Extern(_) | StmtKind::Lang { .. }), &mut |e| expr |= matches!(&e.kind, ExprKind::Block(_)) || matches!(&e.kind, ExprKind::Name(n, Loc::Builtin(_) | Loc::Unresolved) if ENGINE_BUILTINS.contains(&&**n)));
    stmt || expr
}

/// Whether a program has code of a language whose objects V2's operators ask (11.7). (A block of another one can import
/// such code and give V2 a function of it.)
fn has_asked(program: &[Stmt]) -> bool {
    let own = |tag: &Name| has_operators(canonical_tag(&tag.text));
    let import = |i: &EngineImport| matches!(&i.selector, Selector::Module { lang, .. } if own(lang));
    let block = |b: &EngineBlock| own(&b.tag) || b.directives.imports.iter().any(import);
    let (mut stmt, mut expr) = (false, false);
    walk_stmts(program, &mut |s| stmt |= match &s.kind {
        StmtKind::Block(b) => block(b),
        StmtKind::EngineImport(i) => import(i),
        _ => false,
    }, &mut |e| expr |= matches!(&e.kind, ExprKind::Block(b) if block(b)));
    stmt || expr
}

/// Whether a function's scopes can be C variables (23.2): no function made in them uses their names
/// (`Names::hollow`), and nothing in it imports or holds a block. (Its defaults are evaluated in the
/// binder's frame.)
pub(super) fn sealed(d: &FuncDecl) -> bool {
    d.layout.hollow()
        && match &d.body {
            FuncBody::Block(b) => unseen(&b.stmts),
            FuncBody::Expr(e) => !holds_block(e),
        }
}

/// The same of a body's scope, and of those of the bodies in it.
fn unseen_body(b: &Body) -> bool {
    b.reusable || b.layout.as_ref().is_none_or(|l| l.hollow()) && unseen(&b.stmts)
}

fn unseen(stmts: &[Stmt]) -> bool {
    stmts.iter().all(|s| {
        let mut ok = !matches!(s.kind, StmtKind::Import { .. } | StmtKind::EngineImport(_) | StmtKind::Extern(_) | StmtKind::Lang { .. } | StmtKind::Block(_));
        s.parts(&mut |p| {
            ok &= match p {
                Part::Expr(e) => !holds_block(e),
                Part::Body(b) => unseen_body(b),
            }
        });
        ok
    })
}

/// Whether there is a loop in the statements, but for those of functions made there.
fn looped(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|s| {
        let mut any = matches!(s.kind, StmtKind::While { .. } | StmtKind::For { .. });
        s.parts(&mut |p| any |= matches!(p, Part::Body(b) if looped(&b.stmts)));
        any
    })
}

fn holds_block(e: &Expr) -> bool {
    let (mut by_stmt, mut by_expr) = (false, false);
    walk_expr(e, &mut |s| by_stmt |= matches!(s.kind, StmtKind::Block(_)), &mut |e| by_expr |= matches!(e.kind, ExprKind::Block(_)));
    by_stmt || by_expr
}

// -- the generator -------------------------------------------------------------------------------

/// A C string literal of `bytes`: printable ASCII as is, everything else as an octal escape (never
/// a hex one, which would swallow the digits after it).
fn c_string(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() + 2);
    s.push('"');
    for &b in bytes {
        match b {
            b'"' => s.push_str("\\\""),
            b'\\' => s.push_str("\\\\"),
            b'?' => s.push_str("\\?"),
            0x20..=0x7e => s.push(b as char),
            _ => {
                let _ = write!(s, "\\{b:03o}");
            }
        }
    }
    s.push('"');
    s
}

/// `op` in v2rt.h's enum: `OP_ADD`.
fn op_name(op: BinOp) -> String {
    format!("OP_{op:?}").to_uppercase()
}

struct LoopCtx {
    brk: String,
    cont: String,
    /// Frames open where the loop statement is: the body's are those from here up.
    depth: usize,
    /// The temporaries the loop keeps (its snapshot): those from here up are the body's.
    temps: usize,
    /// The `finally`s around the loop: those after it are crossed by `break` and `continue`.
    fins: usize,
    /// The try bodies and catches around the loop (`Fun.tries`).
    tries: usize,
}

/// A `try` with a `finally`, while its body or catch runs. The finally is compiled once (at
/// `label`); `pk[pk]` says how it was reached: 0 the end of the body or catch, 1 an error
/// (in t[pending]), from 2 the `stubs`: a `break`, `continue` or `return` that crosses it, each
/// going on from there.
struct FinCtx {
    label: String,
    pk: usize,
    depth: usize,
    pending: usize,
    stubs: Vec<String>,
    /// A `return` crosses it: its value waits in t[pending] while the finally runs, as another
    /// `return` in there, which a `break` or a caught error can cancel, takes `rv`.
    returns: bool,
}

/// A scope open in the C function being written: a frame (its C expression), or a scope whose
/// slots are C variables, `L[base..base + n]` (23.2): a body nothing in which makes a closure, or
/// such a function's own scope, whose first slots are its `args` arguments (`Fun.args`). `objects`: which have a C
/// variable for their object too (`Gen::object_var`). `held`: how each
/// slot is kept, the arguments' first.
#[derive(Clone)]
enum Sc {
    Heap(String),
    Reg { base: usize, n: usize, layout: String, args: usize, held: Rc<[Held]>, objects: Rc<[bool]> },
}

/// Where a slot is: in a frame (its C expression), a C variable, or a C number of a `kind`, `var`, with a
/// C variable of its own, `slot`, for where a `V` is needed (`Gen::value_at`).
enum At {
    Heap(String),
    Reg(String),
    Number { var: String, kind: u16, slot: String },
}

impl At {
    fn lvalue(&self, index: u32) -> String {
        match self {
            At::Heap(f) => format!("{f}->s[{index}]"),
            At::Reg(v) => v.clone(),
            At::Number { var, .. } => unreachable!("{var} is no V"),
        }
    }
}

/// The C number of a name whose slot is `slot`: `i3` or `f3` of `L[3]`, `ai0` of the argument `A[0]`.
fn number_of(slot: &str, kind: u16) -> String {
    let (array, k) = slot.trim_end_matches(']').split_once('[').expect("an array's");
    format!("{}{}{k}", if array == "L" { "" } else { "a" }, if kind == infer::FLOAT { "f" } else { "i" })
}

/// A slot of `L` made one that isn't declared yet, around its number: a line of its own, which
/// `close_function` finds again.
const EMPTY: (&str, &str) = ("    L[", "].t = T_EMPTY;\n");
/// The same for the slot of a C number or a lent name that is declared now, which only what looks for names there sees.
const SEEN: (&str, &str) = ("    L[", "].t = T_NULL;\n");

/// The state of the C function being written.
#[derive(Default)]
struct Fun {
    code: String,
    sp: usize,
    max_t: usize,
    depth: usize,
    /// `F`'s places, 0 while no scope was a frame.
    max_f: usize,
    scopes: Vec<Sc>,
    /// The frame outside `scopes[0]`, and which of the scopes there are frames, innermost first.
    root: String,
    outer: Rc<[bool]>,
    /// Which arguments of a function without a frame are its own, in `A[]`, not the caller's in `a[]`: those it
    /// never assigns to, copied when it has a loop, which a pointer to them makes slower, and the C numbers.
    args: Vec<bool>,
    /// The C numbers among the names of its scopes, those that are lent their values, and the variables of objects.
    numbers: BTreeSet<String>,
    lent: BTreeSet<String>,
    objects: BTreeSet<String>,
    /// `L`'s slots in use, and the most ever.
    nl: usize,
    max_l: usize,
    /// `q`, the C ints of an int expression (`int_expr`): those in use, and the most ever.
    nq: usize,
    max_q: usize,
    /// `p`, the places found in values (`spot`), and `x`, the C doubles of a float expression.
    np: usize,
    max_p: usize,
    nx: usize,
    max_x: usize,
    /// Writing the general code of an expression whose numbers-in-place code is already there; of
    /// one whose values couldn't be read in place either.
    general: bool,
    slow: bool,
    /// Inside a literal of many values.
    big: bool,
    err: String,
    loops: Vec<LoopCtx>,
    fins: Vec<FinCtx>,
    /// Try bodies and catches open (before their finally): what leaves one passes 6.5's stop.
    tries: usize,
    pks: usize,
    /// The loops open that go by an `Iter`, by a counter and its end; the most of each at once.
    iters: usize,
    max_iters: usize,
    ranges: usize,
    max_ranges: usize,
    methods: usize,
    /// It has code that tells a slot of `L` not declared yet from others (`by_name`, `held`).
    empties: bool,
}

/// What must hold before a number is computed or a value read in place: C tests, in their order.
#[derive(Default)]
struct Guard {
    tests: Vec<String>,
    /// The places found so far (`p[k]`), by the C that finds them.
    found: HashMap<String, String>,
    /// The cells of `KA` the lookups use.
    keys: HashMap<String, usize>,
}

/// The places of the method `name` in the tables of v2rt.h's kinds with methods, from T_STR to T_DICT, a byte for each
/// from the lowest on, 255 for none (`v2_target`).
fn method_places(name: &str) -> u64 {
    let at = |t: &[MethodDef]| t.iter().position(|m| m.name == name).map_or(255, |i| i as u8);
    let [s, b, f, l, d] = [STR_METHODS, BYTES_METHODS, &[], LIST_METHODS, DICT_METHODS].map(at);
    u64::from_le_bytes([s, b, f, l, d, 0, 0, 0])
}

impl Guard {
    fn add(&mut self, test: String) {
        if !self.tests.contains(&test) {
            self.tests.push(test);
        }
    }

    fn text(&self) -> String {
        if self.tests.is_empty() { "1".into() } else { self.tests.join(" && ") }
    }

    /// What is at `p`, which must be a float.
    fn float(&mut self, p: &str) -> String {
        self.add(format!("{} == T_FLOAT", field(p, "t")));
        field(p, "f")
    }

    /// What is at `p`, which must be a number, as a double.
    fn number(&mut self, p: &str) -> String {
        if self.tests.contains(&format!("{} == T_FLOAT", field(p, "t"))) {
            return field(p, "f");
        }
        self.add(format!("v2_isnum({p})"));
        format!("v2_dbl({p})")
    }
}

/// A field of the `V` a C pointer is to: `&L[3]` or `p[0]`.
fn field(p: &str, name: &str) -> String {
    p.strip_prefix('&').map_or_else(|| format!("{p}->{name}"), |v| format!("{v}.{name}"))
}

/// A side of a float expression: an int literal, a number where a `spot` is, C of a double, C of a
/// comparison.
enum Num {
    Int(i64),
    At(String),
    Float(String),
    Bool(String),
}

/// An expression's number computed in C: when `guard` holds, `value`, with its tag and `V`'s field.
struct NumCode {
    guard: String,
    value: String,
    tag: &'static str,
    field: &'static str,
}

impl NumCode {
    /// The value into the C place `to`, which the value may be made of.
    fn set(&self, to: &str) -> String {
        let NumCode { value, tag, field, .. } = self;
        format!("{{ {} v = {value}; V2_SET({to}, {tag}, {field}, v); }}", if *field == "f" { "double" } else { "int64_t" })
    }
}

/// A literal that is a plain value.
fn number(e: &Expr) -> Option<NumCode> {
    let (tag, field, value) = match &e.kind {
        ExprKind::Null => ("T_NULL", "i", "0".into()),
        ExprKind::Bool(b) => ("T_BOOL", "i", (*b as u8).to_string()),
        ExprKind::Int(n) => ("T_INT", "i", int_lit(*n)),
        ExprKind::Float(x) => ("T_FLOAT", "f", format!("v2_dbits(0x{:016x}ULL)", x.to_bits())),
        _ => return None,
    };
    Some(NumCode { guard: "1".into(), value, tag, field })
}

/// How many values a literal has in it, those of its lists and dicts too, and whether all are
/// written out (and each key once): making it can't fail then.
fn weigh(e: &Expr) -> (usize, bool) {
    let more = |(n, fixed): (usize, bool), x: &Expr| {
        let (m, also) = weigh(x);
        (n + m, fixed && also)
    };
    match &e.kind {
        ExprKind::List(xs) => xs.iter().fold((1, true), more),
        ExprKind::Dict(entries) => entries.iter().map(|(_, x)| x).fold((1, plain_keys(entries)), more),
        ExprKind::Str(_) | ExprKind::Bytes(_) => (1, true),
        _ => (1, number(e).is_some()),
    }
}

/// Whether a dict literal's keys are written out, each once: they need no lookup.
pub(super) fn plain_keys(entries: &[(DictKey, Expr)]) -> bool {
    let mut seen = HashSet::new();
    entries.iter().all(|(k, _)| matches!(k, DictKey::Str(s, _) if seen.insert(&**s)))
}

/// Whether one of a literal's plain keys is a dict method's name (`Dict.named`).
fn named(entries: &[(DictKey, Expr)]) -> bool {
    entries.iter().any(|(k, _)| matches!(k, DictKey::Str(s, _) if crate::runtime::methods::is_dict_method(s)))
}

/// The byte of a text that is one ASCII character.
fn byte(text: &str) -> Option<u8> {
    match text.as_bytes() {
        [b @ 1..=127] => Some(*b),
        _ => None,
    }
}

/// The next of `n` places; `most` is how many there ever were at once.
fn take(n: &mut usize, most: &mut usize) -> usize {
    *n += 1;
    *most = (*most).max(*n);
    *n - 1
}

/// The C that lets go of the temporaries `k`, a line each.
fn let_go(k: std::ops::Range<usize>) -> String {
    k.map(|k| format!("v2_rel(&t[{k}]);\n")).collect()
}

/// What `v2_index_slow` may add to the error of an item of `obj` that isn't there.
fn index_flags(obj: &Expr) -> u8 {
    let args = matches!(&obj.kind, ExprKind::Call { callee, .. } if matches!(&callee.kind, ExprKind::Name(n, _) if &**n == "args"));
    1 | if args { 2 } else { 0 }
}

struct Gen<'a> {
    sm: &'a SourceMap,
    parsed: &'a HashMap<PathBuf, Parsed>,
    outcomes: &'a Outcomes,
    // Tables whose rows are numbered in the order they come.
    modules: IndexSet<PathBuf>,
    module_queue: Vec<usize>,
    module_defs: Vec<String>,
    /// The spec an import of each failed module was written with (its message names it).
    module_specs: HashMap<usize, String>,
    files: IndexSet<FileId>,
    scopes: HashMap<FileId, FileScope>,
    decls: String,
    /// The program's strings, `S[]`: one variable, as gcc needs minutes for a function that takes the
    /// address of thousands.
    strs: IndexSet<String>,
    nbytes: usize,
    /// The literals that are data, by their C.
    likes: IndexSet<String>,
    sites: IndexMap<(usize, u32), String>,
    /// By site, its hints for a null (`null_site`), from 1.
    nulls: HashMap<usize, (usize, usize)>,
    names: IndexMap<(usize, u32, Rc<str>), String>,
    hints: IndexSet<String>,
    layouts: IndexSet<usize>,
    /// The source texts of excerpts (`X<n>`).
    excerpts: IndexSet<String>,
    /// `RegScopes` tables (`by_name`), by their scopes.
    reg_tables: IndexSet<(usize, Vec<(usize, String)>)>,
    fns: IndexSet<usize>,
    /// Functions to compile, each with the scopes it was made in (`Fun.outer`).
    queue: Vec<(&'a FuncDecl, Rc<[bool]>)>,
    /// The functions' C, one piece each.
    bodies: Vec<String>,
    name_arrays: IndexSet<Vec<Rc<str>>>,
    labels: usize,
    /// The places of the program that look a key up, each with where it was last (`KA`).
    nkeys: usize,
    builtin_c: HashMap<&'static str, usize>,
    f: Fun,
    /// Typed code for number functions and loops (`typed.rs`).
    typed: super::typed::Plan<'a>,
    /// A program a run builds (23.5): `script_dir()` each file's own folder, not the program's.
    absolute_dirs: bool,
    /// The project's recursion limit (5.9).
    max_calls: usize,
    /// The program carries the runtime (23.6): it has blocks, and its code is a shared object.
    carried: bool,
    /// It has code of a language whose objects V2's operators ask (`asked`).
    asks: bool,
    /// The most stack a call of each function's general code takes (`fx<n>`, by the
    /// `FuncDecl`'s address): typed code's stack guard (`v2_typed_room`).
    frames: HashMap<usize, usize>,
}

impl<'a> Gen<'a> {
    fn new(sm: &'a SourceMap, parsed: &'a HashMap<PathBuf, Parsed>, outcomes: &'a Outcomes) -> Gen<'a> {
        Gen {
            sm,
            parsed,
            outcomes,
            modules: IndexSet::new(),
            module_queue: Vec::new(),
            module_defs: Vec::new(),
            module_specs: HashMap::new(),
            files: IndexSet::new(),
            scopes: HashMap::new(),
            decls: String::new(),
            strs: IndexSet::new(),
            nbytes: 0,
            likes: IndexSet::new(),
            sites: IndexMap::new(),
            nulls: HashMap::new(),
            names: IndexMap::new(),
            hints: IndexSet::new(),
            layouts: IndexSet::new(),
            reg_tables: IndexSet::new(),
            excerpts: IndexSet::new(),
            fns: IndexSet::new(),
            queue: Vec::new(),
            bodies: Vec::new(),
            name_arrays: IndexSet::new(),
            labels: 0,
            nkeys: 0,
            builtin_c: HashMap::new(),
            f: Fun::default(),
            typed: super::typed::Plan::default(),
            absolute_dirs: false,
            max_calls: 0,
            carried: false,
            asks: false,
            frames: HashMap::new(),
        }
    }

    // -- tables ----------------------------------------------------------------------------------

    fn file_of(&mut self, id: FileId) -> usize {
        self.files.insert_full(id).0
    }

    /// A static Str of the program: `&S[n]`.
    fn s(&mut self, text: &str) -> String {
        format!("&S[{}]", self.strs.insert_full(text.to_string()).0)
    }

    fn bytes(&mut self, b: &[u8]) -> String {
        let i = self.nbytes;
        self.nbytes += 1;
        let _ = writeln!(self.decls, "Bytes B{i} = {{{{V2_IMMORTAL, T_BYTES, 0, 0, 0}}, {}, (uint8_t *){}}};", b.len(), c_string(b));
        format!("&B{i}")
    }

    fn site(&mut self, span: Span) -> usize {
        let file = self.file_of(span.file);
        if let Some(i) = self.sites.get_index_of(&(file, span.lo)) {
            return i;
        }
        // The source text once for every place on its line (`X<n>`), the caret's columns apiece.
        let (text, pad) = crate::runtime::error::excerpt_parts(self.sm, span);
        let (x, new) = self.excerpts.insert_full(text);
        if new {
            let _ = writeln!(self.decls, "const char X{x}[] = {};", c_string(self.excerpts[x].as_bytes()));
        }
        self.sites.insert_full((file, span.lo), format!("{file}, {}, {}, {pad}, X{x}", span.line, span.col)).0
    }

    /// The site of an operator with the hints for a null on its left and on its right, which the runtime looks up where it
    /// fails (`Site.ha`).
    fn null_site(&mut self, at: Span, left: Option<String>, right: Option<String>) -> usize {
        let [ha, hb] = [left, right].map(|text| text.map_or(0, |t| self.hint(t) + 1));
        let site = self.site(at);
        self.nulls.insert(site, (ha, hb));
        site
    }

    /// The site of `target op= value`.
    fn op_site(&mut self, target: &Target, at: Span, value: &Expr) -> usize {
        self.null_site(at, Some(target_null_hint(self.sm, target)), Some(null_hint(self.sm, value)))
    }

    fn hint(&mut self, text: String) -> usize {
        self.hints.insert_full(text).0
    }

    fn null_hint(&mut self, e: &Expr) -> usize {
        let text = null_hint(self.sm, e);
        self.hint(text)
    }

    /// A use of a name: its NameError's static parts (5.9).
    fn name_site(&mut self, name: &Rc<str>, span: Span) -> usize {
        let file = self.file_of(span.file);
        let key = (file, span.lo, name.clone());
        if let Some(i) = self.names.get_index_of(&key) {
            return i;
        }
        let site = self.site(span);
        let inside = self.scopes.get(&span.file).and_then(|s| s.declared_inside(name, span));
        let habit = crate::runtime::interp::name_habit(name);
        let s = self.s(name);
        let opt = |t: Option<String>| t.map_or("NULL".to_string(), |t| c_string(t.as_bytes()));
        // A program with blocks: a block of the file defines the name, or has it as its label (5.9).
        let import = self.carried.then(|| {
            let hint = self.scopes.get(&span.file).and_then(|s| s.import_hint(name, self.sm, None));
            format!(", {}", opt(hint))
        });
        self.names.insert_full(key, format!("{{{s}, {site}, {}, {}{}}}", opt(inside), opt(habit), import.unwrap_or_default())).0
    }

    fn layout(&mut self, l: &Layout, module: Option<usize>) -> String {
        let (i, new) = self.layouts.insert_full(Rc::as_ptr(l) as usize);
        if !new {
            return format!("&L{i}");
        }
        let names: Vec<String> = l.iter().map(|n| self.s(n)).collect();
        let kept: Vec<String> = (0..l.len()).map(|k| if l.kept(k) { "1" } else { "0" }.to_string()).collect();
        let n = l.len();
        let pad = |v: Vec<String>, z: &str| if v.is_empty() { z.to_string() } else { v.join(", ") };
        let _ = writeln!(self.decls, "Str *const LN{i}[] = {{{}}};", pad(names, "NULL"));
        let _ = writeln!(self.decls, "const uint8_t LK{i}[] = {{{}}};", pad(kept, "0"));
        let _ = writeln!(self.decls, "const Layout L{i} = {{{n}, LN{i}, LK{i}, {}}};", module.map_or(-1, |m| m as i64));
        format!("&L{i}")
    }

    fn name_array(&mut self, names: Vec<Rc<str>>) -> String {
        if names.is_empty() {
            return "NULL".into();
        }
        let (i, new) = self.name_arrays.insert_full(names.clone());
        if new {
            let syms: Vec<String> = names.iter().map(|n| self.s(n)).collect();
            let _ = writeln!(self.decls, "Str *const NA{i}[] = {{{}}};", syms.join(", "));
        }
        format!("NA{i}")
    }

    /// A function's descriptor, compiled later from the queue: `&FN<n>`.
    fn func(&mut self, d: &'a FuncDecl) -> String {
        let (i, new) = self.fns.insert_full(d as *const FuncDecl as usize);
        if new {
            // (The first to ask is where it is made: a `func` before any call of it.)
            let own = self.f.scopes.iter().rev().map(|s| matches!(s, Sc::Heap(_)));
            let made_in = own.chain(self.f.outer.iter().copied()).collect();
            self.queue.push((d, made_in));
        }
        format!("&FN{i}")
    }

    /// A jump label: `J<n>` (`L<n>` are layouts).
    fn label(&mut self) -> String {
        self.labels += 1;
        format!("J{}", self.labels)
    }

    // -- emitting ----------------------------------------------------------------------------------

    fn line(&mut self, text: impl AsRef<str>) {
        self.f.code.push_str("    ");
        self.f.code.push_str(text.as_ref());
        self.f.code.push('\n');
    }

    fn put_label(&mut self, l: &str) {
        let _ = writeln!(self.f.code, "{l}:;");
    }

    fn alloc(&mut self) -> usize {
        take(&mut self.f.sp, &mut self.f.max_t)
    }

    /// A new C variable for a place, `p[k]`: whoever takes one puts `Fun.np` back.
    fn new_p(&mut self) -> usize {
        take(&mut self.f.np, &mut self.f.max_p)
    }

    /// The innermost frame: what a by-name path starts from when no scope of C variables is open.
    fn env(&self) -> String {
        self.f.scopes.iter().rev().find_map(|s| match s {
            Sc::Heap(e) => Some(e.clone()),
            Sc::Reg { .. } => None,
        })
        .unwrap_or_else(|| self.f.root.clone())
    }

    /// Where the slot `index`, `hops` scopes up from the current one, is.
    fn place(&self, hops: u32, index: u32) -> At {
        let n = self.f.scopes.len();
        let h = hops as usize;
        if h < n {
            return match &self.f.scopes[n - 1 - h] {
                Sc::Heap(e) => At::Heap(e.clone()),
                Sc::Reg { base, args, held, .. } => {
                    let slot = match (index as usize).checked_sub(*args) {
                        Some(k) => format!("L[{}]", base + k),
                        None => format!("{}[{index}]", if self.f.args[index as usize] { "A" } else { "a" }),
                    };
                    match held[index as usize] {
                        Held::Number(kind) => At::Number { var: number_of(&slot, kind), kind, slot },
                        Held::Lent => At::Reg(lent::lent_var(&slot)),
                        _ => At::Reg(slot),
                    }
                }
            };
        }
        // (A function's scopes of C variables aren't there for those made in it, which use none of their names.)
        debug_assert!(self.f.outer.get(h - n).is_none_or(|&frame| frame), "a name used in a function is in a frame");
        let frames = self.f.outer.iter().take(h - n).filter(|&&frame| frame).count() + (h - n).saturating_sub(self.f.outer.len());
        At::Heap(self.f.root.clone() + &"->parent".repeat(frames))
    }

    /// The C place of a name's value, a `V`: that of a C number gets its value now.
    fn value_at(&mut self, hops: u32, index: u32) -> String {
        match self.place(hops, index) {
            At::Number { var, kind, slot } => {
                self.line(known::boxed(&slot, kind, &var));
                slot
            }
            at => at.lvalue(index),
        }
    }

    /// The C variable, an `Obj *`, for the object that the name in this slot always has: `o3` for `L[3]` and `b3`, `oa0` for
    /// an argument. Nothing else can get at it, so C need not read the name and the object again after each store.
    fn object_var(&self, hops: u32, index: u32) -> Option<String> {
        let at = self.f.scopes.len().checked_sub(1 + hops as usize)?;
        let Sc::Reg { base, args, objects, .. } = &self.f.scopes[at] else { return None };
        let k = index as usize;
        objects[k].then(|| if k < *args { format!("oa{k}") } else { format!("o{}", base + k - args) })
    }

    /// The name in this slot has a value now: so has its `object_var`.
    fn has_value(&mut self, hops: u32, index: u32) {
        if let Some(o) = self.object_var(hops, index) {
            let at = self.place(hops, index).lvalue(index);
            self.line(format!("{o} = {at}.o;"));
            self.f.objects.insert(o);
        }
    }

    /// The object at the C `V *` `of`, where `holder` has the value of `e`: a C `Obj *`.
    fn object_of(&mut self, e: &Expr, of: &str) -> String {
        if let ExprKind::Name(_, Loc::Slot { hops, index }) = &e.kind {
            if let Some(o) = self.object_var(*hops, *index).filter(|_| of[1..] == self.place(*hops, *index).lvalue(*index)) {
                if cfg!(debug_assertions) {
                    self.line(format!("v2_has_object({o}, {of});"));
                }
                return o;
            }
        }
        format!("({of})->o")
    }

    /// What a by-name operation (5.6, 5.9; the runtime's `v2_*_r`) starts from: the innermost
    /// frame and the scopes of C variables open here (`RegScopes`, or NULL), on frames made of
    /// which it finds and names their slots as the walker would.
    fn by_name(&mut self) -> String {
        let mut args = 0;
        let regs: Vec<(usize, String)> = self.f.scopes.iter().filter_map(|s| match s {
            Sc::Reg { base, layout, args: n, .. } => {
                args += n; // (only the first may have some)
                Some((*base, layout.clone()))
            }
            Sc::Heap(_) => None,
        })
        .collect();
        let env = self.env();
        if regs.is_empty() {
            return format!("{env}, NULL, L, NULL");
        }
        self.f.empties = true;
        let (k, new) = self.reg_tables.insert_full((args, regs));
        if new {
            let regs = &self.reg_tables[k].1;
            let ls: Vec<&str> = regs.iter().map(|(_, l)| l.as_str()).collect();
            let bs: Vec<String> = regs.iter().map(|(b, _)| b.to_string()).collect();
            let _ = writeln!(self.decls, "const Layout *const RSL{k}[] = {{{}}};", ls.join(", "));
            let _ = writeln!(self.decls, "const int RSB{k}[] = {{{}}};", bs.join(", "));
            let _ = writeln!(self.decls, "const RegScopes RS{k} = {{{}, RSL{k}, RSB{k}, {args}}};", regs.len());
        }
        format!("{env}, &RS{k}, L, {}", if args > 0 { "a" } else { "NULL" })
    }

    /// A declaration into the innermost scope.
    fn decl(&mut self, slot: u32, r: usize, konst: bool) {
        match self.place(0, slot) {
            At::Number { kind, .. } => self.decl_number(slot, &format!("t[{r}].{}", known::parts(kind).1)),
            at => {
                self.line(format!("v2_decl(&{}, &t[{r}], {});", at.lvalue(slot), konst as i32));
                self.has_value(0, slot);
            }
        }
    }

    /// The declaration of a name that is a C number, `v` its first value.
    fn decl_number(&mut self, slot: u32, v: &str) {
        let At::Number { var, slot, .. } = self.place(0, slot) else { unreachable!("a C number") };
        self.line(format!("{var} = {v};"));
        self.seen(&slot);
    }

    /// The slot `slot`, whose name's value is elsewhere, marked as declared.
    fn seen(&mut self, slot: &str) {
        if let Some(k) = slot.strip_prefix("L[") {
            let _ = write!(self.f.code, "{}{}{}", SEEN.0, k.trim_end_matches(']'), SEEN.1);
        }
    }

    /// The declaration of a name that starts as the C int `v`.
    fn decl_int(&mut self, slot: u32, v: &str) {
        match self.place(0, slot) {
            At::Number { .. } => self.decl_number(slot, v),
            at => self.line(format!("V2_SET({}, T_INT, i, {v});", at.lvalue(slot))),
        }
    }

    /// The scope of `b`, a body, opened: a frame at the next depth, or, when nothing in it makes a
    /// closure (`unseen_body`), its slots in `L`, empty; then `enter` it.
    fn open(&mut self, b: &Body) -> Sc {
        let layout = b.layout.as_ref().expect("a body with a scope");
        let lsym = self.layout(layout, None);
        if unseen_body(b) {
            let (base, n) = (self.f.nl, layout.len());
            self.empty(base..base + n);
            return Sc::Reg { base, n, layout: lsym, args: 0, held: self.lending(self.typed.body_slots(b), &b.stmts), objects: self.typed.body_objects(b) };
        }
        let d = self.f.depth;
        self.f.max_f = self.f.max_f.max(d + 1);
        let env = self.env();
        self.line(format!("F[{d}] = v2_frame({lsym}, {env});"));
        Sc::Heap(format!("F[{d}]"))
    }

    /// The slots `L[at]`, not declared yet.
    fn empty(&mut self, at: std::ops::Range<usize>) {
        for k in at {
            let _ = write!(self.f.code, "{}{k}{}", EMPTY.0, EMPTY.1);
        }
    }

    fn enter(&mut self, sc: Sc) {
        if let Sc::Reg { base, n, args, held, .. } = &sc {
            self.f.nl = base + n;
            self.f.max_l = self.f.max_l.max(self.f.nl);
            for (k, h) in held[*args..].iter().enumerate() {
                if let Held::Number(kind) = h {
                    self.f.numbers.insert(number_of(&format!("L[{}]", base + k), *kind));
                }
            }
        }
        self.f.scopes.push(sc);
        self.f.depth += 1;
    }

    /// The innermost scope closed: its frame left, or its slots let go of.
    fn close(&mut self) {
        let sc = self.f.scopes.pop().expect("an open scope");
        self.f.depth -= 1;
        let code = Self::leave_one(&sc, self.f.depth);
        self.f.code.push_str(&code);
        if let Sc::Reg { base, .. } = sc {
            self.f.nl = base;
        }
    }

    /// The code that leaves the scope at `depth`.
    fn leave_one(sc: &Sc, depth: usize) -> String {
        match sc {
            Sc::Heap(_) => format!("    if (F[{depth}]) {{ v2_leave(F[{depth}]); F[{depth}] = NULL; }}\n"),
            Sc::Reg { base, args, held, .. } => Self::holding(&held[*args..]).map(|(k, end)| format!("    v2_rel{end}(&L[{}]);\n", base + k)).collect(),
        }
    }

    /// The slots that may hold something to let go of, each with `Held::end`: those that are only lent it first, while what
    /// holds it is there.
    fn holding(held: &[Held]) -> impl Iterator<Item = (usize, &'static str)> + '_ {
        let all = |lent| held.iter().enumerate().filter(move |(_, h)| (**h == Held::Lent) == lent);
        all(true).chain(all(false)).filter_map(|(k, h)| Some((k, h.end()?)))
    }

    /// The code that leaves the open scopes from `depth` to `to`, innermost first.
    fn leave_code(&self, to: usize, depth: usize) -> String {
        (to..depth).rev().map(|d| Self::leave_one(&self.f.scopes[d + 1], d)).collect()
    }

    fn fail(&mut self) -> String {
        format!("goto {}", self.f.err)
    }

    /// `if (call) goto <handler>;`
    fn check(&mut self, call: String) {
        let err = self.f.err.clone();
        self.line(format!("if ({call}) goto {err};"));
    }

    fn leave_to(&mut self, depth: usize) {
        let code = self.leave_code(depth, self.f.depth);
        self.f.code.push_str(&code);
    }

    // -- the program -------------------------------------------------------------------------------

    fn program(&mut self, file: FileId, program: &'a [Stmt]) -> Vec<(String, String)> {
        // A carried program has the engine builtins too: the runtime answers them (23.6).
        self.builtin_c = built_builtins(self.carried).enumerate().map(|(n, def)| (def.name, n)).collect();
        let path = self.sm.file(file).path.clone();
        self.modules.insert(path.clone());
        self.module_defs.push(String::new());
        let mut main = self.module(0, file, program, true, &path);
        // Every function and module reached, compiled.
        loop {
            if let Some((d, made_in)) = self.queue.pop() {
                self.function(d, made_in);
            } else if let Some(k) = self.module_queue.pop() {
                let path = self.modules[k].clone();
                match self.parsed.get(&path) {
                    Some(Parsed::Ok { file, program }) => {
                        let code = self.module(k, *file, program, false, &path);
                        main.extend(code);
                    }
                    Some(Parsed::Failed(diags)) => {
                        let code = self.failed_module(k, &path, diags);
                        main.push(code);
                    }
                    None => unreachable!("a module that parsed or failed"),
                }
            } else {
                break;
            }
        }
        self.finish(main)
    }

    /// The module of `path` (6.4): its index, compiled later from the queue.
    fn module_of(&mut self, path: &Path) -> usize {
        let (k, new) = self.modules.insert_full(path.to_path_buf());
        if new {
            self.module_defs.push(String::new());
            self.module_queue.push(k);
        }
        k
    }

    /// A file's top level as `mod<k>`: for an import, its namespace into *ns (6.4).
    fn module(&mut self, k: usize, file: FileId, program: &'a [Stmt], entry: bool, path: &Path) -> Vec<String> {
        let layout = crate::syntax::resolve::module_layout(program);
        // (A frame that only answers questions about names.)
        self.scopes.insert(file, FileScope::new(program, crate::runtime::env::new_frame(&layout, None), entry));
        let fidx = self.file_of(file);
        // The module's layout lives as long as the tables: kept.
        let layout_sym = self.layout(&layout, Some(fidx));
        std::mem::forget(layout);
        let new_fun = || Fun { scopes: vec![Sc::Heap("E0".into())], root: "E0->parent".into(), err: "L_err".into(), ..Fun::default() };
        self.f = new_fun();
        self.hoist(program);
        let hoists = std::mem::take(&mut self.f).code;
        // The statements in pieces of about PIECE bytes of C, each a function of its own
        // (`mod<k>_<j>`, never inlined): a C compiler's time and memory grow faster than a
        // function's size. No jump crosses top-level statements.
        let mut chunks = Vec::new();
        let mut pieces = 0;
        self.f = new_fun();
        for (n, s) in program.iter().enumerate() {
            self.stmt(s);
            if self.f.code.len() < PIECE && n + 1 < program.len() {
                continue;
            }
            let body = std::mem::replace(&mut self.f, new_fun());
            let mut out = String::new();
            let _ = writeln!(self.decls, "int mod{k}_{pieces}(Frame *E0);");
            let _ = writeln!(out, "__attribute__((noinline)) int mod{k}_{pieces}(Frame *E0) {{");
            Self::close_function(&mut out, &body, &[]);
            chunks.push(out);
            pieces += 1;
        }
        let mut out = String::new();
        let _ = writeln!(out, "int mod{k}(V *ns) {{");
        let _ = writeln!(out, "    Frame *E0 = v2_frame({layout_sym}, v2_builtins);");
        // The runtime a program with blocks carries reads a file's top level (13.6's `v2`).
        if self.carried {
            let _ = writeln!(out, "    v2_carried_top(E0);");
        }
        out.push_str(&hoists);
        for j in 0..pieces {
            let _ = writeln!(out, "    if (mod{k}_{j}(E0)) goto L_err;");
        }
        let _ = writeln!(out, "    if (ns) {{ *ns = v2_namespace(E0); v2_leave(E0); }}");
        let _ = writeln!(out, "    return 0;");
        let _ = writeln!(out, "L_err:;");
        let _ = writeln!(out, "    if (ns) v2_leave(E0);");
        let _ = writeln!(out, "    return 1;\n}}\n");
        let shown = self.s(&crate::runtime::module::shown(path));
        let _ = writeln!(self.decls, "int mod{k}(V *ns);");
        self.module_defs[k] = format!("{{mod{k}, {shown}, 0}}");
        chunks.push(out);
        chunks
    }

    /// A file that didn't parse: its ImportError, as a run makes it (6.4), made once.
    fn failed_module(&mut self, k: usize, path: &Path, diags: &[crate::runtime::module::ModuleDiag]) -> String {
        let spec = self.module_specs.get(&k).cloned().unwrap_or_default();
        let d = &diags[0];
        let msg = format!("cannot import '{}': {}:{}:{}: SyntaxError: {}", shown_path(&spec), d.display, d.line, d.col, d.message);
        let mut out = String::new();
        let _ = writeln!(out, "int mod{k}(V *ns) {{\n    (void)ns;");
        let _ = writeln!(out, "    List *l = v2_list_new({});", diags.len());
        for d in diags {
            let _ = writeln!(out, "    {{ Dict *d = v2_dict_new();");
            let _ = writeln!(out, "      v2_dict_set(d, v2_str_cstr(\"file\"), v2_str(v2_str_new({}, {})));", c_string(d.display.as_bytes()), d.display.len());
            let _ = writeln!(out, "      v2_dict_set(d, v2_str_cstr(\"line\"), v2_int({}));", d.line);
            let _ = writeln!(out, "      v2_dict_set(d, v2_str_cstr(\"col\"), v2_int({}));", d.col);
            let _ = writeln!(out, "      v2_dict_set(d, v2_str_cstr(\"message\"), v2_str(v2_str_new({}, {})));", c_string(d.message.as_bytes()), d.message.len());
            let _ = writeln!(out, "      v2_list_push(l, v2_obj(T_DICT, d)); }}");
        }
        let _ = writeln!(out, "    Err *e = v2_error_new(v2_str_cstr(\"ImportError\"), v2_str_new({}, {}), v2_obj(T_LIST, l));", c_string(msg.as_bytes()), msg.len());
        if !d.excerpt.is_empty() {
            let detail = format!("  in {}:\n{}", d.display, d.excerpt);
            let _ = writeln!(out, "    e->detail = v2_str_new({}, {});", c_string(detail.as_bytes()), detail.len());
        }
        if let Some(h) = &d.hint {
            let _ = writeln!(out, "    e->hint = v2_str_new({}, {});", c_string(h.as_bytes()), h.len());
        }
        let _ = writeln!(out, "    v2_set_error(e);\n    return 1;\n}}\n");
        let shown = self.s(&crate::runtime::module::shown(path));
        let _ = writeln!(self.decls, "int mod{k}(V *ns);");
        self.module_defs[k] = format!("{{mod{k}, {shown}, 1}}");
        out
    }

    fn locals(out: &mut String, f: &Fun) {
        if f.pks > 0 {
            let _ = writeln!(out, "    int pk[{}];", f.pks);
        }
        let _ = writeln!(out, "    V rv = V2_NULLV; (void)rv;");
        for (ty, first) in [("int64_t", 'i'), ("double", 'f')] {
            let of: Vec<String> = f.numbers.iter().filter(|n| n.starts_with(first)).map(|n| format!("{n} = 0")).collect();
            if !of.is_empty() {
                let _ = writeln!(out, "    {ty} {};", of.join(", "));
            }
        }
        for v in &f.lent {
            let _ = writeln!(out, "    V {v} = V2_NULLV;");
        }
        for v in &f.objects {
            let _ = writeln!(out, "    Obj *{v} = NULL;");
        }
        let _ = writeln!(out, "    enum {{ NT = {}, NF = {}, NL = {} }};", f.max_t.max(1), f.max_f, f.max_l.max(1));
        // A scope's slots that are C variables (23.2), and the temporaries. Many (a call with hundreds of
        // arguments) go on the heap: on the stack they would make each call of a recursion big, and the
        // stack guard trip far below 5.9's depth.
        for (many, p, n) in [(f.max_l, "L", "NL"), (f.max_t, "t", "NT")] {
            let _ = if many > BIG_TEMPS {
                writeln!(out, "    V *{p} = v2_alloc({n} * sizeof(V));\n    memset({p}, 0, {n} * sizeof(V));")
            } else {
                writeln!(out, "    V {p}[{n}];\n    memset({p}, 0, sizeof {p});")
            };
        }
        let _ = writeln!(out, "    Frame *F[NF + 1];\n    memset(F, 0, sizeof F);");
        for (n, arrays) in [(f.max_iters, "Iter it[#]"), (f.max_ranges, "int64_t ri[#], re[#]"), (f.max_q, "int64_t q[#]"), (f.max_p, "V *p[#]"), (f.max_x, "double x[#]"), (f.methods, "const Method *M[#]")] {
            if n > 0 {
                let _ = writeln!(out, "    {};", arrays.replace('#', &n.to_string()));
            }
        }
        let _ = writeln!(out, "    (void)t; (void)F; (void)L;");
    }

    /// What follows a C function's head: its locals, its code, and the two ways out of it: at the end
    /// or a `return`, where only the function's own names (`own`: how each is kept) still hold something,
    /// and with an error, where anything may.
    fn close_function(out: &mut String, f: &Fun, own: &[Held]) {
        Self::locals(out, f);
        // (A slot that nothing tells from a declared one needs no T_EMPTY.)
        let needless = |l: &&str| !f.empties && l.starts_with(EMPTY.0) && (l.ends_with(EMPTY.1) || l.ends_with(SEEN.1));
        f.code.split_inclusive('\n').filter(|l| !needless(l)).for_each(|l| out.push_str(l));
        let end = |out: &mut String, r| {
            for (n, p) in [(f.max_t, "t"), (f.max_l, "L")] {
                if n > BIG_TEMPS {
                    let _ = writeln!(out, "    free({p});");
                }
            }
            let _ = writeln!(out, "    return {r};");
        };
        let _ = writeln!(out, "L_ret:;");
        if cfg!(debug_assertions) {
            let _ = writeln!(out, "    v2_ended(F, NF, t, NT, L + {0}, NL - {0});", own.len());
        }
        for (k, end) in Self::holding(own) {
            let _ = writeln!(out, "    v2_dec{end}(L[{k}]);");
        }
        end(out, 0);
        let _ = writeln!(out, "L_err:;");
        let _ = writeln!(out, "    for (int k = NF - 1; k >= 0; k--) if (F[k]) v2_leave(F[k]);");
        let _ = writeln!(out, "    for (int k = 0; k < NT; k++) v2_rel(&t[k]);");
        if f.max_l > 0 {
            let _ = writeln!(out, "    for (int k = 0; k < NL; k++) v2_rel(&L[k]);");
        }
        end(out, 1);
        let _ = writeln!(out, "}}\n");
    }

    fn function(&mut self, d: &'a FuncDecl, outer: Rc<[bool]>) {
        let i = self.fns.get_index_of(&(d as *const FuncDecl as usize)).expect("a function some code asked for");
        let file = d.span.file;
        self.file_of(file);
        let name = match &d.name {
            Some(n) => n.text.to_string(),
            None => format!("func@{}:{}", self.sm.file(file).display, d.span.line),
        };
        let name_sym = self.s(&name);
        let layout = self.layout(&d.layout, None);
        // The body: with its locals C variables when no closure can see them (23.2), entered with
        // its arguments, else in the call frame the binder made.
        let sealed = sealed(d);
        let args = d.params.len() + usize::from(d.rest.is_some());
        let own = d.layout.len() - args;
        let mut held = self.typed.function_slots(d);
        if let (true, FuncBody::Block(b)) = (sealed, &d.body) {
            held = self.lending(held, &b.stmts);
        }
        debug_assert!(d.params.iter().map(|(p, _)| p).chain(&d.rest).map(|p| p.slot).eq(0..args as u32), "a function's arguments are its first names");
        if sealed {
            let looped = matches!(&d.body, FuncBody::Block(b) if looped(&b.stmts));
            let number = |k: usize| matches!(held[k], Held::Number(_));
            let mine = (0..args).map(|k| number(k) || looped && self.typed.keeps(d, k)).collect();
            self.f = Fun { root: "P".into(), outer: outer.clone(), args: mine, err: "L_err".into(), ..Fun::default() };
            for entry in self.typed.fx_entry(d) {
                self.line(entry);
            }
            if self.f.args.contains(&true) {
                self.line(format!("V A[{args}];"));
            }
            for (k, (p, _)) in d.params.iter().enumerate() {
                self.sure_kinds(self.typed.name_kinds(p), infer::ALL, p.span, &format!("a[{k}]"));
            }
            for k in 0..args {
                if let Held::Number(kind) = held[k] {
                    let (var, field) = (number_of(&format!("A[{k}]"), kind), known::parts(kind).1);
                    self.line(format!("{} {var} = a[{k}].{field};", if kind == infer::FLOAT { "double" } else { "int64_t" }));
                } else if self.f.args[k] {
                    self.line(format!("v2_put(&A[{k}], a[{k}]);"));
                }
            }
            self.empty(0..own);
            self.enter(Sc::Reg { base: 0, n: own, layout: layout.clone(), args, held: held.clone(), objects: self.typed.function_objects(d) });
            (0..args as u32).for_each(|k| self.has_value(0, k));
            self.f.depth = 0;
        } else {
            self.f = Fun { scopes: vec![Sc::Heap("E0".into())], root: "E0->parent".into(), outer: outer.clone(), err: "L_err".into(), ..Fun::default() };
        }
        match &d.body {
            FuncBody::Expr(e) => {
                self.put(e, "*ret");
                self.line("goto L_ret;");
            }
            FuncBody::Block(b) => {
                self.stmts(b);
                self.line("*ret = V2_NULLV;");
                self.line("goto L_ret;");
            }
        }
        let body = std::mem::take(&mut self.f);
        self.frames.insert(d as *const FuncDecl as usize, frame_bytes(&body));
        let mut out = String::new();
        if sealed {
            // The binder's way in (defaults, named arguments, `...rest`): they are its frame's.
            let _ = writeln!(out, "int fb{i}(Frame *E0, V *ret) {{\n    return fx{i}(E0->parent, E0->s, ret);\n}}\n");
            let _ = writeln!(out, "int fx{i}(Frame *P, V *restrict a, V *restrict ret) {{");
        } else {
            let _ = writeln!(out, "int fb{i}(Frame *E0, V *ret) {{");
        }
        Self::close_function(&mut out, &body, if sealed { &held[args..] } else { &[] });
        // The defaults, each evaluated in the call frame.
        let has_defaults = d.params.iter().any(|(_, def)| def.is_some());
        if has_defaults {
            self.f = Fun { scopes: vec![Sc::Heap("E0".into())], root: "E0->parent".into(), outer, err: "L_err".into(), ..Fun::default() };
            self.line("switch (i) {");
            for (k, (_, def)) in d.params.iter().enumerate() {
                if let Some(e) = def {
                    self.line(format!("case {k}: {{"));
                    let r = self.expr(e);
                    self.line(format!("v2_put(out, t[{r}]); t[{r}].t = T_NULL;"));
                    self.line("goto L_ret;");
                    self.line("}");
                    self.f.sp = 0;
                }
            }
            self.line("}");
            self.line("v2_put(out, V2_NULLV);");
            let body = std::mem::take(&mut self.f);
            let _ = writeln!(out, "int fd{i}(int i, Frame *E0, V *out) {{");
            Self::close_function(&mut out, &body, &[]);
        }
        self.bodies.push(out);
        // The descriptor.
        let pnames: Vec<String> = d.params.iter().map(|(n, _)| self.s(&n.text)).collect();
        let hasdef: Vec<String> = d.params.iter().map(|(_, def)| match def {
            Some(e) if super::carried::literal(e).is_some() => "2",
            Some(_) => "1",
            None => "0",
        }.to_string()).collect();
        let np = d.params.len();
        let arr = |v: Vec<String>, z: &str| if v.is_empty() { z.to_string() } else { v.join(", ") };
        let _ = writeln!(self.decls, "int fb{i}(Frame *E0, V *ret);");
        if sealed {
            let _ = writeln!(self.decls, "int fx{i}(Frame *P, V *restrict a, V *restrict ret);");
        }
        if has_defaults {
            let _ = writeln!(self.decls, "int fd{i}(int i, Frame *E0, V *out);");
        }
        let _ = writeln!(self.decls, "Str *const PN{i}[] = {{{}}};", arr(pnames, "NULL"));
        let _ = writeln!(self.decls, "const uint8_t HD{i}[] = {{{}}};", arr(hasdef, "0"));
        let rest = d.rest.as_ref().map_or("NULL".into(), |r| self.s(&r.text));
        let dflt = if has_defaults { format!("fd{i}") } else { "NULL".into() };
        let direct = if sealed { format!("fx{i}") } else { "NULL".into() };
        let keeps = (0..args).all(|k| self.typed.keeps(d, k)) as i32;
        let _ = writeln!(self.decls, "const V2Fn FN{i} = {{{name_sym}, {np}, PN{i}, HD{i}, {rest}, {layout}, fb{i}, {dflt}, {direct}, {keeps}}};");
    }

    /// The program's C files (23.2): `prog.h`, every declaration they share; `tables.c`, the
    /// tables, `PROGRAM` and `main`; `typed.c`, the typed code; and the functions in files of
    /// about the same size, one per core (`split`), compiled at once. A small program is one file.
    fn finish(&mut self, main: Vec<String>) -> Vec<(String, String)> {
        let mut out = String::new();
        out.push_str("/* Generated by v2 build (INTERNALS ch. 23). */\n#include \"prog.h\"\n\n");
        if self.nkeys > 0 {
            let _ = writeln!(self.decls, "uint32_t KA[{}] = {{0}};", self.nkeys);
        }

        // The builtins and the methods, from the interpreter's own tables.
        let (mut tables, mut protos) = (String::new(), String::new());
        let (mut bnames, mut bentries) = (Vec::new(), Vec::new());
        for def in built_builtins(self.carried) {
            bentries.push(self.row(&format!("b_{}", def.name), "", def.name, def.params, &mut tables, &mut protos));
            bnames.push(self.s(def.name));
        }
        let mut methods = Vec::new();
        for (k, (ty, table)) in [("str", STR_METHODS), ("bytes", BYTES_METHODS), ("list", LIST_METHODS), ("dict", DICT_METHODS)].into_iter().enumerate() {
            let rows: Vec<String> = table.iter().map(|m| self.row(&format!("m_{ty}_{}", m.name), "V *self, ", m.name, m.params, &mut tables, &mut protos)).collect();
            let _ = writeln!(tables, "static const Method MT{k}[] = {{{}}};", rows.join(", "));
            methods.push(format!("{{{}, MT{k}}}", rows.len()));
        }
        // Files.
        let mut finfos = Vec::new();
        let mut file_tables = String::new();
        for (k, id) in self.files.clone().iter().enumerate() {
            let display = self.s(&self.sm.file(*id).display.clone());
            let tops: Vec<(Rc<str>, u32, &'static str)> = self.scopes.get(id).map(FileScope::top_names).unwrap_or_default();
            let entries: Vec<String> = tops.iter().map(|(n, line, how)| format!("{{{}, {line}, \"{how}\"}}", self.s(n))).collect();
            let _ = writeln!(file_tables, "static const Top TOP{k}[] = {{{}}};", if entries.is_empty() { "{0}".into() } else { entries.join(", ") });
            let rel = if self.absolute_dirs {
                // As the run's script_dir() gives it.
                let path = &self.sm.file(*id).path;
                path.parent().unwrap_or(path).to_string_lossy().into_owned()
            } else {
                relative_dir(&self.sm.file(self.files[0]).path, &self.sm.file(*id).path)
            };
            let dir = self.s(&rel);
            finfos.push(format!("{{{display}, {dir}, {}, TOP{k}}}", entries.len()));
        }
        let mut header = format!("/* Generated by v2 build (INTERNALS ch. 23). */\n#include \"v2rt.h\"\n\nextern Str S[];\n{protos}");
        // Each definition's declaration: what comes before its ` = `.
        for line in self.decls.lines() {
            match line.split_once(" = ") {
                Some((lhs, _)) => {
                    let _ = writeln!(header, "extern {lhs};");
                }
                None => {
                    let _ = writeln!(header, "{line}");
                }
            }
        }
        let frames = std::mem::take(&mut self.frames);
        let typed = std::mem::take(&mut self.typed);
        let typed_c = typed.c(&mut |d| self.func(d), &|k| frames.get(&k).copied().unwrap_or(1 << 16));
        header.push_str(&typed.protos());
        out.push_str("Str S[] = {\n");
        for t in &self.strs {
            let _ = writeln!(out, "    V2_STR_LIT({}),", c_string(t.as_bytes()));
        }
        out.push_str("};\n");
        out.push_str(&self.decls);
        out.push_str(&tables);
        let _ = writeln!(out, "static const Builtin BUILTINS_[] = {{{}}};", bentries.join(",\n    "));
        let _ = writeln!(out, "static Str *const BN[] = {{{}}};", bnames.join(", "));
        let ones = vec!["1"; bnames.len()].join(", ");
        let _ = writeln!(out, "static const uint8_t BK[] = {{{ones}}};");
        let _ = writeln!(out, "static const Layout BL = {{{}, BN, BK, -1}};", bnames.len());
        out.push_str(&file_tables);
        // The functions' bodies need the tables above them.
        let _ = writeln!(out, "static const FileInfo FILES[] = {{{}}};", finfos.join(", "));
        let rows = |rows: Vec<&String>, none: &str| if rows.is_empty() { none.to_string() } else { rows.into_iter().map(|r| &r[..]).collect::<Vec<_>>().join(",\n    ") };
        let sites: Vec<String> = self.sites.values().enumerate().map(|(i, s)| match self.nulls.get(&i) {
            Some((ha, hb)) => format!("{{{s}, {ha}, {hb}}}"),
            None => format!("{{{s}}}"),
        }).collect();
        let _ = writeln!(out, "static const Site SITES[] = {{{}}};", rows(sites.iter().collect(), "{0}"));
        let _ = writeln!(out, "static const NameSite NAMES[] = {{{}}};", rows(self.names.values().collect(), "{0}"));
        let hints: Vec<String> = self.hints.iter().map(|t| c_string(t.as_bytes())).collect();
        let _ = writeln!(out, "static const char *const HINTS[] = {{{}}};", rows(hints.iter().collect(), "NULL"));
        let _ = writeln!(out, "static const ModuleDef MODULES[] = {{{}}};", self.module_defs.join(", "));
        let _ = writeln!(
            out,
            "static const Program PROGRAM = {{{}, S, {}, FILES, SITES, NAMES, HINTS, {}, BUILTINS_, &BL, {{{}, {}, {{0}}, {}, {}}}, {}, MODULES, {}}};",
            self.strs.len(),
            self.files.len(),
            bnames.len(),
            methods[0],
            methods[1],
            methods[2],
            methods[3],
            self.module_defs.len(),
            self.max_calls
        );
        if self.carried {
            // What the runtime's entry (`v2_carried`, host.c) runs, and each file's id in the
            // runtime's own source map (23.6).
            let ids: Vec<String> = self.files.iter().map(|id| id.0.to_string()).collect();
            let _ = writeln!(out, "const Program *const v2_program = &PROGRAM;\nconst uint32_t v2_file_ids[] = {{{}}};\nconst int v2_nsites = {};", ids.join(", "), self.sites.len());
        } else {
            out.push_str("int main(int argc, char **argv) { return v2_main(argc, argv, &PROGRAM); }\n");
        }
        let mut chunks = std::mem::take(&mut self.bodies);
        chunks.extend(main);
        let mut files = vec![("prog.h".to_string(), header), ("tables.c".to_string(), out)];
        if !typed_c.is_empty() {
            files.push(("typed.c".to_string(), format!("#include \"prog.h\"\n{typed_c}")));
        }
        for (k, part) in split(chunks).into_iter().enumerate() {
            files.push((format!("p{k}.c"), format!("#include \"prog.h\"\n{part}")));
        }
        let total: usize = files.iter().map(|(_, c)| c.len()).sum();
        if total < SPLIT {
            // One file: the header's text first, as `prog.h` would bring it.
            let mut one = String::new();
            for (name, c) in &files {
                one.push_str(if name == "prog.h" { c } else { c.strip_prefix("#include \"prog.h\"\n").unwrap_or(c) });
            }
            let one = one.replacen("/* Generated by v2 build (INTERNALS ch. 23). */\n#include \"prog.h\"\n", "", 1);
            return vec![("prog.c".to_string(), one)];
        }
        files
    }

    fn params(&mut self, sym: &str, specs: &[crate::runtime::call::ParamSpec], tables: &mut String) -> String {
        if specs.is_empty() {
            return "NULL".into();
        }
        let mut items = Vec::new();
        for p in specs {
            let name = self.s(p.name);
            let def = match p.default.map(|d| d()) {
                Some(Value::Bool(b)) => format!("{{.t = T_BOOL, .i = {}}}", b as i32),
                Some(Value::Int(n)) => format!("{{.t = T_INT, .i = {n}}}"),
                Some(Value::Str(s)) => format!("{{.t = T_STR, .o = (Obj *){}}}", self.s(&s)),
                _ => "{.t = T_NULL}".to_string(),
            };
            items.push(format!("{{{name}, {def}, {}, {}}}", p.default.is_some() as i32, p.rest as i32));
        }
        let _ = writeln!(tables, "static const Param {sym}[] = {{{}}};", items.join(", "));
        sym.to_string()
    }

    /// The C function `v2<sym>` of a builtin or a method (which takes `own` first): its row in a table, its
    /// parameters into `tables` and its prototype into `protos`.
    fn row(&mut self, sym: &str, own: &str, name: &str, specs: &[crate::runtime::call::ParamSpec], tables: &mut String, protos: &mut String) -> String {
        let params = self.params(&format!("P{sym}"), specs, tables);
        let _ = writeln!(protos, "int v2{sym}({own}V *a, int site, V *out);");
        // Without its function where no source has the name: nothing can call it, and the link leaves it out.
        let named = self.files.iter().any(|f| self.sm.file(*f).text.contains(name));
        let func = if named { format!("v2{sym}") } else { "NULL".into() };
        format!("{{{}, {}, {params}, {func}, {}}}", self.s(name), specs.len(), specs.iter().any(|p| p.rest) as i32)
    }

    // -- statements --------------------------------------------------------------------------------

    fn hoist(&mut self, stmts: &'a [Stmt]) {
        for s in stmts {
            if let StmtKind::Func(d) = &s.kind {
                let slot = d.name.as_ref().expect("a func statement has a name").slot;
                let fsym = self.func(d);
                let (env, to) = (self.env(), self.place(0, slot).lvalue(slot));
                self.line(format!("v2_hoist({env}, &{to}, {fsym});"));
            }
        }
    }

    /// A body in a scope of its own when it has a layout (5.6).
    fn body(&mut self, b: &'a Body) {
        if b.layout.is_none() {
            return self.stmts(b);
        }
        let sc = self.open(b);
        self.enter(sc);
        self.stmts(b);
        self.close();
    }

    /// The statements of a body whose scope is open, its functions first (5.6).
    fn stmts(&mut self, b: &'a Body) {
        self.hoist(&b.stmts);
        b.stmts.iter().for_each(|s| self.stmt(s));
    }

    fn stmt(&mut self, s: &'a Stmt) {
        let base = self.f.sp;
        let used = (self.f.nq, self.f.np, self.f.nx);
        match &s.kind {
            StmtKind::Expr(e) => {
                if !self.push_statement(e) {
                    let r = self.expr(e);
                    self.let_go(e, &format!("t[{r}]"));
                }
            }
            StmtKind::Let(name, Some(e)) | StmtKind::Const(name, e) if self.lend_name(name.slot, e) => {}
            StmtKind::Let(name, value) => match (self.place(0, name.slot), value) {
                (At::Number { kind, .. }, Some(e)) => {
                    let v = self.num(e, kind);
                    self.decl_number(name.slot, &v);
                }
                (at, Some(e)) => {
                    let to = at.lvalue(name.slot);
                    self.fill(e, &to, "", |g, r| g.line(format!("v2_decl(&{to}, &t[{r}], 0);")));
                    self.has_value(0, name.slot);
                }
                (at, None) => self.line(format!("V2_SET({}, T_NULL, i, 0);", at.lvalue(name.slot))),
            },
            StmtKind::Const(name, e) => match self.place(0, name.slot) {
                At::Number { kind, .. } => {
                    let v = self.num(e, kind);
                    self.decl_number(name.slot, &v);
                }
                _ => {
                    let r = self.expr(e);
                    self.decl(name.slot, r, true);
                }
            },
            StmtKind::Assign { target, op, value } => {
                self.assign(target, *op, value);
                if let Target::Name(_, Loc::Slot { hops, index }) = target {
                    self.has_value(*hops, *index);
                }
            }
            StmtKind::If { arms, else_ } => {
                let end = self.label();
                for (cond, body) in arms {
                    let next = self.label();
                    self.branch(cond, false, &next);
                    self.f.sp = base;
                    self.body(body);
                    self.line(format!("goto {end};"));
                    self.put_label(&next);
                }
                if let Some(b) = else_ {
                    self.body(b);
                }
                self.put_label(&end);
            }
            StmtKind::While { cond, body } => {
                let (top, brk) = (self.label(), self.label());
                self.typed_loop(s, &brk, "0", "0");
                self.put_label(&top);
                self.branch(cond, false, &brk);
                self.f.sp = base;
                self.f.loops.push(LoopCtx { brk: brk.clone(), cont: top.clone(), depth: self.f.depth, temps: base, fins: self.f.fins.len(), tries: self.f.tries });
                self.body(body);
                self.f.loops.pop();
                self.line(format!("goto {top};"));
                self.put_label(&brk);
            }
            StmtKind::For { first, second, iter, body } => self.for_loop(s, first, second.as_ref(), iter, body),
            StmtKind::Break | StmtKind::Continue => {
                let brk = matches!(s.kind, StmtKind::Break);
                let lp = self.f.loops.last().expect("break inside a loop (4.5)");
                let (target, depth, temps, fins) = (if brk { lp.brk.clone() } else { lp.cont.clone() }, lp.depth, lp.temps, lp.fins);
                if self.f.tries > lp.tries {
                    self.stop_point();
                }
                self.cross(fins, depth, format!("{}goto {target};", let_go(temps..base)));
            }
            StmtKind::Return(value) => {
                let plain = self.f.fins.is_empty();
                match value {
                    Some(e) if plain => self.put(e, "*ret"),
                    None if plain => self.line("*ret = V2_NULLV;"),
                    value => {
                        self.f.fins.iter_mut().for_each(|f| f.returns = true);
                        let null = value.is_none().then(|| "V2_NULLV".into());
                        let v = null.unwrap_or_else(|| format!("t[{}]", self.expr(value.as_ref().expect("a value"))));
                        self.line(format!("rv = {v};"));
                        if value.is_some() {
                            self.line(format!("{v}.t = T_NULL;"));
                        }
                    }
                }
                if self.f.tries > 0 {
                    self.stop_point();
                }
                // With what the loops around it hold.
                let last = format!("{}goto L_ret;", let_go(0..base));
                self.cross(0, 0, if plain { last } else { format!("*ret = rv; rv.t = T_NULL;\n{last}") });
            }
            StmtKind::Throw(e) => {
                let r = self.expr(e);
                let site = self.site(s.span);
                let fail = self.fail();
                self.line(format!("v2_throw(&t[{r}], {site}); {fail};"));
            }
            StmtKind::Try { body, catch, finally } => self.try_stmt(body, catch.as_ref(), finally.as_ref()),
            StmtKind::Func(_) => {}
            StmtKind::Import { path, alias } => {
                let site = self.site(s.span);
                match self.outcomes.get(&(s.span.file.0, s.span.lo)).expect("every import's outcome") {
                    Found::Error(msg, hint) => {
                        let hint = hint.as_ref().map_or("NULL".to_string(), |h| c_string(h.as_bytes()));
                        let fail = self.fail();
                        self.line(format!("v2_fail_hint(\"ImportError\", {hint}, \"%s\", {}); v2_raise({site}); {fail};", c_string(msg.as_bytes())));
                    }
                    found @ (Found::Module(p) | Found::Failed(p)) => {
                        let k = self.module_of(p);
                        if matches!(found, Found::Failed(_)) {
                            self.module_specs.entry(k).or_insert_with(|| path.to_string());
                        }
                        let r = self.alloc();
                        self.check(format!("v2_import({k}, {site}, &t[{r}])"));
                        self.decl(alias.slot, r, false);
                    }
                }
            }
            StmtKind::Block(b) => {
                let r = self.alloc();
                self.block(b, false, r);
                self.line(format!("v2_rel(&t[{r}]);"));
            }
            // What it binds comes from the runtime the program carries, declared as the run's
            // import declares it: by name, constants, in the scope's frame (13.4, 23.6).
            // `extern` and `lang` too: the runtime binds the functions (16.1) or declares the
            // language (17.2), its values literals (23.1).
            StmtKind::EngineImport(_) | StmtKind::Extern(_) | StmtKind::Lang { .. } => {
                let lo = match &s.kind {
                    StmtKind::EngineImport(imp) => imp.span,
                    _ => s.span,
                };
                let names = crate::syntax::check::declarations(s);
                let base = self.f.sp;
                for _ in &names {
                    self.alloc();
                }
                let site = self.site(lo);
                self.check(format!("v2_engine_import({}, {}, {site}, {}, &t[{base}])", lo.file.0, lo.lo, names.len()));
                if !names.is_empty() {
                    let Some(Sc::Heap(f)) = self.f.scopes.last().cloned() else { unreachable!("a scope with an import or extern is a frame (the resolver's holders)") };
                    for (k, (name, _)) in names.iter().enumerate() {
                        let n = self.s(name);
                        self.line(format!("v2_decl_named({f}, {n}, &t[{}]);", base + k));
                    }
                }
            }
        }
        self.f.sp = base;
        (self.f.nq, self.f.np, self.f.nx) = used;
    }

    /// A `break`, `continue` or `return` (5.8): through each `finally` from `from` on, innermost
    /// first, each going on to the next, then to `depth`'s frames and `last`.
    fn cross(&mut self, from: usize, depth: usize, last: String) {
        let crossed: Vec<usize> = (from..self.f.fins.len()).rev().collect();
        let Some(&first) = crossed.first() else {
            self.leave_to(depth);
            for l in last.lines() {
                self.line(l.trim());
            }
            return;
        };
        // Each crossed finally's stub: its frames left, then the next one's, or the target.
        let ids: Vec<usize> = crossed.iter().map(|&k| self.f.fins[k].stubs.len() + 2).collect();
        for (n, &k) in crossed.iter().enumerate() {
            let here = self.f.fins[k].depth;
            let mut code = String::new();
            let (to_depth, then) = match crossed.get(n + 1) {
                Some(&j) => {
                    let next = &self.f.fins[j];
                    (next.depth, format!("for (int k = {}; k < NT; k++) v2_rel(&t[k]);\n    pk[{}] = {}; goto {};", next.pending + 1, next.pk, ids[n + 1], next.label))
                }
                None => (depth, last.clone()),
            };
            code.push_str(&self.leave_code(to_depth, here));
            for l in then.lines() {
                let _ = writeln!(code, "    {}", l.trim());
            }
            self.f.fins[k].stubs.push(code);
        }
        let fc = &self.f.fins[first];
        let (fd, pending, pk, label) = (fc.depth, fc.pending, fc.pk, fc.label.clone());
        self.leave_to(fd);
        self.line(format!("for (int k = {}; k < NT; k++) v2_rel(&t[k]);", pending + 1));
        self.line(format!("pk[{pk}] = {}; goto {label};", ids[0]));
    }

    /// After an interrupt a program with blocks goes no further than a try's body or catch, however
    /// it leaves them (6.5's stops, `exec_try`'s): the runtime it carries ends it there, as the
    /// run's interpreter stops.
    fn stop_point(&mut self) {
        if self.carried {
            self.line("V2_STOP_POINT();");
        }
    }

    fn try_stmt(&mut self, body: &'a Body, catch: Option<&'a (Option<Name>, Body)>, finally: Option<&'a Body>) {
        let tb = self.f.sp;
        let fb = self.f.depth;
        let lb = self.f.nl;
        let outer = self.f.err.clone();
        let (handler, pending, fin, end) = (self.label(), self.label(), self.label(), self.label());
        // With a finally: its pending error's temporary, and its context while body and catch run.
        let mut pk = 0;
        if finally.is_some() {
            let p = self.alloc();
            pk = self.f.pks;
            self.f.pks += 1;
            self.f.fins.push(FinCtx { label: fin.clone(), pk, depth: fb, pending: p, stubs: Vec::new(), returns: false });
        }
        // An error leaving the catch, when no finally takes it: past the stop too.
        let cerr = (self.carried && catch.is_some() && finally.is_none()).then(|| self.label());
        let after = |g: &mut Self| {
            g.stop_point();
            if finally.is_some() {
                g.line(format!("pk[{pk}] = 0; goto {fin};"));
            } else {
                g.line(format!("goto {end};"));
            }
        };
        self.f.err = handler.clone();
        self.f.tries += 1;
        self.body(body);
        after(self);
        // An error in the body: its frames and temporaries go, then the catch.
        self.put_label(&handler);
        self.stop_point();
        self.line(format!("for (int k = NF - 1; k >= {fb}; k--) if (F[k]) {{ v2_leave(F[k]); F[k] = NULL; }}"));
        self.line(format!("for (int k = {lb}; k < NL; k++) v2_rel(&L[k]);"));
        self.line(format!("for (int k = {tb}; k < NT; k++) v2_rel(&t[k]);"));
        if let Some((name, cbody)) = catch {
            self.f.err = if finally.is_some() { pending.clone() } else { cerr.clone().unwrap_or_else(|| outer.clone()) };
            let sc = self.open(cbody);
            self.enter(sc);
            let r = self.alloc();
            self.line(format!("V2_SET(t[{r}], T_ERROR, o, &v2_err->h); v2_err = NULL;"));
            match name {
                Some(n) => self.decl(n.slot, r, false),
                None => self.line(format!("v2_rel(&t[{r}]);")),
            }
            self.f.sp = r;
            self.stmts(cbody);
            self.close();
            after(self);
            if let Some(l) = &cerr {
                self.put_label(l);
                self.stop_point();
                self.line(format!("goto {outer};"));
            }
        }
        self.f.tries -= 1;
        self.f.err = outer.clone();
        let Some(fbody) = finally else {
            if catch.is_none() {
                self.line(format!("goto {outer};"));
            }
            self.put_label(&end);
            self.put_label(&pending);
            self.put_label(&fin);
            self.f.sp = tb;
            return;
        };
        let fc = self.f.fins.pop().expect("this try's finally");
        // An error on its way out (from the body without a catch, or from the catch).
        self.put_label(&pending);
        self.line(format!("for (int k = NF - 1; k >= {fb}; k--) if (F[k]) {{ v2_leave(F[k]); F[k] = NULL; }}"));
        self.line(format!("for (int k = {lb}; k < NL; k++) v2_rel(&L[k]);"));
        self.line(format!("for (int k = {tb}; k < NT; k++) v2_rel(&t[k]);"));
        self.line(format!("t[{}] = v2_obj(T_ERROR, v2_err); v2_err = NULL; pk[{pk}] = 1;", fc.pending));
        // The finally, once; then on as it was reached (5.8).
        self.put_label(&fin);
        self.stop_point();
        self.f.sp = fc.pending + 1;
        if fc.returns {
            self.line(format!("if (pk[{pk}] > 1) {{ t[{p}] = rv; rv.t = T_NULL; }}", p = fc.pending));
        }
        self.body(fbody);
        self.line(format!("if (pk[{pk}] == 0) goto {end};"));
        self.line(format!("if (pk[{pk}] == 1) {{ v2_err = (Err *)t[{p}].o; t[{p}].t = T_NULL; goto {outer}; }}", p = fc.pending));
        if fc.returns {
            self.line(format!("rv = t[{p}]; t[{p}].t = T_NULL;", p = fc.pending));
        }
        let stub_labels: Vec<String> = (0..fc.stubs.len()).map(|_| self.label()).collect();
        for (k, l) in stub_labels.iter().enumerate() {
            self.line(format!("if (pk[{pk}] == {}) goto {l};", k + 2));
        }
        self.line(format!("goto {end};"));
        for (l, code) in stub_labels.iter().zip(&fc.stubs) {
            self.put_label(l);
            self.f.code.push_str(code);
        }
        self.put_label(&end);
        self.f.sp = tb;
    }

    fn for_loop(&mut self, s: &Stmt, first: &'a Name, second: Option<&'a Name>, iter: &'a ForIter, body: &'a Body) {
        let (top, cont, brk) = (self.label(), self.label(), self.label());
        let base = self.f.sp;
        let open = (self.f.iters, self.f.ranges, self.f.np);
        // (`lines`: a loop over the lines of what may be a text, and the method's name.)
        let (range_args, lines) = match iter {
            ForIter::Value(e) => (infer::range_args(e), lines_of(e).filter(|(text, _)| self.typed.kinds(text) & infer::STR != 0)),
            ForIter::Range(..) => (None, None),
        };
        match iter {
            ForIter::Range(a, b) => {
                let mut looks = Vec::new();
                let [x, y] = [a, b].map(|e| {
                    if self.typed.kinds(e) == infer::INT {
                        return self.num(e, infer::INT);
                    }
                    let (r, site) = (self.expr(e), self.site(e.span));
                    looks.push(format!("if (t[{r}].t != T_INT) {{ v2_no_bound({site}, t[{r}]); {}; }}", self.fail()));
                    format!("t[{r}].i")
                });
                looks.iter().for_each(|l| self.line(l));
                let k = self.new_range();
                self.line(format!("ri[{k}] = {x}; re[{k}] = {y};"));
                self.typed_loop(s, &brk, &format!("ri[{k}]"), &format!("re[{k}]"));
                self.f.sp = base;
                self.put_label(&top);
                self.line(format!("if (ri[{k}] >= re[{k}]) goto {brk};"));
                let sc = self.open(body);
                self.enter(sc);
                self.decl_int(first.slot, &format!("ri[{k}]"));
                self.loop_body(body, &brk, &cont);
                self.put_label(&cont);
                self.line(format!("ri[{k}]++;"));
                self.line(format!("goto {top};"));
                self.put_label(&brk);
            }
            // A text's characters, or its lines.
            ForIter::Value(e) if self.typed.kinds(lines.map_or(e, |(text, _)| text)) == infer::STR => {
                let (s, k) = (self.alloc(), self.new_iter());
                let (text, next) = lines.map_or((e, "char"), |(text, _)| (text, "line"));
                self.expr_into(text, s);
                self.f.sp = s + 1;
                self.line(format!("it[{k}].i = it[{k}].n = 0;"));
                self.put_label(&top);
                self.line(format!("if (it[{k}].i >= ((Str *)t[{s}].o)->len) goto {brk};"));
                let sc = self.open(body);
                self.enter(sc);
                if second.is_some() {
                    self.decl_int(first.slot, &format!("(int64_t)it[{k}].n"));
                }
                let slot = second.unwrap_or(first).slot;
                let to = self.place(0, slot).lvalue(slot);
                self.line(format!("V2_LIT({to}, T_STR, v2_next_{next}((Str *)t[{s}].o, &it[{k}]));"));
                self.has_value(0, slot);
                self.loop_body(body, &brk, &cont);
                self.put_label(&cont);
                self.line(format!("goto {top};"));
                self.put_label(&brk);
                self.line(format!("v2_rel(&t[{s}]);"));
            }
            ForIter::Value(e) if range_args.is_none() && lines.is_none() && self.over(s, first, second, e, body, [&top, &cont, &brk]) => {}
            ForIter::Value(e) => {
                let s = self.alloc();
                let k = self.new_iter();
                let site = self.site(e.span);
                match range_args {
                    Some((callee, args)) => {
                        let (other, done) = (self.label(), self.label());
                        let c = self.alloc();
                        self.expr_into(callee, c);
                        self.line(format!("if (!v2_is_builtin(t[{c}], \"range\")) goto {other};"));
                        let first_arg = self.f.sp;
                        for a in args {
                            let Arg::Pos(x) = a else { unreachable!("checked") };
                            let r = self.alloc();
                            self.expr_into(x, r);
                        }
                        let n = args.len();
                        self.line(format!("v2_rel(&t[{c}]);"));
                        self.stop(format!("v2_range_iter(&t[{first_arg}], {n}, &it[{k}])"), format!("v2_raise({site})"));
                        self.line(format!("goto {done};"));
                        self.f.sp = c + 1;
                        self.put_label(&other);
                        self.call_args(c, callee, args, None, s);
                        let hint = self.hint(loop_null_hint(self.sm, e));
                        self.check(format!("v2_iter_init(&t[{s}], &it[{k}], {site}, {hint}, NULL, NULL)"));
                        self.put_label(&done);
                    }
                    None => {
                        // A text's lines, or the call as written.
                        let ready = lines.map(|(text, name)| {
                            let ready = self.label();
                            self.expr_into(text, s);
                            self.f.sp = s + 1;
                            self.line(format!("if (v2_iter_lines(&t[{s}], &it[{k}])) goto {ready};"));
                            self.method_on(s, text, name, &[]);
                            ready
                        });
                        if ready.is_none() {
                            self.expr_into(e, s);
                        }
                        let hint = self.hint(loop_null_hint(self.sm, e));
                        let (pairs, pairs_hint) = match pairs_texts(self.sm, e, first, second) {
                            Some((message, hint)) => (c_string(message.as_bytes()), c_string(hint.as_bytes())),
                            None => ("NULL".into(), "NULL".into()),
                        };
                        self.check(format!("v2_iter_init(&t[{s}], &it[{k}], {site}, {hint}, {pairs}, {pairs_hint})"));
                        if let Some(ready) = ready {
                            self.put_label(&ready);
                        }
                    }
                }
                self.f.sp = s + 1;
                let (a, b) = (self.alloc(), self.alloc());
                self.put_label(&top);
                let two = second.is_some() as i32;
                if self.carried {
                    // A handle's items come from its language as the loop goes (11.4): that can fail.
                    let err = self.f.err.clone();
                    self.line(format!("{{ int more = v2_iter_next(&t[{s}], &it[{k}], {two}, &t[{a}], &t[{b}]); if (more < 0) goto {err}; if (!more) goto {brk}; }}"));
                } else {
                    self.line(format!("if (!v2_iter_next(&t[{s}], &it[{k}], {two}, &t[{a}], &t[{b}])) goto {brk};"));
                }
                let sc = self.open(body);
                self.enter(sc);
                match second {
                    Some(sn) => {
                        self.decl(first.slot, a, false);
                        self.decl(sn.slot, b, false);
                    }
                    None => self.decl(first.slot, b, false),
                }
                self.loop_body(body, &brk, &cont);
                self.put_label(&cont);
                self.line(format!("goto {top};"));
                self.put_label(&brk);
                self.line(format!("v2_rel(&t[{s}]);"));
            }
        }
        self.f.sp = base;
        (self.f.iters, self.f.ranges, self.f.np) = open;
    }

    /// The place of a loop's `Iter` in `it`, until the loop ends.
    fn new_iter(&mut self) -> usize {
        take(&mut self.f.iters, &mut self.f.max_iters)
    }

    /// The place of a loop's counter and its end in `ri` and `re`.
    fn new_range(&mut self) -> usize {
        take(&mut self.f.ranges, &mut self.f.max_ranges)
    }

    /// A loop's typed code (`typed.rs`), tried before it: when it ran, the loop is done.
    fn typed_loop(&mut self, s: &Stmt, brk: &str, lo: &str, hi: &str) {
        let Some(r) = self.typed.region(s) else { return };
        let At::Heap(module) = self.place(r.module_hops(), 0) else { return };
        // (It takes `V`s: a C number goes there and back.)
        let (mut there, mut back) = (Vec::new(), String::new());
        let mut place = |hops, index| match self.place(hops, index) {
            At::Number { var, kind, slot } => {
                there.push(known::boxed(&slot, kind, &var));
                let _ = write!(back, "{var} = {slot}.{}; ", known::parts(kind).1);
                slot
            }
            at => at.lvalue(index),
        };
        let call = r.call(&mut place, &module, lo, hi);
        there.iter().for_each(|l| self.line(l));
        self.line(format!("if ({call}) {{ {back}goto {brk}; }}"));
    }

    /// A loop body in the scope already entered, which it closes.
    fn loop_body(&mut self, body: &'a Body, brk: &str, cont: &str) {
        self.f.loops.push(LoopCtx { brk: brk.to_string(), cont: cont.to_string(), depth: self.f.depth - 1, temps: self.f.sp, fins: self.f.fins.len(), tries: self.f.tries });
        self.stmts(body);
        self.f.loops.pop();
        self.close();
    }

    fn assign(&mut self, target: &'a Target, op: Option<(BinOp, Span)>, value: &'a Expr) {
        match target {
            Target::Name(n, loc) => {
                if self.set_number(n, *loc, op, value) || self.grow_text(n, *loc, op, value) {
                    return;
                }
                let ns = self.name_site(&n.text, n.span);
                let at = match loc {
                    Loc::Slot { hops, index } => Some((self.place(*hops, *index), *index)),
                    _ => None,
                };
                // A slot written in place; by name when it is empty or a constant (5.6, 5.3).
                match (op, at) {
                    (None, Some((at, i))) => {
                        let lv = at.lvalue(i);
                        // (Straight there when what it held needs no letting go of.)
                        if self.typed.settable(n) {
                            let end = self.typed.held_by(n).end().unwrap_or_default();
                            self.fill(value, &lv, &format!("{lv}.t <= T_FLOAT && "), |g, r| g.line(format!("v2_replace{end}(&{lv}, &t[{r}]);")));
                        } else {
                            let ctx = self.by_name();
                            let ready = format!("{lv}.t <= T_FLOAT && !{lv}.konst && ");
                            self.fill(value, &lv, &ready, |g, r| g.check(format!("v2_rset(&{lv}, &t[{r}]) && v2_assign_name_r({ctx}, &t[{r}], {ns})")));
                        }
                    }
                    (None, None) => {
                        let r = self.expr(value);
                        let ctx = self.by_name();
                        self.check(format!("v2_assign_name_r({ctx}, &t[{r}], {ns})"));
                    }
                    (Some((op, op_span)), Some((at, i))) => {
                        let lv = at.lvalue(i);
                        let fast = self.onto_code(op, n, *loc, &lv, value);
                        for (guard, code) in &fast {
                            self.line(format!("if ({guard}) {{ {code} }} else"));
                        }
                        self.line("{");
                        let general = self.f.general;
                        self.f.general |= !fast.is_empty();
                        let old = self.alloc();
                        // What x holds is read before the value, but where the value can't change it.
                        let steady = matches!(at, At::Reg(..)) || self.typed.steady(n);
                        // (By name when it isn't declared yet, or a constant.)
                        let ctx = if self.typed.settable(n) { None } else { Some(self.by_name()) };
                        match &ctx {
                            Some(ctx) => {
                                let first = if steady { format!("{lv}.t == T_EMPTY") } else { format!("v2_rget(&{lv}, &t[{old}])") };
                                self.check(format!("{first} && v2_get_old_r({ctx}, {ns}, &t[{old}])"));
                            }
                            None if steady => {}
                            None => self.line(format!("v2_copy(&{lv}, &t[{old}]);")),
                        }
                        let r = self.expr(value);
                        let opsite = self.op_site(target, op_span, value);
                        let op = op_name(op);
                        // (What was read by name stays.)
                        let (read, general_op) = match ctx {
                            Some(ctx) => ("v2_rget", format!("v2_compound_r({ctx}, &{lv}, {op}, {opsite}, {ns}, &t[{old}], &t[{r}])")),
                            None => ("v2_copy", format!("v2_compound_slot(&{lv}, {op}, {opsite}, &t[{old}], &t[{r}])")),
                        };
                        self.check(match steady {
                            true => format!("v2_onto(&{lv}, {op}, &t[{r}]) && ({read}(&{lv}, &t[{old}]), {general_op})"),
                            false => format!("v2_cnum(&{lv}, {op}, &t[{old}], &t[{r}]) && {general_op}"),
                        });
                        self.f.general = general;
                        self.line("}");
                    }
                    (Some((op, op_span)), None) => {
                        let old = self.alloc();
                        let ctx = self.by_name();
                        self.check(format!("v2_get_old_r({ctx}, {ns}, &t[{old}])"));
                        let r = self.expr(value);
                        let opsite = self.op_site(target, op_span, value);
                        self.check(format!("v2_compound_store_r({ctx}, {}, {opsite}, {ns}, &t[{old}], &t[{r}])", op_name(op)));
                    }
                }
            }
            Target::Member(obj, name) => {
                if self.set_item(obj, Err(name), name.span, op, value) {
                    return;
                }
                let o = self.alloc();
                let s = self.s(&name.text);
                let site = self.site(name.span);
                match op {
                    None => {
                        let at = self.open_place(value, |g, t| {
                            let p = g.spot(obj, t)?;
                            t.add(format!("{} == T_DICT", field(&p, "t")));
                            Some(p)
                        });
                        self.unplaced(at, |g| g.expr_into(obj, o));
                        let v = self.expr(value);
                        let general = format!("v2_set_member(&t[{o}], {s}, &t[{v}], {site})");
                        match at {
                            Some(p) => {
                                let key = self.key_at("", &mut Guard::default());
                                self.check(format!("p[{p}] ? (v2_put_key(p[{p}], {s}, {key}, &t[{v}]), 0) : {general}"));
                            }
                            None => self.check(general),
                        }
                        self.close_place(at);
                    }
                    Some((op, op_span)) => {
                        let old = self.alloc();
                        let at = self.open_place(value, |g, t| g.number_at(obj, Err(&name.text), t));
                        self.unplaced(at, |g| {
                            g.expr_into(obj, o);
                            g.check(format!("v2_member_old(&t[{o}], {s}, {site}, &t[{old}])"));
                        });
                        let r = self.expr(value);
                        let opsite = self.op_site(target, op_span, value);
                        let general = |o, old| format!("v2_compound_member(&t[{o}], {s}, {}, {site}, {opsite}, &t[{old}], &t[{r}])", op_name(op));
                        self.in_place(at, &op_name(op), r, general(o, old), |g| {
                            let o = g.expr(obj);
                            let old = g.alloc();
                            g.check(format!("v2_member_old(&t[{o}], {s}, {site}, &t[{old}])"));
                            general(o, old)
                        });
                        self.close_place(at);
                    }
                }
            }
            Target::Index(obj, index, bracket) => {
                if self.set_item(obj, Ok(index), *bracket, op, value) {
                    return;
                }
                let o = self.alloc();
                let k = self.alloc();
                let site = self.site(*bracket);
                match op {
                    None => {
                        let mut holder = String::new();
                        let at = self.open_place(value, |g, t| {
                            holder = g.spot(obj, t)?;
                            g.spot_in(holder.clone(), Ok(index), t)
                        });
                        self.unplaced(at, |g| {
                            g.expr_into(obj, o);
                            g.f.sp = k + 1;
                            g.expr_into(index, k);
                        });
                        let v = self.expr(value);
                        let general = format!("v2_set_index(&t[{o}], &t[{k}], &t[{v}], {site})");
                        self.check(match at {
                            Some(p) => format!("p[{p}] ? (v2_stored(({holder})->o, t[{v}].t), v2_replace(p[{p}], &t[{v}]), 0) : {general}"),
                            None => general,
                        });
                        self.close_place(at);
                    }
                    Some((op, op_span)) => {
                        let old = self.alloc();
                        let at = self.open_place(value, |g, t| g.number_at(obj, Ok(index), t));
                        self.unplaced(at, |g| {
                            g.expr_into(obj, o);
                            g.f.sp = k + 1;
                            g.expr_into(index, k);
                            g.check(format!("v2_index_old(&t[{o}], &t[{k}], {site}, &t[{old}])"));
                        });
                        let r = self.expr(value);
                        let opsite = self.op_site(target, op_span, value);
                        let general = |o, k, old| format!("v2_compound_index(&t[{o}], &t[{k}], {}, {site}, {opsite}, &t[{old}], &t[{r}])", op_name(op));
                        self.in_place(at, &op_name(op), r, general(o, k, old), |g| {
                            let (o, k) = (g.expr(obj), g.expr(index));
                            let old = g.alloc();
                            g.check(format!("v2_index_old(&t[{o}], &t[{k}], {site}, &t[{old}])"));
                            general(o, k, old)
                        });
                        self.close_place(at);
                    }
                }
            }
        }
    }

    /// `x op= value` done where x is (`lv`), when the value is a number computed in C or a text that is
    /// somewhere: each way's test and its C.
    fn onto_code(&mut self, op: BinOp, n: &Name, loc: Loc, lv: &str, value: &Expr) -> Vec<(String, String)> {
        let x = Expr { kind: ExprKind::Name(n.text.clone(), loc), span: n.span };
        let open = if self.typed.settable(n) { String::new() } else { format!(" && !{lv}.konst") };
        let mut out: Vec<(String, String)> = self.numbers(op, &x, value).into_iter().map(|c| {
            let set = if c.tag == "T_INT" { format!("{lv}.i = {};", c.value) } else { format!("double v = {}; V2_SET({lv}, T_FLOAT, f, v);", c.value) };
            (c.guard + &open, set)
        })
        .collect();
        if op != BinOp::Add || self.f.general || self.f.slow {
            return out;
        }
        let text = format!("{lv}.t == T_STR{open}");
        if let ExprKind::Str(s) = &value.kind {
            let s = self.s(s);
            return vec![(text, format!("v2_str_append(&{lv}, ({s})->p, ({s})->len);"))];
        }
        let mut g = Guard::default();
        g.add(text.clone());
        if let Some(q) = self.kept(|s| s.byte_at(value, &mut g)) {
            out.push((g.text(), format!("char c = (char){q}; v2_str_append(&{lv}, &c, 1);")));
        }
        let mut g = Guard::default();
        g.add(text);
        if let Some(p) = self.kept(|s| s.held(value, &mut g)) {
            let piece = format!("((Str *){})", field(&p, "o"));
            // (`s += s` needs the text it had.)
            g.add(format!("{} == T_STR && {} != {lv}.o", field(&p, "t"), field(&p, "o")));
            out.push((g.text(), format!("v2_str_append(&{lv}, {piece}->p, {piece}->len);")));
        }
        out
    }

    /// An assignment's place found before its value is worked out, into `p[k]` (NULL when the
    /// general code is to run), if nothing the value does can move it (`still`). `close_place` ends it.
    fn open_place(&mut self, value: &Expr, find: impl FnOnce(&mut Self, &mut Guard) -> Option<String>) -> Option<usize> {
        if !self.still(value) {
            return None;
        }
        let k = self.new_p();
        let mut g = Guard::default();
        // What finding it left in `p` stays until `close_place`.
        let mut np = k;
        let found = self.kept(|s| {
            let p = find(s, &mut g);
            np = s.f.np;
            p
        });
        let Some(p) = found else {
            self.f.np = k;
            return None;
        };
        self.f.np = np;
        self.line(format!("p[{k}] = {} ? {p} : NULL;", g.text()));
        Some(k)
    }

    /// The general code's part before the value, into temporaries that are taken already: only
    /// when no place was found.
    fn unplaced(&mut self, at: Option<usize>, general: impl FnOnce(&mut Self)) {
        let sp = self.f.sp;
        let fast = at.map(|p| format!("p[{p}]"));
        let slow = self.begin_slow(&fast);
        general(self);
        self.end_slow(&fast, slow);
        self.f.sp = sp;
    }

    /// `x op= y`, y in t[r]: done where x is when that is a place found and both are numbers.
    /// Without a place `general` does it; else what `again` makes, which reads x for it now.
    fn in_place(&mut self, at: Option<usize>, op: &str, r: usize, general: String, again: impl FnOnce(&mut Self) -> String) {
        let Some(p) = at else { return self.check(general) };
        self.line(format!("if (!p[{p}]) {{"));
        self.check(general);
        self.line(format!("}} else if (v2_cnum(p[{p}], {op}, p[{p}], &t[{r}])) {{"));
        let slow = std::mem::replace(&mut self.f.slow, true);
        let general = again(self);
        self.f.slow = slow;
        self.check(general);
        self.line("}");
    }

    fn close_place(&mut self, at: Option<usize>) {
        if let Some(p) = at {
            self.f.np = p;
        }
    }

    /// Where `obj.key` or `obj[key]` is.
    fn place_of(&mut self, obj: &Expr, key: Result<&Expr, &str>, g: &mut Guard) -> Option<String> {
        if self.typed.form(obj).is_some() {
            return None;
        }
        let o = self.spot(obj, g)?;
        self.spot_in(o, key, g)
    }

    /// `place_of` when a number is there.
    fn number_at(&mut self, obj: &Expr, key: Result<&Expr, &str>, g: &mut Guard) -> Option<String> {
        let p = self.place_of(obj, key, g)?;
        g.add(format!("v2_isnum({p})"));
        Some(p)
    }

    /// Whether working `e` out only reads names, members and items and makes new values: no
    /// function runs that could change what a name or a dict holds. In a program with blocks a
    /// member, an item or `==` may be another language's code.
    fn still(&self, e: &Expr) -> bool {
        let own = |x: &Expr| !self.carried || self.typed.kinds(x) & infer::FOREIGN == 0;
        let flat = |x: &Expr| self.flat(x);
        match &e.kind {
            ExprKind::Null | ExprKind::Bool(_) | ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Str(_) | ExprKind::Name(..) => true,
            ExprKind::Unary(UnOp::Neg, _, x) => !self.asked(x) && self.still(x),
            ExprKind::Binary(BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Rem, _, a, b) => !self.asked(a) && !self.asked(b) && self.still(a) && self.still(b),
            ExprKind::Unary(_, _, x) => own(x) && self.still(x),
            ExprKind::Binary(_, _, a, b) => flat(a) && flat(b) && self.still(a) && self.still(b),
            ExprKind::And(a, b) | ExprKind::Or(a, b) | ExprKind::Coalesce(a, b) => own(a) && self.still(a) && self.still(b),
            ExprKind::Ternary(c, a, b) => own(c) && self.still(c) && self.still(a) && self.still(b),
            ExprKind::List(xs) => xs.iter().all(|x| self.still(x)),
            ExprKind::Member { obj, .. } => own(obj) && self.still(obj),
            ExprKind::Index { obj, index, .. } => own(obj) && self.still(obj) && self.still(index),
            ExprKind::Call { callee, args, .. } if self.quiet(e) => {
                let of = if let ExprKind::Member { obj, .. } = &callee.kind { self.still(obj) } else { true };
                of && args.iter().all(|a| matches!(a, Arg::Pos(x) | Arg::Named(_, x) if flat(x) && self.still(x)))
            }
            ExprKind::FStr(parts) => parts.iter().all(|p| self.still_piece(p)),
            _ => false,
        }
    }

    /// Whether `e` may give an object whose language an operator on it asks (11.7).
    fn asked(&self, e: &Expr) -> bool {
        self.asks && self.typed.kinds(e) & infer::FOREIGN != 0
    }

    /// That `p`, where what `e` gives is, is no such object.
    fn not_asked(&self, e: &Expr, p: &str, g: &mut Guard) {
        if self.asked(e) {
            g.add(format!("{} != T_FOREIGN", field(p, "t")));
        }
    }

    /// Whether `e`'s value holds nothing of another language, whose text and `==` would be that one's code.
    fn flat(&self, e: &Expr) -> bool {
        !self.carried || self.typed.kinds(e) & !(infer::PLAIN | infer::STR | infer::BYTES) == 0
    }

    /// `still`, of an f-string's piece.
    fn still_piece(&self, p: &FPart) -> bool {
        matches!(p, FPart::Lit(_)) || matches!(p, FPart::Expr { expr, .. } if self.flat(expr) && self.still(expr))
    }

    // -- expressions -------------------------------------------------------------------------------

    /// To `to` when `cond` is as true as `want` says; `&&`, `||` and `!` are jumps of their own, a name,
    /// member or item is looked at where it is, and a comparison made in C (`num_code`).
    fn branch(&mut self, cond: &'a Expr, want: bool, to: &str) {
        match &cond.kind {
            ExprKind::Unary(UnOp::Not, _, x) => return self.branch(x, !want, to),
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                // The first side alone decides when an `||`'s is true or an `&&`'s isn't.
                let decides = matches!(cond.kind, ExprKind::Or(..));
                let on = (decides != want).then(|| self.label());
                self.branch(a, decides, on.as_deref().unwrap_or(to));
                self.branch(b, want, to);
                if let Some(on) = on {
                    self.put_label(&on);
                }
                return;
            }
            _ => {}
        }
        let not = if want { "" } else { "!" };
        if let Some(k) = self.direct(cond) {
            let sp = self.f.sp;
            return self.kept(|s| {
                let v = s.num(cond, k);
                s.f.sp = sp;
                s.line(format!("if ({}) goto {to};", if k == infer::BOOL { format!("{not}{v}") } else { format!("{not}({v} != 0)") }));
            });
        }
        // (Only a bool: an int condition, `if x % 2`, goes through truth.)
        let mut fast: Vec<NumCode> = self.num_code(cond).into_iter().filter(|c| c.tag == "T_BOOL").collect();
        let mut g = Guard::default();
        if let Some(p) = self.kept(|s| s.held(cond, &mut g)) {
            fast.push(NumCode { guard: g.text(), value: format!("v2_yes({p})"), tag: "T_BOOL", field: "i" });
        }
        for NumCode { guard, value, .. } in &fast {
            self.line(format!("if ({guard}) {{ if ({not}({value})) goto {to}; }} else"));
        }
        self.line("{");
        let (general, sp) = (self.f.general, self.f.sp);
        self.f.general |= !fast.is_empty();
        let r = self.expr(cond);
        self.line(format!("if ({not}v2_truth(&t[{r}])) goto {to};"));
        (self.f.general, self.f.sp) = (general, sp);
        self.line("}");
    }

    /// An expression of arithmetic and comparisons over number literals and what is in names,
    /// members and items (`spot`), computed in C (23.2's numbers in place): as ints, as floats, or
    /// one after the other; a comparison also of other values (`same_code`). Each has a guard that
    /// holds when every value is of the kind the C takes, nothing overflows and nothing divides by 0.
    /// When no guard holds, the general code runs instead: reading has no effect but its errors, so
    /// nothing is seen of it.
    fn num_code(&mut self, e: &Expr) -> Vec<NumCode> {
        match &e.kind {
            ExprKind::Binary(op, _, a, b) => self.numbers(*op, a, b),
            _ => Vec::new(),
        }
    }

    fn numbers(&mut self, op: BinOp, a: &Expr, b: &Expr) -> Vec<NumCode> {
        let mut out = Vec::new();
        if self.f.general || self.f.slow {
            return out;
        }
        let mut g = Guard::default();
        if let Some((value, is_bool)) = self.kept(|s| s.int_op(op, a, b, &mut g)) {
            out.push(NumCode { guard: g.text(), value, tag: if is_bool { "T_BOOL" } else { "T_INT" }, field: "i" });
        }
        // (`==` of two values where they are: `same_code` takes floats too.)
        let place = |e: &Expr| matches!(e.kind, ExprKind::Name(..) | ExprKind::Member { .. } | ExprKind::Index { .. });
        if !(matches!(op, BinOp::Eq | BinOp::Ne) && place(a) && place(b)) {
            let mut g = Guard { keys: g.keys, ..Guard::default() };
            match self.kept(|s| s.float_op(op, a, b, &mut g)) {
                Some(Num::Float(value)) => out.push(NumCode { guard: g.text(), value, tag: "T_FLOAT", field: "f" }),
                Some(Num::Bool(value)) => out.push(NumCode { guard: g.text(), value, tag: "T_BOOL", field: "i" }),
                _ => {}
            }
        }
        for bytes in [true, false] {
            let mut g = Guard::default();
            if let Some(value) = self.kept(|s| s.same_code(op, a, b, bytes, &mut g)) {
                out.push(NumCode { guard: g.text(), value, tag: "T_BOOL", field: "i" });
            }
        }
        out
    }

    /// `a op b` in C for values that are no numbers, read where they are, once `g` holds: `==` and `!=`
    /// of any kind that needs no look inside (a list, a dict), the other comparisons of texts. With
    /// `bytes`, for an `s[i]` of an ASCII text, whose character is a byte.
    fn same_code(&mut self, op: BinOp, a: &Expr, b: &Expr, bytes: bool, g: &mut Guard) -> Option<String> {
        if matches!(op, BinOp::In | BinOp::NotIn) {
            let q = self.in_code(a, b, bytes, g)?;
            return Some(if op == BinOp::In { q } else { format!("!{q}") });
        }
        let literal = |e: &Expr| matches!(e.kind, ExprKind::Str(_) | ExprKind::Null | ExprKind::Bool(_));
        let (a, b, op) = match op {
            _ if !literal(a) => (a, b, op),
            BinOp::Lt => (b, a, BinOp::Gt),
            BinOp::Gt => (b, a, BinOp::Lt),
            BinOp::Le => (b, a, BinOp::Ge),
            BinOp::Ge => (b, a, BinOp::Le),
            op => (b, a, op),
        };
        let Some((c, true)) = sign(op) else { return None };
        let equal = matches!(op, BinOp::Eq | BinOp::Ne);
        let not = if op == BinOp::Ne { "!" } else { "" };
        let item = |e: &Expr| matches!(e.kind, ExprKind::Index { .. });
        if bytes {
            return match (&b.kind, item(a), item(b)) {
                (ExprKind::Str(text), true, _) => {
                    let y = byte(text)?;
                    Some(format!("({} {c} {y})", self.byte_at(a, g)?))
                }
                (_, true, true) => Some(format!("({} {c} {})", self.byte_at(a, g)?, self.byte_at(b, g)?)),
                (_, true, false) if equal && !literal(b) => {
                    let p = self.held(b, g)?;
                    self.not_asked(b, &p, g);
                    Some(format!("{not}v2_is_byte({p}, {})", self.byte_at(a, g)?))
                }
                (_, false, true) if equal => {
                    let p = self.held(a, g)?;
                    self.not_asked(a, &p, g);
                    Some(format!("{not}v2_is_byte({p}, {})", self.byte_at(b, g)?))
                }
                _ => None,
            };
        }
        let p = self.held(a, g)?;
        match &b.kind {
            _ if equal && literal(b) => {
                if !matches!(b.kind, ExprKind::Null) {
                    self.not_asked(a, &p, g);
                }
                Some(format!("{not}{}", self.is_literal(&p, b)?))
            }
            ExprKind::Str(text) => {
                let s = self.s(text);
                g.add(format!("{} == T_STR", field(&p, "t")));
                Some(match byte(text) {
                    Some(b) => format!("(v2_order_byte({p}, {b}) {c} 0)"),
                    None => format!("(v2_order_text((Str *){}, {s}) {c} 0)", field(&p, "o")),
                })
            }
            _ if literal(b) => None,
            _ => {
                let y = self.held(b, g)?;
                if equal {
                    let q = self.new_q();
                    g.add(format!("({q} = v2_same_at({p}, {y})) >= 0"));
                    return Some(format!("({not}{q})"));
                }
                g.add(format!("{} == T_STR", field(&p, "t")));
                g.add(format!("{} == T_STR", field(&y, "t")));
                Some(format!("(v2_order_text((Str *){}, (Str *){}) {c} 0)", field(&p, "o"), field(&y, "o")))
            }
        }
    }

    /// Whether what `p` points to is the text, `null` or bool `e`.
    fn is_literal(&mut self, p: &str, e: &Expr) -> Option<String> {
        Some(match &e.kind {
            ExprKind::Null => format!("({} == T_NULL)", field(p, "t")),
            ExprKind::Bool(b) => format!("({} == T_BOOL && {} == {})", field(p, "t"), field(p, "i"), *b as u8),
            ExprKind::Str(text) => match byte(text) {
                Some(b) => format!("v2_is_byte({p}, {b})"),
                None => format!("v2_is_text({p}, {})", self.s(text)),
            },
            _ => return None,
        })
    }

    /// `a in b` in C, read where they are, once `g` holds, with `bytes` as `same_code` has it: in what a
    /// `spot` finds, a text or a list of literals.
    fn in_code(&mut self, a: &Expr, b: &Expr, bytes: bool, g: &mut Guard) -> Option<String> {
        // Whether the byte `c` is one of the ASCII characters `set`.
        let one_of = |c: &str, set: &mut dyn Iterator<Item = u8>| {
            let m = set.filter(u8::is_ascii).fold(0u128, |m, b| m | 1 << b);
            format!("(({c} < 64 ? {:#x}ULL : {:#x}ULL) >> ({c} & 63) & 1)", m as u64, (m >> 64) as u64)
        };
        let c = if bytes { Some(self.byte_at(a, g)?) } else { None };
        match (&b.kind, c) {
            (ExprKind::Str(text), Some(c)) => Some(one_of(&c, &mut text.bytes())),
            (ExprKind::Str(text), None) => {
                let (p, c) = (self.held(a, g)?, self.new_q());
                g.add(format!("({c} = v2_byte_of({p})) >= 0"));
                Some(one_of(&c, &mut text.bytes()))
            }
            (ExprKind::List(items), c) if !items.is_empty() => {
                if let Some(c) = c {
                    let texts: Option<Vec<&str>> = items.iter().map(|x| if let ExprKind::Str(t) = &x.kind { Some(&**t) } else { None }).collect();
                    return Some(one_of(&c, &mut texts?.into_iter().filter(|t| t.len() == 1).flat_map(str::bytes)));
                }
                let ints: Option<Vec<i64>> = items.iter().map(|x| if let ExprKind::Int(n) = x.kind { Some(n) } else { None }).collect();
                let tests: Option<Vec<String>> = if let Some(ints) = ints {
                    let (v, false) = self.int_expr(a, g)? else { return None };
                    ints.iter().map(|&n| Some(format!("{v} == {}", int_lit(n)))).collect()
                } else {
                    let p = self.held(a, g)?;
                    items.iter().map(|x| self.is_literal(&p, x)).collect()
                };
                Some(format!("({})", tests?.join(" || ")))
            }
            (_, c) => {
                let y = self.held(b, g)?;
                let q = self.new_q();
                let find = match (&a.kind, c) {
                    (_, Some(c)) => format!("v2_byte_in({c}, {y})"),
                    (ExprKind::Str(k), _) => {
                        let find = format!("v2_has({y}, {}", self.s(k));
                        format!("{find}, {})", self.key_at(&find, g))
                    }
                    _ => format!("v2_in_at({}, {y})", self.held(a, g)?),
                };
                g.add(format!("({q} = {find}) >= 0"));
                Some(q)
            }
        }
    }

    /// The `spot` of a value that is there: a name's is declared by now.
    fn held(&mut self, e: &Expr, g: &mut Guard) -> Option<String> {
        if self.f.general || self.f.slow {
            return None;
        }
        let p = self.spot(e, g)?;
        if matches!(e.kind, ExprKind::Name(..)) && !self.typed.declared(e) {
            self.f.empties = true;
            g.add(format!("{} != T_EMPTY", field(&p, "t")));
        }
        Some(p)
    }

    /// The character `s[i]` of an ASCII text as a byte, once `g` holds.
    fn byte_at(&mut self, e: &Expr, g: &mut Guard) -> Option<String> {
        let ExprKind::Index { obj, index, .. } = &e.kind else { return None };
        let o = self.spot(obj, g)?;
        let (i, false) = self.int_expr(index, g)? else { return None };
        let q = self.new_q();
        g.add(format!("({q} = v2_char({o}, {i})) >= 0"));
        Some(q)
    }

    /// A new C int64_t.
    fn new_q(&mut self) -> String {
        format!("q[{}]", take(&mut self.f.nq, &mut self.f.max_q))
    }

    /// To let go of the value of `e`, which the C place `at` holds.
    fn let_go(&mut self, e: &Expr, at: &str) {
        if let Some(end) = self.typed.held(e).end() {
            self.line(format!("v2_rel{end}(&{at});"));
        }
    }

    /// What `f` makes, with the C variables it takes (`q`, `p`, `x`) free again afterwards.
    fn kept<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        let was = (self.f.nq, self.f.np, self.f.nx);
        let made = f(self);
        (self.f.nq, self.f.np, self.f.nx) = was;
        made
    }

    /// A place of the program that looks key `k` up in what `o` points to: its cell of `KA`, the
    /// same one for the same lookup in one expression.
    fn key_at(&mut self, k: &str, g: &mut Guard) -> String {
        let n = *g.keys.entry(k.to_string()).or_insert_with(|| {
            self.nkeys += 1;
            self.nkeys - 1
        });
        format!("&KA[{n}]")
    }

    /// Where the value of a name, `d.k`, `d["k"]` or `xs[i]` is (a C `V *`), once `g` holds.
    fn spot(&mut self, e: &Expr, g: &mut Guard) -> Option<String> {
        let (o, key) = match &e.kind {
            ExprKind::Name(_, Loc::Slot { hops, index }) => return Some(format!("&{}", self.value_at(*hops, *index))),
            ExprKind::Member { obj, name, optional: false } => (self.spot(obj, g)?, Err(&*name.text)),
            ExprKind::Index { obj, index, .. } if self.typed.form(obj).is_none() => (self.spot(obj, g)?, Ok(&**index)),
            _ => return None,
        };
        self.spot_in(o, key, g)
    }

    /// Where the member or item `key` of what `o` points to is.
    fn spot_in(&mut self, o: String, key: Result<&Expr, &str>, g: &mut Guard) -> Option<String> {
        let key = match key {
            Ok(Expr { kind: ExprKind::Str(text), .. }) => Err(&**text),
            key => key,
        };
        let find = match key {
            Err(text) => {
                let s = self.s(text);
                let find = format!("v2_slot({o}, {s}");
                format!("{find}, {})", self.key_at(&find, g))
            }
            Ok(i) => match &i.kind {
                ExprKind::Name(..) if self.typed.kinds(i) != infer::INT => format!("v2_item_by({o}, {})", self.spot(i, g)?),
                _ => {
                    let (i, false) = self.int_expr(i, g)? else { return None };
                    format!("v2_item({o}, {i})")
                }
            },
        };
        if let Some(p) = g.found.get(&find) {
            return Some(p.clone());
        }
        let p = format!("p[{}]", self.new_p());
        g.add(format!("({p} = {find})"));
        g.found.insert(find, p.clone());
        Some(p)
    }

    /// `e` in C doubles, once `g` holds: where V2's `+ - *` take two floats or a float and an int,
    /// `/` any two numbers, and a comparison two floats.
    fn float_expr(&mut self, e: &Expr, g: &mut Guard) -> Option<Num> {
        match &e.kind {
            ExprKind::Float(x) => Some(Num::Float(format!("v2_dbits({:#x}ULL)", x.to_bits()))),
            ExprKind::Int(n) => Some(Num::Int(*n)),
            ExprKind::Unary(UnOp::Neg, _, x) => match self.float_expr(x, g)? {
                Num::Int(n) => Some(Num::Int(n.checked_neg()?)),
                Num::At(p) => Some(Num::Float(format!("(-{})", g.float(&p)))),
                Num::Float(x) => Some(Num::Float(format!("(-{x})"))),
                Num::Bool(_) => None,
            },
            ExprKind::Binary(op, _, a, b) => self.float_op(*op, a, b, g),
            _ => {
                let p = self.spot(e, g)?;
                Some(if self.there(e) && self.typed.kinds(e) == infer::FLOAT { Num::Float(field(&p, "f")) } else { Num::At(p) })
            }
        }
    }

    /// Whether `e`, whose place a `spot` found, surely has a value there: what is known of its kind holds.
    fn there(&self, e: &Expr) -> bool {
        !matches!(e.kind, ExprKind::Name(..)) || self.typed.declared(e)
    }

    fn float_op(&mut self, op: BinOp, a: &Expr, b: &Expr, g: &mut Guard) -> Option<Num> {
        let (a, b) = (self.float_expr(a, g)?, self.float_expr(b, g)?);
        if matches!((&a, &b), (Num::Bool(_), _) | (_, Num::Bool(_)) | (Num::Int(_), Num::Int(_))) {
            return None;
        }
        let (c, cmp) = sign(op)?;
        if cmp {
            // (An int is compared exactly: only one a double holds.)
            let mut side = |n: &Num| match n {
                Num::Int(n) => (n.unsigned_abs() <= 1 << 53).then(|| format!("{n}.0")),
                Num::At(p) => Some(g.float(p)),
                Num::Float(x) => Some(x.clone()),
                Num::Bool(_) => None,
            };
            return Some(Num::Bool(format!("({} {c} {})", side(&a)?, side(&b)?)));
        }
        if op != BinOp::Div {
            match (&a, &b) {
                (Num::At(p), Num::At(q)) if p != q => g.add(format!("({} == T_FLOAT || {} == T_FLOAT)", field(p, "t"), field(q, "t"))),
                (Num::At(p), Num::At(_) | Num::Int(_)) | (Num::Int(_), Num::At(p)) => {
                    g.float(p);
                }
                _ => {}
            }
        }
        let mut side = |n: Num| match n {
            Num::Int(n) => format!("(double){}", int_lit(n)),
            Num::At(p) => g.number(&p),
            Num::Float(x) | Num::Bool(x) => x,
        };
        let (zero, x) = (matches!(b, Num::Int(0)), side(a));
        let mut y = side(b);
        if op == BinOp::Div {
            if zero {
                return None;
            }
            let n = self.new_n(infer::FLOAT);
            g.add(format!("({n} = {y}) != 0.0"));
            y = n;
        }
        Some(Num::Float(format!("({x} {c} {y})")))
    }

    /// The ints of `num_code`: the value, and whether it is a bool.
    fn int_expr(&mut self, e: &Expr, g: &mut Guard) -> Option<(String, bool)> {
        match &e.kind {
            ExprKind::Int(n) => Some((int_lit(*n), false)),
            ExprKind::Binary(op, _, a, b) => self.int_op(*op, a, b, g),
            ExprKind::Name(_, Loc::Slot { hops, index }) if matches!(self.place(*hops, *index), At::Number { kind: infer::INT, .. }) => {
                let At::Number { var, .. } = self.place(*hops, *index) else { unreachable!("a C number") };
                Some((var, false))
            }
            _ => {
                let p = self.spot(e, g)?;
                if !self.there(e) || self.typed.kinds(e) != infer::INT {
                    g.add(format!("{} == T_INT", field(&p, "t")));
                }
                Some((field(&p, "i"), false))
            }
        }
    }

    fn int_op(&mut self, op: BinOp, a: &Expr, b: &Expr, g: &mut Guard) -> Option<(String, bool)> {
        let (x, xb) = self.int_expr(a, g)?;
        let (y, yb) = self.int_expr(b, g)?;
        if xb || yb {
            return None;
        }
        if let Some((c, true)) = sign(op) {
            return Some((format!("({x} {c} {y})"), true));
        }
        let q = self.new_q();
        let test = match op {
            BinOp::Add => format!("!__builtin_add_overflow({x}, {y}, &{q})"),
            BinOp::Sub => format!("!__builtin_sub_overflow({x}, {y}, &{q})"),
            BinOp::Mul => format!("!__builtin_mul_overflow({x}, {y}, &{q})"),
            BinOp::Rem => format!("!v2_irem({x}, {y}, &{q})"),
            _ => return None,
        };
        g.add(test);
        Some((q, false))
    }

    /// `e`'s value into the C place `to`, which holds nothing to let go of: straight there when it is
    /// a literal, a number computed in C or something read where it is, and `ready` (a C test and `&&`, or
    /// nothing) holds; else it is made in a temporary, and `store` puts it there.
    fn fill(&mut self, e: &'a Expr, to: &str, ready: &str, store: impl FnOnce(&mut Self, usize)) {
        let sp = self.f.sp;
        if let Some(k) = self.direct(e) {
            return self.kept(|s| {
                let v = s.num(e, k);
                if ready.is_empty() {
                    s.line(known::boxed(to, k, &v));
                } else {
                    let r = s.alloc();
                    s.line(known::boxed(&format!("t[{r}]"), k, &v));
                    store(s, r);
                }
                s.f.sp = sp;
            });
        }
        if ready.is_empty() && self.known_item(e) {
            return self.read_item(e, to);
        }
        if ready.is_empty() && (self.known_call(e, to, false) || self.char_of(e, to)) {
            return;
        }
        let fast: Vec<(String, String)> = match self.written(e, to) {
            Some(set) if ready.is_empty() => return self.line(set),
            Some(set) => vec![("1".into(), set)],
            None => self.num_code(e).iter().map(|n| (n.guard.clone(), n.set(to))).collect(),
        };
        let read = match &e.kind {
            ExprKind::Name(_, Loc::Slot { hops, index }) => {
                let from = self.value_at(*hops, *index);
                if ready.is_empty() && self.typed.declared(e) {
                    return self.line(format!("v2_copy(&{from}, &{to});"));
                }
                Some(format!("!v2_rget(&{from}, &{to})"))
            }
            ExprKind::Member { obj, name, optional: false } => self.at_code(obj, Err(&name.text), to),
            ExprKind::Index { obj, index, .. } => self.at_code(obj, Ok(index), to),
            _ => None,
        };
        for (guard, set) in &fast {
            self.line(format!("if ({ready}{guard}) {{ {set} }} else"));
        }
        if let Some(read) = &read {
            self.line(format!("if (!({ready}{read}))"));
        }
        self.line("{");
        let (general, slow) = (self.f.general, self.f.slow);
        self.f.general |= !fast.is_empty();
        self.f.slow |= read.is_some();
        let r = self.expr(e);
        store(self, r);
        (self.f.general, self.f.slow) = (general, slow);
        self.line("}");
        if ready.is_empty() {
            self.sure(e, to);
        }
    }

    /// `e`'s value into the C place `to`, which holds nothing to let go of.
    fn put(&mut self, e: &'a Expr, to: &str) {
        self.fill(e, to, "", |g, r| g.line(format!("v2_put(&{to}, t[{r}]); t[{r}].t = T_NULL;")));
    }

    /// The C that puts a literal in the C place `to`, which holds nothing to let go of: a number, a string,
    /// or a list or dict of many values that are all written out, or a part like that of a literal of
    /// many, which is data (`v2_like`).
    fn written(&mut self, e: &Expr, to: &str) -> Option<String> {
        if let Some(n) = number(e) {
            return Some(n.set(to));
        }
        match &e.kind {
            ExprKind::Str(s) => Some(format!("V2_LIT({to}, T_STR, {});", self.s(s))),
            ExprKind::List(_) | ExprKind::Dict(_) => {
                let (n, fixed) = weigh(e);
                if !fixed || n <= if self.f.big { 1 } else { 16 } {
                    return None;
                }
                let (ty, init) = self.object(e);
                let (k, new) = self.likes.insert_full(init);
                if new {
                    let _ = writeln!(self.decls, "const {ty} K{k} = {};", self.likes[k]);
                }
                Some(format!("v2_like(&K{k}.h, &{to});"))
            }
            _ => None,
        }
    }

    /// A literal into t[r].
    fn literal(&mut self, e: &'a Expr, r: usize) {
        if let Some(set) = self.written(e, &format!("t[{r}]")) {
            return self.line(set);
        }
        let big = self.f.big;
        self.f.big |= weigh(e).0 > 64;
        match (&e.kind, self.typed.form(e)) {
            (ExprKind::List(items), Some(form)) => self.kept(|g| g.made_of(items, form, r)),
            (ExprKind::List(items), None) => self.kept(|g| g.made(items.iter().map(|x| (None, x)).collect(), r, None)),
            // (So few need no index.)
            (ExprKind::Dict(entries), _) if entries.len() <= 8 && plain_keys(entries) => {
                let named = if named(entries) { "d->named = 1; " } else { "" };
                self.kept(|g| g.made(entries.iter().map(|(k, x)| (Some(k), x)).collect(), r, Some(named)));
            }
            (ExprKind::Dict(entries), _) => self.dict(entries, r),
            _ => unreachable!("a list or a dict"),
        }
        self.f.big = big;
    }

    /// A list of numbers of `form` into t[r], made once they are worked out, but for the many of a big one.
    fn made_of(&mut self, items: &'a [Expr], form: u16, r: usize) {
        let (n, p, ty) = (items.len(), self.new_p(), known::c_type(form));
        let ahead: Vec<String> = items[..if self.f.big { 0 } else { n }]
            .iter()
            .map(|x| {
                let v = self.num(x, form);
                self.f.sp = r + 1;
                self.load(form, v)
            })
            .collect();
        self.line(format!("{{ List *l = v2_nums_of({}, {n}); V2_SET(t[{r}], T_LIST, o, &l->h); p[{p}] = V2_NUMS(l); }}", known::parts(form).0));
        for (k, x) in items.iter().enumerate() {
            let v = ahead.get(k).cloned().unwrap_or_else(|| self.num(x, form));
            self.f.sp = r + 1;
            self.line(format!("(({ty} *)p[{p}])[{k}] = {v};"));
        }
        self.line(format!("((List *)t[{r}].o)->len = {n};"));
    }

    /// A list into t[r], or a dict (`dict`: what else its C sets), whose `items` have keys. The numbers it begins with
    /// are worked out before it is made. Each value goes straight to its place, as nothing else reaches the new one
    /// yet, and is counted before one is made that can fail.
    fn made(&mut self, items: Vec<(Option<&DictKey>, &'a Expr)>, r: usize, dict: Option<&str>) {
        let (n, p, big) = (items.len(), self.new_p(), self.f.big);
        let mut ahead = Vec::new();
        for (_, x) in &items[..if big { 0 } else { n }] {
            match self.direct(x) {
                Some(kind) => ahead.push(Some((kind, self.num(x, kind)))),
                None if weigh(x).1 => ahead.push(None),
                None => break,
            }
        }
        self.line(match dict {
            Some(named) => format!("{{ Dict *d = v2_dict_{}({n}); {named}V2_SET(t[{r}], T_DICT, o, &d->h); p[{p}] = (V *)d->e; }}", if big { "sized" } else { "of" }),
            None => format!("{{ List *l = v2_list_{}({n}); V2_SET(t[{r}], T_LIST, o, &l->h); p[{p}] = l->items; }}", if big { "new" } else { "of" }),
        });
        let count = |k: usize| match dict {
            Some(_) => format!("{{ Dict *d = (Dict *)t[{r}].o; d->n = d->used = {k}; }}"),
            None => format!("((List *)t[{r}].o)->len = {k};"),
        };
        let mut counted = 0;
        for (k, (key, x)) in items.into_iter().enumerate() {
            let to = if dict.is_some() { format!("V2_ENT(p[{p}], {k}).v") } else { format!("p[{p}][{k}]") };
            if let Some(Some((kind, v))) = ahead.get(k) {
                self.line(known::boxed(&to, *kind, v));
            } else {
                if counted < k && !weigh(x).1 {
                    self.line(count(k));
                    counted = k;
                }
                self.put(x, &to);
            }
            if let Some(DictKey::Str(s, _)) = key {
                let sym = self.s(s);
                self.line(format!("V2_ENT(p[{p}], {k}).k = {sym};"));
            }
            self.f.sp = r + 1;
        }
        if counted < n {
            self.line(count(n));
        }
    }

    /// A dict literal of many entries, or whose keys aren't all plain, into t[r].
    fn dict(&mut self, entries: &'a [(DictKey, Expr)], r: usize) {
        let plain = plain_keys(entries);
        self.line(format!("V2_SET(t[{r}], T_DICT, o, &v2_dict_sized({})->h);", if plain { entries.len() } else { 0 }));
        for (k, x) in entries {
            if let (DictKey::Str(s, _), true) = (k, plain) {
                let sym = self.s(s);
                let v = self.expr(x);
                self.line(format!("v2_dict_add((Dict *)t[{r}].o, {sym}, t[{v}]); t[{v}].t = T_NULL;"));
                self.f.sp = r + 1;
                continue;
            }
            let key = self.alloc();
            match k {
                DictKey::Str(s, _) => {
                    let sym = self.s(s);
                    self.line(format!("V2_LIT(t[{key}], T_STR, {sym});"));
                }
                DictKey::Computed(ke) => {
                    self.expr_into(ke, key);
                    let site = self.site(ke.span);
                    self.stop(format!("t[{key}].t != T_STR"), format!("v2_fail_at({site}, \"TypeError\", \"dict keys must be str, got %s\", v2_type_name(t[{key}]))"));
                }
            }
            let v = self.expr(x);
            self.line(format!("v2_dict_put((Dict *)t[{r}].o, (Str *)t[{key}].o, t[{v}]); t[{key}].t = T_NULL; t[{v}].t = T_NULL;"));
            self.f.sp = r + 1;
        }
    }

    /// A list or dict whose values are all written out (`weigh`) as data: its C type and initializer.
    fn object(&mut self, e: &Expr) -> (&'static str, String) {
        match &e.kind {
            ExprKind::List(items) => {
                let n = items.len();
                let (form, all) = match self.typed.form(e) {
                    Some(form) => {
                        // (A float's bits: C has no way to write every one of them as a constant.)
                        let ty = if form == infer::FLOAT { "uint64_t" } else { known::c_type(form) };
                        let all = items.iter().map(|x| match &x.kind {
                            ExprKind::Float(x) => format!("0x{:x}", x.to_bits()),
                            _ => number(x).expect("a number").value,
                        });
                        (known::parts(form).0, format!("V2_HIDE((({ty}[]){{{}}}))", all.collect::<Vec<_>>().join(", ")))
                    }
                    None => ("0", format!("(V[]){{{}}}", items.iter().map(|x| self.data(x)).collect::<Vec<_>>().join(", "))),
                };
                ("List", format!("{{{{V2_IMMORTAL, {{{{.kind = T_LIST, .form = {form}}}}}}}, {n}, {n}, {}}}", if n == 0 { "NULL".into() } else { all }))
            }
            ExprKind::Dict(entries) => {
                let mut all = Vec::new();
                for (k, x) in entries {
                    let DictKey::Str(k, _) = k else { unreachable!("a plain key") };
                    all.push(format!("{{{}, {}}}", self.s(k), self.data(x)));
                }
                let (n, named) = (all.len(), named(entries) as u8);
                let all = if n == 0 { "NULL".into() } else { format!("(DEnt[]){{{}}}", all.join(", ")) };
                ("Dict", format!("{{{{V2_IMMORTAL, T_DICT}}, {n}, {n}, {n}, {named}, 0, {all}, NULL}}"))
            }
            _ => unreachable!("a list or a dict"),
        }
    }

    /// The initializer of a `V`: a value that is written out.
    fn data(&mut self, e: &Expr) -> String {
        let obj = |tag: &str, o: String| format!("{{.w = {tag}, .o = (Obj *){o}}}");
        match &e.kind {
            ExprKind::Str(s) => obj("T_STR", self.s(s)),
            ExprKind::Bytes(b) => obj("T_BYTES", self.bytes(b)),
            ExprKind::Float(x) => format!("{{.w = T_FLOAT, .i = 0x{:x}}}", x.to_bits()),
            ExprKind::List(_) | ExprKind::Dict(_) => {
                let (ty, init) = self.object(e);
                obj(if ty == "List" { "T_LIST" } else { "T_DICT" }, format!("&({ty}){init}"))
            }
            _ => {
                let NumCode { tag, value, .. } = number(e).expect("a number, a bool or null");
                format!("{{.w = {tag}, .i = {value}}}")
            }
        }
    }

    /// `e`'s value in a new temporary, its index; the ones above it are free again.
    fn expr(&mut self, e: &'a Expr) -> usize {
        let r = self.alloc();
        self.expr_into(e, r);
        self.f.sp = r + 1;
        r
    }

    /// `e`'s value into t[r], which is free (null) and below every temporary `e` uses.
    fn expr_into(&mut self, e: &'a Expr, r: usize) {
        let env = self.env();
        if self.direct(e).is_some() {
            self.fill(e, &format!("t[{r}]"), "", |_, _| unreachable!("a number"));
            self.f.sp = r + 1;
            return;
        }
        match &e.kind {
            ExprKind::Bytes(b) => {
                let sym = self.bytes(b);
                self.line(format!("V2_LIT(t[{r}], T_BYTES, {sym});"));
            }
            ExprKind::Name(_, Loc::Slot { hops, index }) if self.typed.declared(e) => {
                let from = self.place(*hops, *index).lvalue(*index);
                self.line(format!("v2_copy(&{from}, &t[{r}]);"));
            }
            ExprKind::Name(n, loc) => self.name(n, *loc, e.span, r),
            ExprKind::FStr(parts) => {
                self.kept(|s| s.fstring(parts, r));
                self.f.sp = r + 1;
            }
            ExprKind::Null | ExprKind::Bool(_) | ExprKind::Int(_) | ExprKind::Float(_) | ExprKind::Str(_) | ExprKind::List(_) | ExprKind::Dict(_) => self.literal(e, r),
            ExprKind::Unary(op, span, x) => {
                self.expr_into(x, r);
                match op {
                    UnOp::Not => self.line(format!("{{ int b = !v2_truth(&t[{r}]); V2_SET(t[{r}], T_BOOL, i, b); }}")),
                    UnOp::Neg => {
                        let site = self.null_site(*span, None, null_source(self.sm, x));
                        self.check(format!("v2_neg(&t[{r}], {site}, &t[{r}])"));
                    }
                }
            }
            ExprKind::Binary(op, span, a, b) => {
                let fast = self.num_code(e);
                for n in &fast {
                    self.line(format!("if ({}) {} else", n.guard, n.set(&format!("t[{r}]"))));
                }
                self.line("{");
                let general = self.f.general;
                self.f.general |= !fast.is_empty();
                self.expr_into(a, r);
                self.f.sp = r + 1;
                let y = self.expr(b);
                let site = self.site(*span);
                let (ha, hb) = (self.null_hint(a), self.null_hint(b));
                self.check(format!("v2_bin({}, &t[{r}], &t[{y}], {site}, {ha}, {hb}, &t[{r}])", op_name(*op)));
                self.f.general = general;
                self.line("}");
            }
            ExprKind::And(a, b) | ExprKind::Or(a, b) => {
                let end = self.label();
                self.expr_into(a, r);
                self.f.sp = r + 1;
                let test = if matches!(e.kind, ExprKind::And(..)) { "!" } else { "" };
                self.line(format!("if ({test}v2_yes(&t[{r}])) goto {end};"));
                self.line(format!("v2_rel(&t[{r}]);"));
                self.expr_into(b, r);
                self.put_label(&end);
            }
            ExprKind::Coalesce(a, b) => {
                let end = self.label();
                self.expr_into(a, r);
                self.f.sp = r + 1;
                self.line(format!("if (t[{r}].t != T_NULL) goto {end};"));
                self.expr_into(b, r);
                self.put_label(&end);
            }
            ExprKind::Ternary(c, a, b) => {
                let (other, end) = (self.label(), self.label());
                self.branch(c, false, &other);
                self.expr_into(a, r);
                self.line(format!("goto {end};"));
                self.put_label(&other);
                self.f.sp = r + 1;
                self.expr_into(b, r);
                self.put_label(&end);
            }
            ExprKind::Call { .. } | ExprKind::Index { .. } | ExprKind::Slice { .. } | ExprKind::Member { .. } => self.chain(e, r, None),
            ExprKind::OptChain(x) => {
                let short = self.label();
                self.chain(x, r, Some(&short));
                self.put_label(&short);
            }
            ExprKind::Func(d) => {
                let fsym = self.func(d);
                self.line(format!("t[{r}] = v2_closure({fsym}, {env});"));
            }
            ExprKind::Block(b) => self.block(b, true, r),
        }
        self.f.sp = r + 1;
        self.sure(e, &format!("t[{r}]"));
    }

    /// Debug builds: a test that `to`, which holds `e`'s value, is of a kind the build proved (23.2).
    fn sure(&mut self, e: &Expr, to: &str) {
        self.sure_kinds(self.typed.kinds(e), self.typed.item_kinds(e), e.span, to);
    }

    fn sure_kinds(&mut self, kinds: u16, items: u16, at: Span, to: &str) {
        if cfg!(debug_assertions) && (kinds, items) != (infer::ALL, infer::ALL) {
            let at = self.c_place(at);
            self.line(format!("v2_sure(&{to}, {kinds:#x}, {items:#x}, {at});"));
        }
    }

    /// A place of the program as a C text, for a debug build's checks.
    fn c_place(&self, at: Span) -> String {
        c_string(format!("{}:{}:{}", self.sm.file(at.file).display, at.line, at.col).as_bytes())
    }

    /// A block reached (12.1), by the runtime the program carries (23.6): what comes before its
    /// args, the args in source order, then the block with them; its value into t[r] (null for
    /// a statement). The by-name context is for 4.4's hint, which asks what a name is here.
    fn block(&mut self, b: &'a EngineBlock, want_value: bool, r: usize) {
        let (file, offset) = (b.unit_id.file.0, b.unit_id.offset);
        let site = self.site(b.tag.span);
        let mut over = None;
        if !b.args.is_empty() {
            self.check(format!("v2_block_begin({file}, {offset}, {site}, &t[{r}])"));
            // A definition block reached before: its args aren't evaluated, and it is null. One
            // whose arg fails keeps that error as its own (12.1 step 4).
            if b.directives.exports.is_some() {
                let (l, failed) = (self.label(), self.label());
                self.line(format!("if (!t[{r}].i) {{ t[{r}].t = T_NULL; goto {l}; }}"));
                over = Some((l, failed.clone(), std::mem::replace(&mut self.f.err, failed)));
            }
        }
        let base = self.f.sp;
        for _ in &b.args {
            self.alloc();
        }
        for (k, (_, x)) in b.args.iter().enumerate() {
            self.expr_into(x, base + k);
            self.f.sp = base + b.args.len();
        }
        if let Some((_, _, outer)) = &over {
            self.f.err = outer.clone();
        }
        // (A scope with a block in it is a frame.)
        debug_assert!(self.f.scopes.iter().all(|s| matches!(s, Sc::Heap(_))));
        let env = self.env();
        self.check(format!("v2_block({file}, {offset}, &t[{base}], {}, {}, {site}, {env}, &t[{r}])", b.args.len(), want_value as i32));
        if let Some((l, failed, outer)) = over {
            self.line(format!("goto {l};"));
            self.line(format!("{failed}:; v2_block_failed({file}, {offset}, {site}); goto {outer};"));
            self.line(format!("{l}:;"));
        }
    }

    fn name(&mut self, n: &Rc<str>, loc: Loc, span: Span, r: usize) {
        let ns = self.name_site(n, span);
        let ctx = self.by_name();
        let lookup = format!("v2_lookup_r({ctx}, {ns}, &t[{r}])");
        match loc {
            Loc::Slot { hops, index } => {
                let lv = self.place(hops, index).lvalue(index);
                self.check(format!("v2_rget(&{lv}, &t[{r}]) && {lookup}"));
            }
            Loc::Builtin(i) => {
                let c = self.builtin_c[BUILTINS[i as usize].name];
                self.line(format!("t[{r}] = v2_builtins->s[{c}]; v2_inc(t[{r}]);"));
            }
            Loc::Unresolved => self.check(lookup),
        }
    }

    /// The general code follows, run when the test `fast` is false; its `end_slow` takes what this
    /// gives.
    fn begin_slow(&mut self, fast: &Option<String>) -> bool {
        if let Some(test) = fast {
            self.line(format!("if (!({test})) {{"));
        }
        let slow = self.f.slow;
        self.f.slow |= fast.is_some();
        slow
    }

    fn end_slow(&mut self, fast: &Option<String>, slow: bool) {
        self.f.slow = slow;
        if fast.is_some() {
            self.line("}");
        }
    }

    /// `x[i]`, `x[k]` or `d.name` with `x` what a `spot` finds, read without a copy of what `x`
    /// holds: the C test that does it into the place `to`, false when the general code is to run. None
    /// for other shapes, and inside such a general code.
    fn at_code(&mut self, obj: &Expr, key: Result<&Expr, &str>, to: &str) -> Option<String> {
        if self.f.slow {
            return None;
        }
        let mut g = Guard::default();
        self.kept(|s| {
            let o = s.spot(obj, &mut g)?;
            let read = match key {
                Err(name) => s.key_read(&o, name, to, &mut g),
                Ok(Expr { kind: ExprKind::Str(text), .. }) => s.key_read(&o, text, to, &mut g),
                Ok(i @ Expr { kind: ExprKind::Name(..), .. }) if s.typed.kinds(i) != infer::INT => format!("v2_at_name({o}, {}, &{to})", s.spot(i, &mut g)?),
                Ok(i) => {
                    let (i, false) = s.int_expr(i, &mut g)? else { return None };
                    format!("v2_at({o}, {i}, &{to})")
                }
            };
            g.add(read);
            Some(g.text())
        })
    }

    fn key_read(&mut self, o: &str, k: &str, to: &str, g: &mut Guard) -> String {
        let find = format!("v2_slot({o}, {}", self.s(k));
        format!("v2_at_slot({find}, {}), &{to})", self.key_at(&find, g))
    }

    /// `t[r].name(args)`, into `t[r]`, where what `obj` gives is already.
    fn method_on(&mut self, r: usize, obj: &Expr, name: &Name, args: &'a [Arg]) {
        let f = self.alloc();
        let m = self.f.methods;
        self.f.methods += 1;
        let s = self.s(&name.text);
        let site = self.site(name.span);
        let input = matches!(&obj.kind, ExprKind::Call { callee, .. } if matches!(&callee.kind, ExprKind::Name(n, _) if &**n == "input")) as i32;
        let places = method_places(&name.text);
        let at = if places >> 32 == 255 { self.key_at("", &mut Guard::default()) } else { "NULL".into() };
        self.check(format!("v2_target(&t[{r}], {places:#x}, {at}, {s}, {site}, {input}, &t[{f}], &M[{m}])"));
        if args.iter().any(|a| matches!(a, Arg::Spread(_))) {
            let (list, named, names) = self.arg_lists(args);
            self.check(format!("v2_call_method_lists(&t[{r}], &t[{f}], M[{m}], &t[{list}], &t[{named}], {names}, {site}, &t[{r}])"));
        } else {
            let (n, nn, names) = self.arg_block(args);
            let done = match (&*name.text, n, nn) {
                ("push", 1, 0) => format!("!v2_push(&t[{r}], &t[{}]) && ", f + 1),
                ("get", 1 | 2, 0) => format!("!v2_got(&t[{r}], M[{m}], &t[{}], {n}) && ", f + 1),
                _ => String::new(),
            };
            self.check(format!("{done}v2_call_method(&t[{r}], &t[{f}], M[{m}], {n}, {nn}, {names}, {site}, &t[{r}])"));
        }
    }

    fn chain(&mut self, e: &'a Expr, r: usize, short: Option<&str>) {
        if short.is_none() && self.known_item(e) {
            self.read_item(e, &format!("t[{r}]"));
            self.f.sp = r + 1;
            return;
        }
        if self.known_call(e, &format!("t[{r}]"), short.is_some()) || short.is_none() && self.char_of(e, &format!("t[{r}]")) {
            return;
        }
        match &e.kind {
            ExprKind::Member { obj, name, optional } => {
                let fast = self.at_code(obj, Err(&name.text), &format!("t[{r}]"));
                let slow = self.begin_slow(&fast);
                self.chain(obj, r, short);
                self.f.sp = r + 1;
                if *optional {
                    let to = short.expect("a ?. is inside an OptChain");
                    self.line(format!("if (t[{r}].t == T_NULL) goto {to};"));
                }
                let s = self.s(&name.text);
                let site = self.site(name.span);
                self.check(format!("v2_member(&t[{r}], {s}, {site}, &t[{r}])"));
                self.end_slow(&fast, slow);
            }
            ExprKind::Index { obj, index, bracket } => {
                let fast = self.at_code(obj, Ok(index), &format!("t[{r}]"));
                let slow = self.begin_slow(&fast);
                self.chain(obj, r, short);
                self.f.sp = r + 1;
                let k = self.expr(index);
                let site = self.site(*bracket);
                let (nh, flags) = (self.hint(index_null_hint(self.sm, obj)), index_flags(obj));
                self.check(format!("v2_index(&t[{r}], &t[{k}], {site}, {nh}, {flags}, &t[{r}])"));
                self.end_slow(&fast, slow);
            }
            ExprKind::Slice { obj, lo, hi, bracket } => {
                self.chain(obj, r, short);
                self.f.sp = r + 1;
                let bound = |g: &mut Self, x: &'a Option<Box<Expr>>| match x {
                    Some(x) => g.expr(x),
                    None => {
                        let k = g.alloc();
                        g.line(format!("t[{k}].t = T_EMPTY;"));
                        k
                    }
                };
                let a = bound(self, lo);
                let b = bound(self, hi);
                let site = self.site(*bracket);
                self.check(format!("v2_slice(&t[{r}], &t[{a}], &t[{b}], {site}, &t[{r}])"));
            }
            ExprKind::Call { callee, args, paren } => {
                if let ExprKind::Member { obj, name, optional } = &callee.kind {
                    // r.name(args): the receiver, then what is called, then the arguments (5.7).
                    self.chain(obj, r, short);
                    self.f.sp = r + 1;
                    if *optional {
                        let to = short.expect("a ?. is inside an OptChain");
                        self.line(format!("if (t[{r}].t == T_NULL) goto {to};"));
                    }
                    self.method_on(r, obj, name, args);
                } else if let Some(c) = self.plain_builtin(callee, args) {
                    self.f.sp = r;
                    let (n, _, _) = self.arg_block(args);
                    let site = self.site(callee.span);
                    let ExprKind::Name(f, _) = &callee.kind else { unreachable!("a builtin's name") };
                    self.check(match (&**f, n) {
                        ("max" | "min", 2) => format!("!v2_most(&t[{r}], {}) && v2_call_builtin({c}, &t[{r}], {n}, {site}, &t[{r}])", (&**f == "max") as u8),
                        ("range", _) if self.typed.packs(e).is_some() => format!("v2_range_ints(&t[{r}], {n}, {site}, &t[{r}])"),
                        _ => format!("v2_call_builtin({c}, &t[{r}], {n}, {site}, &t[{r}])"),
                    });
                } else {
                    self.chain(callee, r, short);
                    self.f.sp = r + 1;
                    self.call_args(r, callee, args, Some(*paren), r);
                }
                if let Some(form) = self.typed.packs(e) {
                    self.line(format!("v2_pack(&t[{r}], {});", known::parts(form).0));
                }
            }
            _ => self.expr_into(e, r),
        }
        self.f.sp = r + 1;
    }

    /// The call of t[c], whose callee is `callee`, with `args`, into t[out] (5.7).
    fn call_args(&mut self, c: usize, callee: &'a Expr, args: &'a [Arg], paren: Option<Span>, out: usize) {
        // The caret goes at the callee's name, else at the `(` (2.2).
        let at = match (&callee.kind, paren) {
            (ExprKind::Name(..), _) | (_, None) => callee.span,
            (_, Some(p)) => p,
        };
        let site = self.site(at);
        if let ExprKind::Name(n, _) = &callee.kind {
            if BUILTINS.iter().any(|b| b.name == &**n) {
                let ns = self.name_site(n, callee.span);
                self.check(format!("v2_hidden_builtin(&t[{c}], {ns}, {site})"));
            }
        }
        self.f.sp = c + 1;
        let comma = self.comma_hint(args);
        let call = if args.iter().any(|a| matches!(a, Arg::Spread(_))) {
            let (list, named, names) = self.arg_lists(args);
            format!("v2_call_lists(&t[{c}], &t[{list}], &t[{named}], {names}, {site}, &t[{out}])")
        } else {
            let (n, nn, names) = self.arg_block(args);
            format!("v2_call(&t[{c}], {n}, {nn}, {names}, {site}, &t[{out}])")
        };
        match comma {
            // `sleep(0,5)`: a builtin given more arguments than it takes, as a decimal comma
            // writes them (2.4).
            Some(h) => {
                let err = self.f.err.clone();
                self.line(format!("{{ int cc = v2_comma_candidate(t[{c}], {}); if ({call}) {{ if (cc) v2_comma_hint({h}); goto {err}; }} }}", args.len()));
            }
            None => self.check(call),
        }
    }

    /// The hint for a call whose number literals are written with a comma and no space between
    /// them (`sleep(0,5)`, `len(1,500)`), as a run finds it.
    fn comma_hint(&mut self, args: &[Arg]) -> Option<usize> {
        crate::syntax::lexer::decimal_comma_args(self.sm, args).map(|h| self.hint(h))
    }

    /// The arguments into the temporaries after the current top: positional ones first, then the
    /// named ones, each evaluated in source order (5.7).
    fn arg_block(&mut self, args: &'a [Arg]) -> (usize, usize, String) {
        let npos = args.iter().filter(|a| matches!(a, Arg::Pos(_))).count();
        let nnamed = args.len() - npos;
        let base = self.f.sp;
        for _ in 0..args.len() {
            self.alloc();
        }
        let (mut p, mut q) = (base, base + npos);
        let mut names = Vec::new();
        for a in args {
            match a {
                Arg::Pos(x) => {
                    self.expr_into(x, p);
                    p += 1;
                }
                Arg::Named(n, x) => {
                    self.expr_into(x, q);
                    names.push(n.text.clone());
                    q += 1;
                }
                Arg::Spread(_) => unreachable!("no spread here"),
            }
            self.f.sp = base + args.len();
        }
        let names = self.name_array(names);
        (npos, nnamed, names)
    }

    /// The arguments as two lists, for a call with `...xs` (5.7).
    fn arg_lists(&mut self, args: &'a [Arg]) -> (usize, usize, String) {
        let list = self.alloc();
        let named = self.alloc();
        self.line(format!("V2_SET(t[{list}], T_LIST, o, &v2_list_new(0)->h); V2_SET(t[{named}], T_LIST, o, &v2_list_new(0)->h);"));
        let mut names = Vec::new();
        for a in args {
            let v = self.alloc();
            match a {
                Arg::Pos(x) => {
                    self.expr_into(x, v);
                    self.line(format!("v2_list_add((List *)t[{list}].o, t[{v}]); t[{v}].t = T_NULL;"));
                }
                Arg::Named(n, x) => {
                    self.expr_into(x, v);
                    names.push(n.text.clone());
                    self.line(format!("v2_list_add((List *)t[{named}].o, t[{v}]); t[{v}].t = T_NULL;"));
                }
                Arg::Spread(x) => {
                    self.expr_into(x, v);
                    let site = self.site(x.span);
                    self.check(format!("v2_spread(&t[{list}], &t[{v}], {site})"));
                }
            }
            self.f.sp = named + 1;
        }
        let names = self.name_array(names);
        (list, named, names)
    }
}

/// The functions' C in files of about the same size, one per core: the biggest piece first into
/// the smallest file.
fn split(mut chunks: Vec<String>) -> Vec<String> {
    let total: usize = chunks.iter().map(String::len).sum();
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let n = cores.min(total.div_ceil(SPLIT / 2)).max(1);
    chunks.sort_by_key(|c| std::cmp::Reverse(c.len()));
    let mut files = vec![String::new(); n];
    for c in chunks {
        let smallest = files.iter_mut().min_by_key(|f| f.len()).expect("a file");
        smallest.push_str(&c);
    }
    files.retain(|f| !f.is_empty());
    files
}

/// The most stack one call of a function's general code takes: its arrays (`locals`), with room
/// for the rest of its frame and the runtime's call path (`v2_call`).
fn frame_bytes(f: &Fun) -> usize {
    let on_stack = |n: usize| if n > BIG_TEMPS { 0 } else { n.max(1) };
    16 * (on_stack(f.max_t) + on_stack(f.max_l) + f.lent.len()) + 8 * (f.max_f.max(1) + f.objects.len()) + 48 * f.max_iters + 16 * f.max_ranges + 8 * (f.max_q + f.max_p + f.max_x + f.methods + f.numbers.len()) + 4 * f.pks + 4096
}

/// `file`'s folder relative to `entry`'s, as a built program's `script_dir()` adds it to its own
/// folder (`""`, `fixtures`, `../lib`; DOCS 15.1).
fn relative_dir(entry: &Path, file: &Path) -> String {
    use std::path::Component;
    let parts = |p: &Path| -> Vec<String> { p.parent().map(|d| d.components().filter(|c| matches!(c, Component::Normal(_))).map(|c| c.as_os_str().to_string_lossy().into_owned()).collect()).unwrap_or_default() };
    let (a, b) = (parts(entry), parts(file));
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut out: Vec<String> = std::iter::repeat_n("..".to_string(), a.len() - common).collect();
    out.extend(b[common..].iter().cloned());
    out.join("/")
}

