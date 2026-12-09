//! Native code (INTERNALS 5.14, roadmap 9.5): a function or a loop that works only on numbers,
//! bools and null, once it runs often, is translated to C for the types its values have, compiled
//! by the system's C compiler in the background, cached in `~/.v2/cache/native`, and run from
//! its `Native` op on later runs. Native code works on copies: what it would do that V2 would
//! raise or can't be sure of (an overflow, a division by zero, a call too deep) makes it give up
//! with nothing written back (a bail), and the VM runs on from the same op, as if it never ran.

pub(crate) mod gen;

use std::cell::{Cell, RefCell};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::vm::Code;
use super::Interp;
use crate::runtime::env::{self, Env};
use crate::runtime::value::{Callable, Value};
use gen::{Refuse, SlotTy, Ty, Unit};

/// Runs of a `Native` op before native code is looked for: a function's calls, a loop's turns.
const HOT: i64 = 1000;
/// Runs between looks while its code compiles, or when nothing could run.
const POLL: i64 = 1000;
/// Not again this run.
const NEVER: i64 = i64::MAX;
/// Sets of types met at one entry, each with its own native code, before it gives up.
const MAX_SPECS: usize = 4;
/// Bails of one native code before it isn't entered again.
const MAX_BAILS: u32 = 3;
/// Compilers running at once.
const MAX_JOBS: usize = 2;
/// The compiler's flags: exact IEEE doubles (no fused multiply-add), `pow` called as V2 calls it.
const FLAGS: &[&str] = &["-O2", "-std=gnu11", "-fPIC", "-shared", "-ffp-contract=off", "-fno-builtin-pow", "-w"];

/// Where a `Native` op may start native code: its place, the ops that code may run (`lo..=hi`),
/// the runs left before the next look (machine code counts it down too), and the native code
/// made for each set of types its values had there.
pub(crate) struct Entry {
    pub(super) countdown: Cell<i64>,
    pc: u32,
    lo: u32,
    hi: u32,
    misses: Cell<u32>,
    specs: RefCell<Vec<Spec>>,
}

impl Entry {
    pub(super) fn new(pc: u32, lo: u32, hi: u32) -> Entry {
        let first = match mode() {
            Mode::Off => NEVER,
            Mode::Now => 1,
            Mode::On => HOT,
        };
        Entry { countdown: Cell::new(first), pc, lo, hi, misses: Cell::new(0), specs: RefCell::new(Vec::new()) }
    }
}

struct Spec {
    unit: Unit,
    state: Status,
    bails: u32,
}

enum Status {
    /// Not looked for in the cache yet.
    New,
    /// Waiting for a compiler (`MAX_JOBS` run at once).
    Queued,
    Compiling(Arc<Job>),
    Ready(Run),
    /// None to run: it failed to compile or load, or bailed too often.
    Dead,
}

/// A unit's entry, `v2n_entry` (gen.rs): the window's touched registers in and out, `Cx`;
/// 0 for a bail, else 2 + the exit taken.
type Run = unsafe extern "C" fn(*mut u64, *mut Cx) -> i32;

/// gen.rs `PRELUDE`'s `Cx`: the outer names' values, the calls native code may make, the lowest
/// address its stack may reach, what it made and left (5.1's counts), a return's value, whether
/// it bailed.
#[repr(C)]
struct Cx {
    g: *mut u64,
    depth: i64,
    floor: usize,
    made: u64,
    ticks: u64,
    ret: u64,
    bail: i32,
}

/// A compile running in a helper: 0 while it runs, then 1 built or 2 failed (its compiler's
/// message kept for debug builds).
struct Job {
    state: AtomicU8,
    error: Mutex<String>,
}

static JOBS: AtomicUsize = AtomicUsize::new(0);

/// The run's native code: the C compiler (looked up once), the libraries loaded (kept for the
/// run), and buffers for a unit's registers and outer names.
#[derive(Default)]
pub(crate) struct State {
    cc: Option<Option<Vec<OsString>>>,
    libs: Vec<libloading::Library>,
    r: Vec<u64>,
    g: Vec<u64>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Off,
    On,
    /// Debug builds' `V2_TEST_NATIVE=now`: native code made at an op's first run, compiled before
    /// it goes on, so every test can run it.
    Now,
}

fn mode() -> Mode {
    static MODE: std::sync::OnceLock<Mode> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| {
        if !cfg!(target_os = "linux") {
            return Mode::Off;
        }
        if cfg!(debug_assertions) {
            if std::env::var_os("V2_TEST_NO_NATIVE").is_some() {
                return Mode::Off;
            }
            if std::env::var_os("V2_TEST_NATIVE").is_some_and(|v| v == "now") {
                return Mode::Now;
            }
        }
        Mode::On
    })
}

/// `~/.v2/cache/native`, made if missing; `None` without a usable home folder (no native code).
fn dir() -> Option<PathBuf> {
    let home = crate::config::home_dir().filter(|h| h.is_dir())?;
    let d = home.join(".v2").join("cache").join("native");
    std::fs::create_dir_all(&d).ok()?;
    Some(d)
}

/// The library for a unit's C: named by the hash of the C and the flags.
fn library_path(dir: &Path, source: &str) -> PathBuf {
    let mut text = FLAGS.join(" ");
    text.push('\n');
    text.push_str(source);
    let key = crate::build::cache::sha256_hex(text.as_bytes());
    dir.join(format!("n-{}.so", &key[..32]))
}

/// The `Native` ops a compile made (compile.rs `finish`): those native code may start from kept,
/// each with its entry; all taken out when native code is off.
pub(super) fn plan(ops: &mut Vec<super::vm::Op>, handlers: &mut [(u32, u16)], at: &[usize], nregs: &mut u16) -> Box<[Entry]> {
    gen::plan(ops, handlers, at, nregs, mode() != Mode::Off).into_iter().map(|(pc, lo, hi)| Entry::new(pc, lo, hi)).collect()
}

impl Interp {
    /// A `Native` op whose countdown ran out (vm.rs): native code for the values here run, if
    /// there is some; the op to go on at (an exit's, or `to`, the `Ret` of `dst`, which holds
    /// what the code returned), or `None` for the next op.
    #[cold]
    #[inline(never)]
    pub(super) fn native_entry(&mut self, code: &Code, base: usize, captured: &Env, e: u16, dst: u16, to: u32) -> Option<u32> {
        let entry = &code.natives[e as usize];
        entry.countdown.set(POLL);
        // A collection may run where a scope is left (5.1); native code leaves them without it.
        if crate::engines::process::interrupted() || env::gc_active() {
            return None;
        }
        let window = base..base + code.nregs as usize;
        let mut specs = entry.specs.borrow_mut();
        let k = match specs.iter().position(|s| matches(&s.unit, &self.vm.regs[window.clone()], captured)) {
            Some(k) => k,
            None => {
                if specs.len() >= MAX_SPECS {
                    entry.countdown.set(NEVER);
                    return None;
                }
                match gen::unit(code, entry.pc as usize, entry.lo as usize, entry.hi as usize, &self.vm.regs[window.clone()], captured) {
                    Ok(unit) => {
                        // An outer name it assigns that is a constant: the VM's error.
                        let state = if matches(&unit, &self.vm.regs[window.clone()], captured) { Status::New } else { Status::Dead };
                        specs.push(Spec { unit, state, bails: 0 });
                        specs.len() - 1
                    }
                    Err(Refuse::Never) => {
                        entry.countdown.set(NEVER);
                        return None;
                    }
                    Err(Refuse::Types) => {
                        // Other types may come: looked at less and less often.
                        let m = entry.misses.get() + 1;
                        entry.misses.set(m);
                        entry.countdown.set(if m > 8 { NEVER } else { POLL << m });
                        return None;
                    }
                }
            }
        };
        let spec = &mut specs[k];
        match &spec.state {
            // Still compiling: looked at again later, cheaply.
            Status::Compiling(job) if job.state.load(Ordering::Acquire) == 0 => return None,
            Status::Queued if JOBS.load(Ordering::Acquire) >= MAX_JOBS => return None,
            Status::New | Status::Queued | Status::Compiling(_) => spec.state = self.native_ready(&spec.unit, std::mem::replace(&mut spec.state, Status::Dead)),
            _ => {}
        }
        let Status::Ready(run) = spec.state else {
            if let Status::Dead = spec.state {
                entry.countdown.set(POLL << 4);
            }
            return None;
        };
        match self.native_run(code, base, captured, &spec.unit, run, dst, to) {
            Some(pc) => {
                // Ready: the next run goes native at once (a function's next call).
                entry.countdown.set(1);
                Some(pc)
            }
            None => {
                spec.bails += 1;
                if spec.bails >= MAX_BAILS {
                    spec.state = Status::Dead;
                }
                None
            }
        }
    }

    /// A unit's native code, if it can run now: from the cache, else compiled (in a helper, at
    /// most `MAX_JOBS` at once; in place under `V2_TEST_NATIVE=now`).
    fn native_ready(&mut self, unit: &Unit, state: Status) -> Status {
        let Some(dir) = dir() else { return Status::Dead };
        let path = library_path(&dir, &unit.source);
        match state {
            Status::Compiling(job) => match job.state.load(Ordering::Acquire) {
                0 => return Status::Compiling(job),
                1 => {}
                _ => {
                    if cfg!(debug_assertions) {
                        panic!("native code failed to compile: {}", job.error.lock().map(|e| e.clone()).unwrap_or_default());
                    }
                    let _ = std::fs::write(path.with_extension("failed"), b"");
                    return Status::Dead;
                }
            },
            _ if path.is_file() && crate::build::cache::elf_complete(&path) => {}
            // Its compile failed on an earlier run (an old compiler): not tried again.
            _ if path.with_extension("failed").exists() && mode() != Mode::Now => return Status::Dead,
            _ => {
                let Some(cc) = self.native_cc() else { return Status::Dead };
                if mode() == Mode::Now {
                    let job = Arc::new(Job { state: AtomicU8::new(0), error: Mutex::new(String::new()) });
                    compile(&cc, &dir, &path, &unit.source, &job);
                    if job.state.load(Ordering::Acquire) != 1 {
                        panic!("native code failed to compile: {}", job.error.lock().map(|e| e.clone()).unwrap_or_default());
                    }
                } else {
                    if crate::engines::process::interrupted() || JOBS.load(Ordering::Acquire) >= MAX_JOBS {
                        return Status::Queued;
                    }
                    JOBS.fetch_add(1, Ordering::AcqRel);
                    let job = Arc::new(Job { state: AtomicU8::new(0), error: Mutex::new(String::new()) });
                    let (j, source, p) = (job.clone(), unit.source.clone(), path.clone());
                    let started = crate::engines::process::spawn_helper(std::thread::Builder::new().name("v2-native".into()), move || {
                        compile(&cc, &dir, &p, &source, &j);
                        JOBS.fetch_sub(1, Ordering::AcqRel);
                    });
                    if started.is_err() {
                        JOBS.fetch_sub(1, Ordering::AcqRel);
                        return Status::Dead;
                    }
                    return Status::Compiling(job);
                }
            }
        }
        // SAFETY: a library this file's compile made: `v2n_entry` has `Run`'s signature, and
        // loading it runs no code of its own.
        let loaded = unsafe { libloading::Library::new(&path) }.and_then(|lib| {
            // SAFETY: as above.
            let run = unsafe { lib.get::<Run>(b"v2n_entry") }.map(|f| *f)?;
            Ok((lib, run))
        });
        match loaded {
            Ok((lib, run)) => {
                self.native.libs.push(lib);
                Status::Ready(run)
            }
            Err(_) => {
                // Damaged: the next run makes it again.
                let _ = std::fs::remove_file(&path);
                Status::Dead
            }
        }
    }

    /// The C compiler: the first of `cc`, `gcc`, `clang` on PATH (as `@c`'s candidates, 15.1, but
    /// with no probe to run: native code changes nothing a program sees), looked up once a run.
    fn native_cc(&mut self) -> Option<Vec<OsString>> {
        if self.native.cc.is_none() {
            let lookup = crate::engines::resolve::Lookup::from_env();
            let found = ["cc", "gcc", "clang"].iter().find_map(|n| crate::engines::resolve::first_program(n, &lookup));
            self.native.cc = Some(found.map(|p| vec![p.into_os_string()]));
        }
        self.native.cc.clone().flatten()
    }

    /// Native code run on copies of the window's touched registers and the outer names it
    /// uses: at an exit, what it changed written back and the op to go on at; `None` for a bail,
    /// with nothing changed.
    #[allow(clippy::too_many_arguments)]
    fn native_run(&mut self, code: &Code, base: usize, captured: &Env, unit: &Unit, run: Run, dst: u16, to: u32) -> Option<u32> {
        let mut r = std::mem::take(&mut self.native.r);
        r.clear();
        r.resize(code.nregs as usize, 0);
        for &(reg, t) in &unit.regs {
            r[reg as usize] = bits(self.vm.regs[base + reg as usize].as_ref(), t);
        }
        let mut g = std::mem::take(&mut self.native.g);
        g.clear();
        g.resize(unit.slots.len(), 0);
        for (k, s) in unit.slots.iter().enumerate() {
            if let SlotTy::Plain(t) = s.ty {
                g[k] = bits(env::read(captured, s.hops as u32, s.index as u32).as_ref(), t);
            }
        }
        // The calls the VM would allow (5.9: 10,000 less those in progress, and the stack each
        // compiled call is counted for, `VM_FRAME`, over what is in use and the VM's own calls);
        // and, as C frames can be bigger, the stack guard's own line, checked by each native call.
        let used = self.stack_base.saturating_sub(super::stack_here());
        let room = (self.stack_limit.saturating_sub(used) / super::vm::VM_FRAME).saturating_sub(self.vm.depth);
        let depth = super::MAX_CALLS.saturating_sub(self.active_calls()).min(room);
        let floor = self.stack_base.saturating_sub(self.stack_limit);
        let mut cx = Cx { g: g.as_mut_ptr(), depth: depth as i64, floor, made: 0, ticks: 0, ret: 0, bail: 0 };
        // SAFETY: `r` holds a value for each of the code's registers and `g` one for each of the
        // unit's outer names, as the unit's C reads and writes them.
        let rc = unsafe { run(r.as_mut_ptr(), &mut cx) };
        let out = if rc >= 2 {
            let exit = &unit.exits[rc as usize - 2];
            for (k, s) in unit.slots.iter().enumerate() {
                if let (true, SlotTy::Plain(t)) = (s.written, s.ty) {
                    // Checked when entered: declared, not a constant.
                    let _ = env::write(captured, s.hops as u32, s.index as u32, value(g[k], t));
                }
            }
            for &(reg, t) in &exit.regs {
                // What was there needs no drop (checked when entered).
                self.vm.regs[base + reg as usize] = match t {
                    Ty::Int | Ty::Float | Ty::Bool | Ty::Null => Some(value(r[reg as usize], t)),
                    _ => None,
                };
            }
            env::count_native(cx.made as usize, cx.ticks as u32);
            match exit.to {
                Some(pc) => Some(pc),
                None => {
                    self.vm.regs[base + dst as usize] = Some(value(cx.ret, exit.ret));
                    Some(to)
                }
            }
        } else {
            None
        };
        self.native.r = r;
        self.native.g = g;
        out
    }
}

/// Whether the values here are the ones `unit` was made for: each touched register's type, and
/// each outer name's (a function: the same declaration over the same frame), declared, and not
/// a constant where it is assigned.
fn matches(unit: &Unit, window: &[Option<Value>], captured: &Env) -> bool {
    unit.regs.iter().all(|&(r, t)| gen::ty_of(window[r as usize].as_ref()) == t)
        && unit.slots.iter().all(|s| {
            let Some(frame) = frame_at(captured, s.hops) else { return false };
            let slots = env::slots_at(frame, 0);
            let Some(Some(slot)) = slots.get(s.index as usize) else { return false };
            if s.written && slot.is_const {
                return false;
            }
            match s.ty {
                SlotTy::Plain(t) => gen::ty_of(Some(&slot.value)) == t,
                SlotTy::Func { decl, hops } => match &slot.value {
                    Value::Func(c) => match &**c {
                        Callable::Closure { decl: d, env, .. } => Rc::as_ptr(d) == decl && frame_at(captured, hops).is_some_and(|f| Rc::ptr_eq(f, env)),
                        _ => false,
                    },
                    _ => false,
                },
            }
        })
}

fn frame_at(env: &Env, hops: u16) -> Option<&Env> {
    let mut f = env;
    for _ in 0..hops {
        f = f.parent.as_ref()?;
    }
    Some(f)
}

/// A plain value as native code holds it.
fn bits(v: Option<&Value>, t: Ty) -> u64 {
    match (v, t) {
        (Some(Value::Int(n)), Ty::Int) => *n as u64,
        (Some(Value::Float(x)), Ty::Float) => x.to_bits(),
        (Some(Value::Bool(b)), Ty::Bool) => u64::from(*b),
        _ => 0,
    }
}

fn value(x: u64, t: Ty) -> Value {
    match t {
        Ty::Int => Value::Int(x as i64),
        Ty::Float => Value::Float(f64::from_bits(x)),
        Ty::Bool => Value::Bool(x != 0),
        _ => Value::Null,
    }
}

/// `source` compiled into `path`, through a folder of its own and a rename, so another run never
/// loads half a library; by a shell that outlives this run, so the cache fills even when the
/// program ends first.
fn compile(cc: &[OsString], dir: &Path, path: &Path, source: &str, job: &Job) {
    static MADE: AtomicUsize = AtomicUsize::new(0);
    let tmp = dir.join(format!("tmp-{}-{}", std::process::id(), MADE.fetch_add(1, Ordering::Relaxed)));
    let failed = |why: String| {
        if let Ok(mut e) = job.error.lock() {
            *e = why;
        }
        job.state.store(2, Ordering::Release);
    };
    if let Err(e) = std::fs::create_dir_all(&tmp).and_then(|()| std::fs::write(tmp.join("u.c"), source)) {
        let _ = std::fs::remove_dir_all(&tmp);
        return failed(format!("cannot write {}: {e}", tmp.display()));
    }
    let script = r#"d=$1; f=$2; shift 2; "$@" -o "$d/u.so" "$d/u.c" -lm && mv -f "$d/u.so" "$f"; s=$?; rm -rf "$d"; exit $s"#;
    let out = Command::new("/bin/sh")
        .arg("-c")
        .arg(script)
        .arg("sh")
        .arg(&tmp)
        .arg(path)
        .args(cc)
        .args(FLAGS)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(if cfg!(debug_assertions) { Stdio::piped() } else { Stdio::null() })
        .output();
    match out {
        Ok(o) if o.status.success() => job.state.store(1, Ordering::Release),
        Ok(o) => failed(String::from_utf8_lossy(&o.stderr).into_owned()),
        Err(e) => {
            let _ = std::fs::remove_dir_all(&tmp);
            failed(e.to_string())
        }
    }
}
