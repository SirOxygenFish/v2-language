//! Builtins and the `Out` writer (INTERNALS 5.10): DOCS 3.11.

use std::cmp::Ordering;
use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::rc::Rc;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::call::ParamSpec;
use super::error::{fail, flow, type_error, value_error, Exec, Flow};
use super::interp::Interp;
use super::methods::int_arg;
use super::ops::{binop, handle_hint, order};
use super::value::{float_str, quoted_text, DictMap, Str, Value};
use crate::codec::json;
use crate::engines::process::{self, stop_if_interrupted};
use crate::engines::resolve::{first_program, Lookup};
use crate::syntax::ast::BinOp;
use crate::syntax::span::{os_message, shown_path, Span};
use crate::sys;

pub type BuiltinFn = fn(&mut Interp, Vec<Value>, Span) -> Exec<Value>;

pub struct BuiltinDef {
    pub name: &'static str,
    pub params: &'static [ParamSpec],
    pub f: BuiltinFn,
}

/// Builtins that take positional arguments only: `range(start: 5)` would read as an end (5.10).
pub const POSITIONAL_ONLY: &[&str] = &["range"];

pub static BUILTINS: &[BuiltinDef] = &[
    BuiltinDef {
        name: "print",
        params: &[
            ParamSpec::rest("values"),
            ParamSpec::opt("sep", || Value::str(" ")),
            ParamSpec::opt("end", || Value::str("\n")),
            ParamSpec::opt("stderr", || Value::Bool(false)),
        ],
        f: print,
    },
    BuiltinDef {
        name: "error",
        // (For `error("text")`, JavaScript's `new Error("text")`, `bind_spec` says what the two arguments are.)
        params: &[ParamSpec::req("type"), ParamSpec::req("message"), ParamSpec::opt("data", || Value::Null)],
        f: error,
    },
    BuiltinDef {
        name: "input",
        params: &[ParamSpec::opt("prompt", || Value::str("")), ParamSpec::opt("echo", || Value::Bool(true))],
        f: input,
    },
    BuiltinDef { name: "len", params: &[ParamSpec::req("x")], f: len },
    BuiltinDef { name: "type", params: &[ParamSpec::req("x")], f: |_, a, _| Ok(a[0].kind()) },
    BuiltinDef { name: "str", params: &[ParamSpec::req("x")], f: |it, a, at| Ok(Value::Str(it.str_of(&a[0], at)?.into())) },
    BuiltinDef { name: "int", params: &[ParamSpec::req("x")], f: int },
    BuiltinDef { name: "float", params: &[ParamSpec::req("x")], f: float },
    BuiltinDef { name: "bool", params: &[ParamSpec::req("x")], f: |_, a, _| Ok(Value::Bool(a[0].truthy())) },
    BuiltinDef { name: "range", params: &[ParamSpec::rest("args")], f: range },
    BuiltinDef { name: "from_json", params: &[ParamSpec::req("text")], f: from_json },
    BuiltinDef {
        name: "to_json",
        params: &[ParamSpec::req("value"), ParamSpec::opt("indent", || Value::Null)],
        f: to_json,
    },
    BuiltinDef {
        name: "read_file",
        params: &[ParamSpec::req("path"), ParamSpec::opt("binary", || Value::Bool(false))],
        f: read_file,
    },
    BuiltinDef {
        name: "write_file",
        params: &[ParamSpec::req("path"), ParamSpec::req("data"), ParamSpec::opt("append", || Value::Bool(false))],
        f: write_file,
    },
    BuiltinDef { name: "exists", params: &[ParamSpec::req("path")], f: exists },
    BuiltinDef { name: "list_dir", params: &[ParamSpec::req("path")], f: list_dir },
    BuiltinDef { name: "make_dir", params: &[ParamSpec::req("path")], f: make_dir },
    BuiltinDef { name: "remove_file", params: &[ParamSpec::req("path")], f: remove_file },
    BuiltinDef { name: "script_dir", params: &[], f: script_dir },
    BuiltinDef { name: "exec", params: &[ParamSpec::req("argv"), ParamSpec::opt("input", || Value::Null)], f: exec },
    BuiltinDef {
        name: "parallel",
        params: &[ParamSpec::req("items"), ParamSpec::req("f"), ParamSpec::opt("workers", || Value::Null)],
        f: super::parallel::parallel,
    },
    BuiltinDef { name: "sleep", params: &[ParamSpec::req("seconds")], f: sleep },
    BuiltinDef { name: "time", params: &[], f: time },
    BuiltinDef { name: "min", params: &[ParamSpec::rest("values")], f: |_, a, _| extreme(a, "min", Ordering::Less) },
    BuiltinDef { name: "max", params: &[ParamSpec::rest("values")], f: |_, a, _| extreme(a, "max", Ordering::Greater) },
    BuiltinDef { name: "sum", params: &[ParamSpec::req("xs")], f: sum },
    BuiltinDef { name: "abs", params: &[ParamSpec::req("x")], f: abs },
    BuiltinDef { name: "round", params: &[ParamSpec::req("x"), ParamSpec::opt("digits", || Value::Int(0))], f: round },
    BuiltinDef { name: "div", params: &[ParamSpec::req("a"), ParamSpec::req("b")], f: div },
    BuiltinDef { name: "env", params: &[ParamSpec::req("name"), ParamSpec::opt("default", || Value::Null)], f: env },
    BuiltinDef {
        name: "args",
        params: &[],
        f: |it, _, _| Ok(Value::list(it.args.iter().map(|a| Value::str(a)).collect())),
    },
    BuiltinDef { name: "exit", params: &[ParamSpec::opt("code", || Value::Int(0))], f: exit },
    BuiltinDef {
        name: "assert",
        params: &[ParamSpec::req("cond"), ParamSpec::opt("message", || Value::str("assertion failed"))],
        f: assert,
    },
    BuiltinDef { name: "to_data", params: &[ParamSpec::req("h")], f: to_data },
    BuiltinDef { name: "has_lang", params: &[ParamSpec::req("name")], f: has_lang },
];

/// What the program printed and stdout hasn't taken yet. Outside `Out`, so the interrupt path
/// can write it out (6.5).
static PENDING: Mutex<Vec<u8>> = Mutex::new(Vec::new());
/// What `Out` holds before it writes, when stdout isn't a terminal.
const OUT_BUFFER: usize = 64 * 1024;
/// How long `Out` holds output when stdout isn't a terminal: a file or a pipe gets a slow
/// program's output as it comes, and a reader that went away is noticed (5.10).
const OUT_HOLD: Duration = Duration::from_millis(100);

fn lock(m: &Mutex<Vec<u8>>) -> MutexGuard<'_, Vec<u8>> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// `PENDING`, held while `parallel` makes its copies, so the flusher thread isn't holding it in
/// one (5.15).
pub(crate) fn fork_lock() -> MutexGuard<'static, Vec<u8>> {
    lock(&PENDING)
}

/// Write `buf` to `w`, keeping what it didn't take.
fn drain(w: &mut dyn Write, buf: &mut Vec<u8>) -> std::io::Result<()> {
    let mut done = 0;
    let r = loop {
        if done == buf.len() {
            break w.flush();
        }
        match w.write(&buf[done..]) {
            Ok(0) => break Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => done += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => break Err(e),
        }
    };
    if let Some(&b) = buf[..done].last() {
        LAST_BYTE.store(b, std::sync::atomic::Ordering::Relaxed);
    }
    buf.drain(..done);
    r
}

/// The last byte V2 wrote to stdout or stderr, and to stderr alone (0: none yet), so a report of
/// its own starts on a line of its own (2.4).
static LAST_BYTE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static LAST_ERR_BYTE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Note what a write to stdout that didn't go through `Out` ended with (C's stdout, 16.7).
pub fn wrote_stdout(text: &[u8]) {
    if let Some(&b) = text.last() {
        LAST_BYTE.store(b, std::sync::atomic::Ordering::Relaxed);
    }
}

/// When stdout was last written in a built program (CLOCK_MONOTONIC seconds, as f64 bits; 0:
/// not yet): `Out` and the compiled code each write their own output there, and what a print
/// holds for `OUT_HOLD` counts from either's write, as in a run's one `Out` (5.10, 23.6).
static WROTE_AT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Where `WROTE_AT` is, for the compiled code (23.6).
pub(crate) fn wrote_at() -> *mut f64 {
    WROTE_AT.as_ptr() as *mut f64
}

/// Where the two bytes are, for a built program's compiled code, which writes its own output
/// and keeps the same two (23.6).
pub(crate) fn last_bytes() -> (*mut u8, *mut u8) {
    (LAST_BYTE.as_ptr(), LAST_ERR_BYTE.as_ptr())
}

/// Note what a write to stderr ended with (`stderr!`, `print(stderr: true)`).
pub fn wrote_stderr(text: &[u8]) {
    if let Some(&b) = text.last() {
        LAST_BYTE.store(b, std::sync::atomic::Ordering::Relaxed);
        LAST_ERR_BYTE.store(b, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Before a report of V2's own on stderr (an uncaught error, 2.4): a line break when the program
/// left the line it goes on unfinished, as `print("x", end: "")` does. That line is stderr's, or
/// with stdout and stderr one terminal, pipe or file (`2>&1`) the line either wrote last. Call it
/// after `Out` is flushed.
pub fn start_line() {
    if line_unfinished() {
        stderr!("\n");
    }
}

/// (Async-signal-safe.)
pub(crate) fn line_unfinished() -> bool {
    let unfinished = |b: u8| b != 0 && b != b'\n';
    let (any, err) = (LAST_BYTE.load(std::sync::atomic::Ordering::Relaxed), LAST_ERR_BYTE.load(std::sync::atomic::Ordering::Relaxed));
    (unfinished(any) || unfinished(err)) && unfinished(if same_stream() { any } else { err })
}

/// Whether stdout and stderr are the same terminal, pipe or file: the same device and inode.
pub(crate) fn same_stream() -> bool {
    sys::file_id(sys::STDOUT).is_some_and(|out| sys::file_id(sys::STDERR) == Some(out))
}

/// The interrupt path (6.5): write what the program printed, from a thread of its own, so a reader
/// that stopped reading can't hold the exit longer than `wait`.
pub fn write_pending(wait: Duration) {
    let (done, finished) = std::sync::mpsc::channel();
    let writer = crate::engines::process::spawn_helper(std::thread::Builder::new(), move || {
        // What native code still buffers, too (16.7): from this thread, as a native call the
        // interpreter thread is still in may hold C's stdout lock, which `wait` bounds.
        let _ = crate::ffi::call::flush_native();
        let mut pending = lock(&PENDING);
        if !pending.is_empty() {
            let _ = RawStdout.write_all(&pending);
            pending.clear();
        }
        drop(pending);
        // A built program's own output, which its compiled code holds (23.6).
        crate::build::carried::write_held();
        let _ = done.send(());
    });
    if writer.is_ok() {
        let _ = finished.recv_timeout(wait);
    }
}

/// The thread that writes what `Out` held once it is `OUT_HOLD` old, so a line printed before a
/// long computation reaches a file or a pipe while it runs (5.10). It writes under `PENDING`'s
/// lock, as `Out` does, so nothing changes order; a failed write leaves the bytes for `Out`'s next
/// write, which reports it. Started at the first held write.
fn flusher() -> Option<&'static std::thread::Thread> {
    static FLUSHER: std::sync::OnceLock<Option<std::thread::Thread>> = std::sync::OnceLock::new();
    FLUSHER
        .get_or_init(|| {
            let run = || loop {
                std::thread::park();
                std::thread::sleep(OUT_HOLD);
                let mut pending = lock(&PENDING);
                if !pending.is_empty() {
                    let _ = drain(&mut RawStdout, &mut pending);
                }
            };
            crate::engines::process::spawn_helper(std::thread::Builder::new().name("v2-flush".into()), run).ok().map(|h| h.thread().clone())
        })
        .as_ref()
}

/// Stdout's descriptor. Not std's stdout, which keeps an unfinished line in a buffer of its own:
/// what a failed write left would be written, and fail, again at the end of the run (6.5).
struct RawStdout;

impl Write for RawStdout {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        match sys::write(sys::STDOUT, b) {
            // Not open for writing: takes everything, as std's does.
            Err(e) if e.raw_os_error() == Some(libc::EBADF) => Ok(b.len()),
            r => r,
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The only writer of the host's stdout: buffered, flushed after every write when stdout is a
/// terminal, otherwise by size and age (`OUT_HOLD`), and at the end of the run (5.10).
pub struct Out {
    w: Box<dyn Write>,
    tty: bool,
    pending: &'static Mutex<Vec<u8>>,
    /// When `pending` was last written out.
    flushed: std::time::Instant,
    /// `pending` may hold bytes: set when a write is held, so a native call checks a flag, not
    /// the lock (16.7). Only this thread adds bytes; the flusher thread only takes them, which
    /// leaves the flag set at worst.
    held: bool,
    /// Output that couldn't be written and whose `IOError` never reached the program (a block's
    /// own error won): the end of the run reports it (6.5).
    pub lost: Option<Str>,
    /// A built program's runtime (23.6): every write goes out at once.
    direct: bool,
}

impl Out {
    pub fn new() -> Out {
        let tty = std::io::stdout().is_terminal();
        Out { w: Box::new(RawStdout), tty, pending: &PENDING, flushed: std::time::Instant::now(), held: false, lost: None, direct: false }
    }

    /// An `Out` that collects into a shared buffer (tests).
    #[cfg(test)]
    pub fn capture() -> (Out, std::rc::Rc<std::cell::RefCell<Vec<u8>>>) {
        struct Shared(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);
        impl Write for Shared {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.borrow_mut().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let pending = Box::leak(Box::new(Mutex::new(Vec::new())));
        (Out { w: Box::new(Shared(buf.clone())), tty: true, pending, flushed: std::time::Instant::now(), held: false, lost: None, direct: false }, buf)
    }

    /// Every write goes out at once: in a built program the compiled code holds the program's
    /// output and this writes only what the languages print (23.6).
    pub(crate) fn unbuffered(&mut self) {
        self.direct = true;
    }

    pub fn write_str(&mut self, s: &str) -> Exec<()> {
        self.write_bytes(s.as_bytes())
    }

    /// Bytes as they are (`write_file("/dev/stdout", b"…")`, 5.10).
    pub fn write_bytes(&mut self, s: &[u8]) -> Exec<()> {
        // What native code printed comes first (16.7).
        if let Err(e) = crate::ffi::call::flush_native() {
            return self.raise(Err(e));
        }
        let mut pending = lock(self.pending);
        pending.extend_from_slice(s);
        // What a run would hold for now (5.10): a built program's last write may be its compiled
        // code's.
        let recent = if self.direct { sys::monotonic() - f64::from_bits(WROTE_AT.load(std::sync::atomic::Ordering::Relaxed)) < OUT_HOLD.as_secs_f64() } else { self.flushed.elapsed() < OUT_HOLD };
        let holds = !self.tty && pending.len() < OUT_BUFFER && recent;
        if holds && !self.direct {
            self.held = true;
            if let Some(t) = flusher() {
                t.unpark();
            }
            return Ok(());
        }
        let r = drain(&mut *self.w, &mut pending);
        self.held = !pending.is_empty();
        drop(pending);
        // A built program's write that a run would hold leaves the run's clock where it was.
        if !holds {
            self.mark_flushed();
        }
        // A built program's write that a run would still be holding: its failure waits, as the
        // run's does, for the next write or the end of the run (6.5).
        if holds && r.as_ref().is_err_and(|e| e.kind() != std::io::ErrorKind::BrokenPipe) {
            return Ok(());
        }
        self.raise(r)
    }

    pub fn flush(&mut self) -> std::io::Result<()> {
        crate::ffi::call::flush_native()?;
        let mut pending = lock(self.pending);
        let r = drain(&mut *self.w, &mut pending);
        self.held = !pending.is_empty();
        drop(pending);
        self.mark_flushed();
        r
    }

    fn mark_flushed(&mut self) {
        self.flushed = std::time::Instant::now();
        if self.direct {
            WROTE_AT.store(sys::monotonic().to_bits(), std::sync::atomic::Ordering::Relaxed);
        }
    }

    /// A flush on the way (before a wait, a child, stderr text or a frame to a worker): a reader
    /// that went away stops the run, as at a print; another failure waits for the next write or
    /// the end of the run (6.5).
    pub fn flush_or_stop(&mut self) {
        if let Err(e) = self.flush() {
            if e.kind() == std::io::ErrorKind::BrokenPipe {
                crate::engines::process::exit_broken_pipe();
            }
        }
    }

    /// Before a native call (16.7): what V2 printed goes out, if anything waits.
    pub fn flush_pending(&mut self) {
        if self.held && !lock(self.pending).is_empty() {
            self.flush_or_stop();
        }
        self.held = false;
    }

    /// Drop what is waiting: the rest of the output of a request whose write failed (9.9).
    pub fn discard(&mut self) {
        lock(self.pending).clear();
    }

    /// In a copy that `parallel` made (5.15): what waits is the run's, and stdout a file in memory.
    pub fn in_copy(&mut self) {
        self.discard();
        self.tty = false;
    }

    /// A failed write's `IOError`. What it couldn't write goes with it: a program that catches
    /// it has handled that output, and the end of the run doesn't count it as lost (6.5).
    fn raise(&mut self, r: std::io::Result<()>) -> Exec<()> {
        let Err(e) = r else { return Ok(()) };
        // Its reader went away (`| head`): the run stops quietly (6.5).
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            crate::engines::process::exit_broken_pipe();
        }
        lock(self.pending).clear();
        fail("IOError", format!("cannot write to stdout: {}", os_message(&e)))
    }
}

/// A child's output as text (5.10): UTF-16 after its byte-order mark, else UTF-8 (what isn't,
/// U+FFFD).
fn child_text(bytes: Vec<u8>) -> String {
    if let Some(s) = utf16_text(&bytes) {
        return s;
    }
    String::from_utf8(bytes).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

/// A child's output in UTF-16: it starts with a byte order mark (5.10).
fn utf16_text(bytes: &[u8]) -> Option<String> {
    let decode = |b: &[u8], le: bool| {
        let (pairs, tail) = b.split_at(b.len() & !1);
        let units: Vec<u16> = pairs.chunks(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        let mut s = String::from_utf16_lossy(&units);
        if !tail.is_empty() {
            s.push('\u{FFFD}');
        }
        s
    };
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        return Some(decode(rest, true));
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        return Some(decode(rest, false));
    }
    None
}

/// `to_data(h)`: a handle's object as plain data, converted inside its worker; anything else
/// unchanged (containers are not walked) (5.10, 11.5).
fn to_data(it: &mut Interp, mut args: Vec<Value>, at: Span) -> Exec<Value> {
    match args.pop().unwrap_or(Value::Null) {
        Value::Handle(h) => it.handle_value(&h, at),
        other => Ok(other),
    }
}

/// `has_lang(name)`: false for an unknown tag, else whether the language resolves; it may
/// probe (cached) but never starts a session (7.3).
fn has_lang(it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let tag = str_arg(&args[0], "has_lang", "name")?;
    // A built program's compiled and `build:` languages: whether `v2 build` built their blocks,
    // which run without the toolchain (23.6).
    if it.carried {
        if let Some(built) = it.registry.canonical(tag).and_then(|s| crate::build::carried::lang_built(&s.id)) {
            return Ok(Value::Bool(built));
        }
    }
    Ok(Value::Bool(it.registry.engine_available(tag)))
}

/// A `lang` statement's value as the TOML value a `v2.toml` would hold, for 17.1's validator;
/// `None` for a value no table can hold.
fn toml_of(v: &Value) -> Option<toml::Value> {
    Some(match v {
        Value::Str(s) => toml::Value::String(s.to_string()),
        Value::Int(n) => toml::Value::Integer(*n),
        Value::Float(x) => toml::Value::Float(*x),
        Value::Bool(b) => toml::Value::Boolean(*b),
        Value::List(l) => toml::Value::Array(l.borrow().iter().map(toml_of).collect::<Option<_>>()?),
        _ => return None,
    })
}

/// `lang NAME { key: value, … }` (DOCS 13.3, INTERNALS 17.2): a custom language declared when
/// the statement runs, its keys and values (the parser checked the keys) through `v2.toml`'s
/// validator, its commands' paths against the statement's file's folder.
pub(crate) fn declare_lang(it: &mut Interp, tag: &str, entries: Vec<(&str, Value)>, at: Span) -> Exec<Value> {
    fn refuse<T>(m: String) -> Exec<T> {
        value_error(format!("lang: {m}"))
    }
    if let Some(why) = it.registry.taken(tag) {
        return refuse(why);
    }
    let mut table = toml::Table::new();
    for (key, v) in &entries {
        let Some(t) = toml_of(v) else {
            return refuse(format!("'{key}' can't be {}", v.a_type_name()));
        };
        table.insert(key.to_string(), t);
    }
    let file = it.sm.file(at.file);
    let origin = format!("{}:{}", file.display, at.line);
    let base = it.sm.folder(at.file);
    let mut cfg = crate::engines::spec::validate(tag, &table, origin).or_else(refuse)?;
    cfg.command = crate::config::rewrite_command(&base, cfg.kind.key(), cfg.command).or_else(refuse)?;
    let origin = cfg.origin.clone();
    cfg.build = cfg.build.map(|b| b.and_then(|b| crate::config::rewrite_command(&base, "build", b).map_err(|m| format!("{origin}: lang: {m}"))));
    // A V2_LANG_<TAG> read at startup replaces the program now (17.2, 18.4).
    if let Some((program, var)) = it.registry.config().unclaimed.get(tag).cloned() {
        cfg.command[0] = program;
        cfg.program_from = Some(var);
    }
    it.registry.declare(tag, cfg);
    Ok(Value::Null)
}

fn io_error<T>(message: String) -> Exec<T> {
    fail("IOError", message)
}

/// A file builtin's OS failure (5.10): `cannot read 'x': <why>`, a folder said as such, and for
/// a path holding a control character the hint that `\n` and `\t` in `"…"` are escapes.
fn file_error<T>(verb: &str, path: &str, e: &std::io::Error) -> Exec<T> {
    file_error_hint(verb, path, e, None)
}

/// `file_error`, with a hint of the caller's when the path itself needs none.
fn file_error_hint<T>(verb: &str, path: &str, e: &std::io::Error, hint: Option<String>) -> Exec<T> {
    super::module::link_error(verb, path).map_or(Ok(()), Err)?;
    let hint = hint.or_else(|| read_only_hint(verb, path, e));
    let p = std::path::Path::new(path);
    // A file where the path goes on (`notes.txt/sub`), or a folder that isn't there: the OS's
    // words for them ("Not a directory", "No such file or directory") don't say which part.
    let in_the_way = p.ancestors().skip(1).find(|a| !a.as_os_str().is_empty() && a.exists()).filter(|a| a.is_file());
    let no_folder = p.parent().filter(|d| !d.as_os_str().is_empty() && !d.exists() && e.kind() == std::io::ErrorKind::NotFound);
    // A link to a folder is no folder to remove, and shutil.rmtree refuses one (or, given
    // `link/`, empties the folder it points to): `link/` names the folder, and the link alone is
    // removed without the slash.
    let link = if verb == "remove" { folder_link(path) } else { None };
    let slash = super::module::trim_separators(path).len() < path.len();
    let why = match verb {
        "remove" if link.is_some() && slash => format!("it is a link to {}, a folder, and remove_file removes files only", link.as_ref().map(|to| shown_path(&to.to_string_lossy())).unwrap_or_default()),
        "remove" if link.is_some() => os_message(e),
        "remove" if p.is_dir() => "it is a folder, and remove_file removes files only".to_string(),
        "read" | "write" if p.is_dir() => "it is a folder".to_string(),
        "list" if p.is_file() => "it is a file, not a folder".to_string(),
        "create" if p.is_file() => "a file has that name".to_string(),
        _ if in_the_way.is_some() => format!("'{}' is a file, not a folder", in_the_way.map(|a| shown_path(&a.to_string_lossy())).unwrap_or_default()),
        _ if no_folder.is_some() => format!("there is no folder '{}'", no_folder.map(|d| shown_path(&d.to_string_lossy())).unwrap_or_default()),
        _ => os_message(e),
    };
    let hint = if path.chars().any(char::is_control) {
        Some(r#"in "…", a backslash starts an escape (\n is a line break, \t a tab): write the path with /, as in "notes/new.txt""#.to_string())
    } else if let Some(h) = lossy_hint(path).or(hint) {
        Some(h)
    } else if link.is_some() && slash {
        Some(format!("to remove the link alone, leave out the slash at its end: remove_file({})", quoted_text(super::module::trim_separators(path))))
    } else if verb == "remove" && link.is_none() && p.is_dir() {
        Some("a @py block removes a folder with what is in it: @py(path) { import shutil; shutil.rmtree(path) }".to_string())
    } else if let Some(h) = unicode_twin_hint(path, e) {
        Some(h)
    } else if let Some(h) = unexpanded_hint(path).filter(|_| !p.exists()) {
        Some(h)
    } else if let Some(d) = no_folder.filter(|_| verb == "write") {
        Some(format!("make the folder first, with make_dir({})", quoted_text(&d.to_string_lossy())))
    } else {
        // EFBIG: the file size limit (V2 ignores SIGXFSZ, so the write fails instead).
        (e.raw_os_error() == Some(27)).then(|| "the file size limit (ulimit -f) stops it: raise the limit, or write less".to_string())
    };
    Err(flow("IOError", format!("cannot {verb} '{}': {why}", shown_path(path))).hint(hint))
}

/// What to write for a variable in a path, which a shell would have expanded (5.10).
fn unexpanded_hint(path: &str) -> Option<String> {
    let var = crate::config::unexpanded(path)?;
    let name = var.trim_matches(['%', '$', '{', '}']).trim_start_matches("env:");
    Some(format!("V2 doesn't expand {var} in paths: write env(\"{name}\") in its place"))
}

/// Where `path` (without the separators at its end) points when it is a link to a folder that is
/// there, as messages show it (`module::link_target`) (5.10).
fn folder_link(path: &str) -> Option<std::path::PathBuf> {
    let link = std::path::Path::new(super::module::trim_separators(path));
    if link.as_os_str().is_empty() || !std::fs::symlink_metadata(link).ok()?.file_type().is_symlink() || !link.is_dir() {
        return None;
    }
    Some(super::module::link_target(link, &std::fs::read_link(link).ok()?))
}

/// A path holding U+FFFD, which `args()` and `env()` put where bytes weren't UTF-8 (5.10): it
/// names no file, so what to do when an argument or variable of this run had such bytes.
fn lossy_hint(path: &str) -> Option<String> {
    if !path.contains('\u{FFFD}') {
        return None;
    }
    let what = if std::env::args_os().any(|a| a.to_str().is_none()) {
        "an argument"
    } else if std::env::vars_os().any(|(_, v)| v.to_str().is_none()) {
        "an environment variable"
    } else {
        return None;
    };
    Some(format!("the path holds U+FFFD where {what} wasn't UTF-8: rename the file to a UTF-8 name, or use a UTF-8 locale"))
}

/// A file that isn't there under its name, but is in another Unicode form (`daten_ü.csv` copied
/// from a Mac, its `ü` a `u` plus an accent), or a folder on its way that is: `module::unicode_twin`'s
/// hint (5.10), before the `make_dir` one, which would make a second folder that looks the same.
fn unicode_twin_hint(path: &str, e: &std::io::Error) -> Option<String> {
    let p = std::path::Path::new(path);
    let name = p.file_name()?.to_str().filter(|_| e.kind() == std::io::ErrorKind::NotFound)?;
    let folder = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(std::path::Path::new("."));
    super::module::unicode_twin(folder, name).or_else(|| super::module::folder_twin(p)).map(|h| shown_path(&h))
}

/// The file builtin whose messages say `cannot {verb}`.
fn builtin_name(verb: &str) -> &'static str {
    match verb {
        "read" => "read_file",
        "write" => "write_file",
        "check" => "exists",
        "list" => "list_dir",
        "create" => "make_dir",
        _ => "remove_file",
    }
}

/// A write refused because a file of this user is read-only: how to make it writable (5.10).
fn read_only_hint(verb: &str, path: &str, e: &std::io::Error) -> Option<String> {
    if verb != "write" || e.kind() != std::io::ErrorKind::PermissionDenied {
        return None;
    }
    let meta = std::fs::metadata(path).ok().filter(std::fs::Metadata::is_file)?;
    use std::os::unix::fs::MetadataExt;
    if meta.mode() & 0o200 != 0 || meta.uid() != sys::effective_user() {
        return None;
    }
    // chmod reads a name that starts with `-` as an option: `./` before it.
    let path_arg = if path.starts_with('-') { format!("./{path}") } else { path.to_string() };
    let word = if path_arg.chars().all(|c| c.is_ascii_alphanumeric() || "._/-+".contains(c)) { path_arg } else { format!("'{}'", path_arg.replace('\'', "'\\''")) };
    Some(format!("'{}' is read-only: make it writable with chmod u+w {word}", shown_path(path)))
}

/// A path whose first part a shell would have expanded (`~`, `~root`, `$HOME`, `%USERPROFILE%`):
/// V2 takes paths as written, so `make_dir("~/out")` would quietly make a folder named `~` here,
/// and a later `rm -rf ~` would take the home folder. Refused with what to write; `./~` is a
/// folder that is really named so (5.10).
fn shell_shorthand(verb: &str, path: &str) -> Exec<()> {
    // Every file builtin starts here: after an interrupt nothing is read or written (6.5).
    stop_if_interrupted();
    if path.is_empty() {
        return io_error(format!("cannot {verb} '': the path is empty"));
    }
    match shorthand(path) {
        Some((why, hint)) => Err(flow("IOError", format!("cannot {verb} '{}': {why}", shown_path(path))).hint(Some(hint))),
        None => Ok(()),
    }
}

/// `shell_shorthand`'s reason and hint for such a path; `None` for any other.
fn shorthand(path: &str) -> Option<(String, String)> {
    let first = path.split('/').next().unwrap_or_default();
    let write = if first == "~" {
        match &path[1..] {
            "" => "env(\"HOME\")".to_string(),
            rest => format!("env(\"HOME\") + {}", quoted_text(rest)),
        }
    } else if let Some(user) = other_home(path) {
        format!("the path of {user}'s home folder (what {first} is in a shell)")
    } else if crate::config::unexpanded(first) == Some(first) {
        let name = first.trim_matches(['%', '$', '{', '}']).trim_start_matches("env:");
        format!("env(\"{}\") in its place", name)
    } else {
        return None;
    };
    Some((format!("V2 doesn't expand {first} in paths"), format!("write {write}, or ./{first} for a folder that is really named {first}")))
}

/// The user of a path that starts with `~user` (up to the first `/`) when there is such a
/// user, whose home folder a shell puts there (bash asks `getpwnam` too). A name no user has
/// (a folder `~old`) is a name (5.10).
fn other_home(path: &str) -> Option<&str> {
    let name = path.split('/').next()?.strip_prefix('~').filter(|n| !n.is_empty())?;
    sys::home_of(name).map(|_| name)
}

/// A command of the shell (`cd`, `export`), not a program on PATH: what to write instead (5.10). `rest` is what follows
/// it, `more` what comes after that.
fn shell_command_hint(name: &str, rest: &str, more: &str) -> Option<String> {
    const SH: &[&str] = &["alias", "cd", "eval", "export", "set", "source", "ulimit", "umask", "unalias", "unset"];
    let lower = name.to_ascii_lowercase();
    if !SH.contains(&lower.as_str()) {
        return None;
    }
    // `cd` ends with its shell: the program to run there goes after it, in the same command.
    let (what, line) = if lower == "cd" && !rest.contains(['&', ';', '\n']) {
        // (The folder's name ends at a bar: `cd web || exit 1`.)
        let folder = match rest.split('|').next().unwrap_or_default().trim() {
            "" => "folder".to_string(),
            dir if dir.contains(char::is_whitespace) && !dir.contains(['`', '\'', '"', '\\', '<', '>']) => {
                // A shell reads ~ only outside quotes, and $NAME not in '…'.
                let (home, dir) = dir.split_at(if dir.starts_with("~/") { 2 } else { 0 });
                let quote = if dir.contains('$') { '"' } else { '\'' };
                format!("{home}{quote}{dir}{quote}")
            }
            dir => dir.to_string(),
        };
        ("to run a program in another folder, ", format!("cd {folder} && program"))
    } else {
        ("", format!("{lower}{rest}{more}"))
    };
    Some(format!("'{name}' is a command of the shell, not a program: {what}write exec([\"sh\", \"-c\", {}])", quoted_text(&line)))
}

/// Whether only a shell reads the command line `line` as it is meant: a pipe, a quote, a `*`, a
/// variable, `NAME=value` before the program (5.10). An address has some of these signs of its own
/// (`http://host/list?page=1&size=2`), and so has a version (`requests>=2.0`).
fn shell_line(line: &str) -> bool {
    line.split_whitespace().enumerate().any(|(i, word)| {
        let signs = match word {
            w if w.contains("://") => "|<>$`\\\"'",
            w if w.contains(">=") => "|&;$`\\\"'",
            _ => "|&;<>()$`\\\"'*?[]{}~",
        };
        word.contains(|c| signs.contains(c)) || i == 0 && word.contains('=')
    })
}

/// A program's name that holds its arguments too (`ls -l`): what to write instead (5.10).
fn words_hint(name: &str, argv: &[Value], lookup: &Lookup) -> Option<String> {
    let first = name.split_whitespace().next().filter(|w| *w != name)?;
    let more = if argv.len() > 1 { " …" } else { "" };
    if let Some(h) = shell_command_hint(first, name.trim().strip_prefix(first)?, more) {
        return Some(h);
    }
    if !first.contains('=') {
        first_program(first, lookup)?;
    }
    if shell_line(name) {
        return Some(format!("exec runs a program, without a shell: write exec([\"sh\", \"-c\", {}])", quoted_text(&format!("{name}{more}"))));
    }
    let list = name.split_whitespace().map(quoted_text).collect::<Vec<_>>().join(", ");
    let more = if argv.len() > 1 { ", …" } else { "" };
    Some(format!("a program and its arguments are separate items, as in exec([{list}{more}])"))
}

/// Items of an `exec`, each after a space.
fn joined(items: &[Value]) -> String {
    items.iter().map(|v| if let Value::Str(s) = v { format!(" {s}") } else { String::new() }).collect()
}

/// The start of a file, as much of it as the kernel reads for a `#!` line; empty when it can't be read.
fn start_of(file: &std::path::Path) -> Vec<u8> {
    use std::io::Read;
    let mut start = Vec::new();
    let _ = std::fs::File::open(file).map(|f| f.take(256).read_to_end(&mut start));
    start
}

/// The program that a script's `#!` line names when it isn't there: then the script doesn't
/// start, and the OS says so of the script (5.10).
fn lost_interpreter(file: &std::path::Path) -> Option<String> {
    use std::os::unix::ffi::OsStrExt;
    let start = start_of(file);
    let line = start.strip_prefix(b"#!")?.split(|b| *b == b'\n').next()?;
    let program = line.split(|b| matches!(b, b' ' | b'\t')).find(|w| !w.is_empty())?;
    let there = std::fs::metadata(std::ffi::OsStr::from_bytes(program));
    there.is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound).then(|| String::from_utf8_lossy(program).into_owned())
}

/// A script that doesn't start by itself (one without `#!` or the execute bit): the program that
/// runs it (5.10).
fn script_hint(name: &str) -> Option<String> {
    script_call(name).map(|(ext, call)| format!("a .{ext} file runs through its program: write {call}"))
}

/// The exec call that runs a script through its program, and the script's extension.
fn script_call(name: &str) -> Option<(String, String)> {
    let ext = std::path::Path::new(name).extension()?.to_str()?.to_ascii_lowercase();
    let path = quoted_text(name);
    let call = match ext.as_str() {
        "ps1" => format!("exec([\"pwsh\", \"-File\", {path}])"),
        "py" => format!("exec([\"python3\", {path}]), or run its code in a @py block"),
        "js" | "mjs" | "cjs" | "ts" | "mts" | "cts" => format!("exec([\"node\", {path}])"),
        "lua" => format!("exec([\"lua\", {path}])"),
        "sh" | "bash" | "zsh" => format!("exec([\"{ext}\", {path}])"),
        "v2" => format!("exec([\"v2\", {path}])"),
        _ => return None,
    };
    Some((ext, call))
}

/// A file with no x bit, which exec can run only through its program (5.10): what to
/// write, with the path as the program gave it (`bare`: given by its name alone).
fn unmarked_hint(file: &std::path::Path, shown: &str, bare: bool) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = std::fs::metadata(file).ok()?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 != 0 {
        return None;
    }
    // For the shell: quoted unless it is plain.
    let word = if shown.chars().all(|c| c.is_ascii_alphanumeric() || "._/-+".contains(c)) {
        shown.to_string()
    } else {
        format!("'{}'", shown.replace('\'', "'\\''"))
    };
    let q = quoted_text(shown);
    let (start, mark) = if bare {
        ("V2 doesn't look in the current folder for a bare name, and ", format!("mark it once with chmod +x {word} and write exec([{q}])"))
    } else {
        ("", format!("mark it once with chmod +x {word}"))
    };
    // Once marked, a script with a `#!` line and a compiled program start by themselves; any other file is read by sh,
    // whatever its language is.
    let begins = start_of(file);
    let by_itself = begins.starts_with(b"#!") || begins.starts_with(b"\x7fELF");
    let what = match script_call(shown) {
        Some((ext, call)) if by_itself || ext == "sh" => format!("write {call}, or {mark}"),
        Some((_, call)) => format!("write {call}"),
        None if by_itself => mark,
        None if std::path::Path::new(shown).extension().is_some() => format!("run it through its program, as in exec([\"PROGRAM\", {q}])"),
        None => format!("{mark}, or run it through its program, as in exec([\"sh\", {q}])"),
    };
    Some(format!("{start}{shown} isn't marked as a program: {what}"))
}

/// How a block reads a file in an old Windows code page: the one of the Windows that saved it (the
/// common ones), or euc-jp, Linux's older Japanese (5.10).
fn code_page_way() -> &'static str {
    "the code page of the Windows that saved it, as in @py(path) { open(path, encoding=\"cp1252\").read() }: cp1252 for Western European text, cp1250 Central European, cp1251 Cyrillic, cp1253 Greek, cp1254 Turkish, cp1255 Hebrew, cp1256 Arabic, gbk Chinese, cp932 or euc-jp Japanese"
}

/// What text that isn't UTF-8 probably is (5.10). `start`: `bytes` begin a file or stream, where
/// UTF-32's or UTF-16's byte order mark would be (UTF-32's first: little-endian, it starts with
/// UTF-16's).
fn not_utf8_kind(bytes: &[u8], start: bool) -> &'static str {
    if start && (bytes.starts_with(&[0xFF, 0xFE, 0, 0]) || bytes.starts_with(&[0, 0, 0xFE, 0xFF])) {
        "it is UTF-32 (what Out-File -Encoding utf32 writes)"
    } else if start && (bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF])) {
        "it is UTF-16 (what Windows PowerShell's > and Out-File write)"
    } else if bytes.iter().take(8192).any(|&b| b == 0) {
        "it looks like binary data"
    } else {
        "it may be in an older encoding, such as Windows-1252"
    }
}

/// Whether text that isn't UTF-8 (`e`, from `from_utf8`) is UTF-8 with its last character cut
/// (another program is still writing it, or cut it there): the bad bytes are an unfinished
/// character at the end (`error_len` is `None`), and the valid part before them (`good`) starts
/// with a UTF-8 byte-order mark or holds two characters past ASCII (a lead byte starts each). One
/// isn't enough: a short text in a code page can read as one (cp1251's `Пёс`, cp932's `ﾃｽﾄ`), and
/// one byte of it at the end (`caf\xE9`) as none (5.10).
fn cut_utf8(good: &[u8], e: &std::str::Utf8Error) -> bool {
    e.error_len().is_none() && (good.starts_with(b"\xEF\xBB\xBF") || good.iter().filter(|&&b| b >= 0xC0).count() >= 2)
}

/// How many times in a row `input()` may give null before a loop that never checks is stopped.
const INPUT_NULLS: u32 = 1000;

/// The nulls `input()` gave since it last read a line.
static NULLS_IN_A_ROW: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// `input(prompt = "", echo: true)`: one line from stdin without `\n` and one `\r` before it;
/// `null` at end of input; the prompt is flushed first (5.10). With `echo: false` and stdin a
/// terminal, what is typed isn't shown (`EchoOff`), and a line break goes after the line, where
/// the prompt went, as getpass does. A menu loop that never checks for null would spin forever
/// once the input ends: the 1000th null in a row is an IOError instead.
fn input(it: &mut Interp, args: Vec<Value>, at: Span) -> Exec<Value> {
    use std::sync::atomic::Ordering;
    let echo = bool_arg(&args[1], "input", "echo")?;
    let prompt = it.str_of(&args[0], at)?;
    // Echo goes off before the prompt shows, so nothing typed after it is shown. A failed write
    // turns it back on before it is reported: a reader that went away ends the run at once.
    let quiet = if echo { None } else { EchoOff::start() };
    if let Err(e) = crate::ffi::call::flush_native() {
        drop(quiet);
        return it.out.raise(Err(e)).map(|()| Value::Null);
    }
    lock(it.out.pending).extend_from_slice(prompt.as_bytes());
    if let Err(e) = it.out.flush() {
        drop(quiet);
        // Always the IOError, if the run doesn't end here.
        return it.out.raise(Err(e)).map(|()| Value::Null);
    }
    let mut line = Vec::new();
    let read = super::stdin::line(&mut line);
    // Ctrl+C on `producer | v2 x.v2` stops the producer too: its closed pipe isn't the input's end (6.5).
    stop_if_interrupted();
    if let Some(quiet) = quiet {
        drop(quiet);
        // The terminal didn't show the Enter that ended the line.
        if matches!(read, Ok(n) if n > 0) {
            it.out.write_str("\n")?;
        }
    }
    match read {
        Ok(0) => {
            if NULLS_IN_A_ROW.fetch_add(1, Ordering::Relaxed) + 1 >= INPUT_NULLS {
                return Err(flow("IOError", format!("the input has ended, and input() has given null {INPUT_NULLS} times in a row"))
                    .hint(Some("check for null and stop, as in let line = input(); if line == null { break }")));
            }
            return Ok(Value::Null);
        }
        Ok(_) => NULLS_IN_A_ROW.store(0, Ordering::Relaxed),
        Err(e) => return io_error(format!("cannot read from stdin: {}", os_message(&e))),
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    // A byte-order mark (a file from Windows, or PowerShell 5's pipe, which writes two when its
    // `$OutputEncoding` is UTF-8 with one): the first line drops it, as a script file's first line
    // does (5.10).
    thread_local!(static LINES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) });
    let n = LINES.with(|l| {
        l.set(l.get() + 1);
        l.get()
    });
    while n == 1 && line.starts_with(&[0xEF, 0xBB, 0xBF]) {
        line.drain(..3);
    }
    match String::from_utf8(line) {
        Ok(s) => Ok(Value::Str(s.into())),
        Err(e) => {
            let kind = not_utf8_kind(e.as_bytes(), n == 1);
            let good = &e.as_bytes()[..e.utf8_error().valid_up_to()];
            // A character cut in two (by `head -c`, or a writer stopped in the middle): no
            // code page's advice, which would garble the rest.
            if kind.ends_with("Windows-1252") && cut_utf8(good, &e.utf8_error()) {
                return io_error(format!("input line {n} is UTF-8 but ends inside a character: send whole characters"));
            }
            // `v2 x.v2 < data.txt`: no shell setting changes a file's bytes.
            let hint = super::stdin::file().map(|_| format!("the file sent as input isn't UTF-8: save it as UTF-8, or read it in a @py block with {}", code_page_way()));
            Err(flow("IOError", format!("input line {n} is not valid UTF-8: {kind}: send UTF-8 text")).hint(hint))
        }
    }
}

/// `input(echo: false)`: while it lives, the terminal on stdin doesn't show what is typed (5.10).
/// `ECHO` cleared with `tcsetattr`, line input (`ICANON`) kept, the settings before kept in
/// `ECHO_SAVED` for Ctrl+Z (`echo_around_stop`) and `TERMINAL_CHANGED` set, so Ctrl+C's path puts
/// the settings v2 started with back whatever stdout is (`restore_terminal`).
struct EchoOff {
    saved: libc::termios,
}

/// The settings the terminal had before the live `EchoOff` turned echo off, or a block could change
/// them (`lend_terminal`), and whether it is read (`None`: nothing such is live). Its lock is held
/// while they change, so Ctrl+Z and the end of the line don't interleave.
static ECHO_SAVED: Mutex<Option<(libc::termios, bool)>> = Mutex::new(None);

/// A block has the terminal on stdin: a worker that waits for input (`waits`), or a program, which may read it. Ctrl+Z then
/// does for what it changed (getpass turns echo off) as for `input(echo: false)`, and for a worker's Ctrl+C does too.
pub(crate) fn lend_terminal(waits: bool) {
    let now = sys::terminal_settings(sys::STDIN);
    let before = if waits { crate::engines::process::terminal_at_start() } else { now };
    let changed = waits && before.zip(now).is_some_and(|(before, now)| differ(&before, &now));
    *ECHO_SAVED.lock().unwrap_or_else(|e| e.into_inner()) = before.map(|t| (t, waits));
    crate::engines::process::TERMINAL_CHANGED.store(changed, std::sync::atomic::Ordering::SeqCst);
}

/// It has done with it. One that was `killed` couldn't put back what it had changed.
pub(crate) fn terminal_back(killed: bool) {
    let lent = ECHO_SAVED.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some((before, _)) = lent.filter(|_| killed && !background()) {
        let _ = sys::set_terminal(sys::STDIN, &before);
    }
    crate::engines::process::TERMINAL_CHANGED.store(false, std::sync::atomic::Ordering::SeqCst);
}

fn differ(a: &libc::termios, b: &libc::termios) -> bool {
    (a.c_iflag, a.c_oflag, a.c_lflag, a.c_cc) != (b.c_iflag, b.c_oflag, b.c_lflag, b.c_cc)
}

/// Whether another process group is the foreground job of the terminal on stdin (a terminal
/// that isn't v2's controlling one has no jobs, so v2 isn't in its background).
fn background() -> bool {
    sys::in_foreground(sys::STDIN) == Some(false)
}

/// Stops v2 with SIGTTOU while it is in the background, as SIGTTIN stops who reads there.
pub(crate) fn wait_for_foreground() {
    if background() {
        sys::drain_terminal(sys::STDIN);
    }
    crate::engines::process::remember_terminal();
}

/// Ctrl+Z (`process::suspend`, 6.5): `stop` stops v2 until it goes on. While `input(echo:
/// false)` or a block waits, or a program that changed them runs, the terminal first gets back the
/// settings it had before, so the shell shows what is typed while v2 is stopped (dash leaves the
/// terminal as it finds it); once v2 goes on as the foreground job, it has those of the stop again
/// (bash has put its own settings back meanwhile). Gone on in the background (`bg`), v2 waits for the
/// foreground first, stopped by SIGTTOU (`tcdrain`) as its read would be by SIGTTIN: a worker in a
/// session of its own wouldn't be, and would take what is typed for the shell.
pub fn echo_around_stop(stop: impl FnOnce()) {
    let live = ECHO_SAVED.lock().unwrap_or_else(|e| e.into_inner());
    let now = sys::terminal_settings(sys::STDIN);
    let Some(((before, _), now)) = live.zip(now).filter(|((before, read), now)| *read || differ(before, now)) else {
        drop(live);
        return stop();
    };
    if !background() {
        let _ = sys::set_terminal(sys::STDIN, &before);
    }
    stop();
    wait_for_foreground();
    if !background() {
        let _ = sys::set_terminal(sys::STDIN, &now);
    }
}

impl EchoOff {
    /// Echo off, or `None` when stdin isn't a terminal (a pipe or a file reads as usual) or its
    /// mode can't be set.
    fn start() -> Option<EchoOff> {
        use crate::engines::process::TERMINAL_CHANGED;
        use std::sync::atomic::Ordering::SeqCst;
        if !sys::STDIN.is_terminal() {
            return None;
        }
        // In the background (`v2 x.v2 &`, Ctrl+Z then bg) this stops v2 with SIGTTOU until it
        // is the foreground job, so the settings read below are the ones the shell gives it, not
        // its line editor's. Still in the background (SIGTTOU ignored, an orphaned job): read as
        // plain input, leaving the terminal alone.
        wait_for_foreground();
        if background() {
            return None;
        }
        let saved = sys::terminal_settings(sys::STDIN)?;
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        let mut live = ECHO_SAVED.lock().unwrap_or_else(|e| e.into_inner());
        // Set first, so a Ctrl+C right after the change puts it back.
        TERMINAL_CHANGED.store(true, SeqCst);
        if sys::set_terminal(sys::STDIN, &quiet).is_err() {
            TERMINAL_CHANGED.store(false, SeqCst);
            return None;
        }
        *live = Some((saved, true));
        Some(EchoOff { saved })
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        let mut live = ECHO_SAVED.lock().unwrap_or_else(|e| e.into_inner());
        let _ = sys::set_terminal(sys::STDIN, &self.saved);
        *live = None;
        crate::engines::process::TERMINAL_CHANGED.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

thread_local! {
    /// A built program's `input(echo: false)` while it waits (23.6).
    static PROGRAM_ECHO: std::cell::RefCell<Option<EchoOff>> = const { std::cell::RefCell::new(None) };
}

/// A built program's `input(echo: false)`, through the runtime it carries, so that Ctrl+C and
/// Ctrl+Z put the terminal back as in a run (6.5): `off` turns echo off (whether it went off),
/// else back on.
pub(crate) fn program_echo(off: bool) -> bool {
    PROGRAM_ECHO.with(|e| {
        let mut e = e.borrow_mut();
        *e = None;
        if off {
            *e = EchoOff::start();
        }
        e.is_some()
    })
}

/// `len(x)`: chars, bytes, items or entries, or a handle's `op len` (5.10, 11.3).
fn len(it: &mut Interp, args: Vec<Value>, at: Span) -> Exec<Value> {
    Ok(Value::Int(match &args[0] {
        Value::Handle(h) => it.handle_len(h, at)?,
        Value::Str(s) => it.chars.len(s) as i64,
        Value::Bytes(b) => b.len() as i64,
        Value::List(l) => l.borrow().len() as i64,
        Value::Dict(d) => d.borrow().len() as i64,
        other => return type_error(format!("len() needs a str, bytes, list or dict, got {}", other.type_name())),
    }))
}

/// `int(x)` (5.10): floats truncate toward zero; strings are `[+-]?[0-9]+` after trimming.
fn int(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    Ok(Value::Int(match &args[0] {
        Value::Int(n) => *n,
        Value::Bool(b) => *b as i64,
        Value::Float(x) => {
            let t = x.trunc();
            if !x.is_finite() || !(-9_223_372_036_854_775_808.0..9_223_372_036_854_775_808.0).contains(&t) {
                return value_error(format!("cannot convert {} to int", super::value::float_str(*x)));
            }
            t as i64
        }
        Value::Str(s) => {
            let t = s.trim();
            let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return Err(number_text(format!("invalid int: '{s}'"), t, true));
            }
            match t.parse::<i64>() {
                Ok(n) => n,
                Err(_) => return value_error(format!("int out of range: '{s}'")),
            }
        }
        Value::Handle(h) => return number_error("int() can't convert handle", h, true),
        Value::Null => return Err(null_number("int")),
        other => return type_error(format!("int() can't convert {}", other.type_name())),
    }))
}

/// `int("13.5")`, `float("3,7")`, `int("13 Jahre")`: the ValueError, with what the text needs to
/// be (5.10).
fn number_text(message: String, t: &str, int: bool) -> Flow {
    flow("ValueError", message).hint(number_hint(t, int))
}

/// `number_text`'s hint for the trimmed text `t`, which `int()` (`int`) or `float()` can't read.
/// Each says what makes the text one they read, as the user's code can write it.
fn number_hint(t: &str, int: bool) -> Option<String> {
    let f = if int { "int" } else { "float" };
    let number = |x: &str| x.parse::<f64>().is_ok();
    let reads = |x: &str| if int { x.parse::<i64>().is_ok() } else { number(x) };
    // The number the text starts with: digits, a sign, a point or a comma.
    let lead: String = t.chars().take_while(|c| c.is_ascii_digit() || matches!(c, '-' | '+' | '.' | ',')).collect();
    let spaces = |c: char| matches!(c, ' ' | '\u{a0}' | '\u{202f}' | '\u{2009}');
    let parts = || t.split_whitespace();
    if t.is_empty() {
        Some("the text is empty: an empty line from input() is \"\"".to_string())
    } else if t.starts_with("0x") || t.starts_with("0X") {
        Some(format!("{f}() reads decimal digits: for hex text, convert it in a block, as in @py(x) {{ int(x, 16) }}"))
    } else if t.contains('\u{2212}') {
        // `−5`: the minus sign U+2212, which JavaScript's Intl writes (sv-SE, fi-FI).
        let plain = t.replace('\u{2212}', "-");
        let head = "the text has a minus sign U+2212, as Intl writes it";
        Some(if reads(&plain) {
            format!("{head}: {f}(x.replace(\"\u{2212}\", \"-\"))")
        } else if let Some(then) = number_hint(&plain, int) {
            format!("{head}: x = x.replace(\"\u{2212}\", \"-\") changes it; then {then}")
        } else {
            format!("{head}: x.replace(\"\u{2212}\", \"-\") changes it")
        })
    } else if t.contains('_') && number(&t.replace('_', "")) {
        // `1_000`: as a V2 literal it works; as text the _ has to go.
        let g = if reads(&t.replace('_', "")) { f } else { "float" };
        Some(format!("{f}() reads digits without _: {g}(x.replace(\"_\", \"\"))"))
    } else if t.contains(['\u{66b}', '\u{66c}']) && number(&arabic_marks(t).0) {
        // `12٫5`, `1٬234٫5`: U+066B, the Arabic decimal separator, and U+066C, its thousands one.
        let (plain, replaces) = arabic_marks(t);
        let g = if reads(&plain) { f } else { "float" };
        let has = match (t.contains('\u{66c}'), t.contains('\u{66b}')) {
            (true, true) => "U+066C and U+066B, the Arabic thousands and decimal separators",
            (true, false) => "U+066C, the Arabic thousands separator",
            _ => "U+066B, the Arabic decimal separator",
        };
        Some(format!("the text has {has}: {g}(x{replaces})"))
    } else if let Some(h) = grouped_hint(t, int) {
        Some(h)
    } else if parts().count() > 1 && parts().all(number) {
        // `3 4`: without the space, another number.
        let g = if parts().all(reads) { f } else { "float" };
        Some(format!("the text has {} numbers: x.split().map({g}) reads each", parts().count()))
    } else if t.chars().any(spaces) && number(&t.replace(spaces, "")) && parts().filter(|p| p.contains(|c: char| c.is_ascii_digit())).count() == 1 {
        // `- 5`
        let g = if reads(&t.replace(spaces, "")) { f } else { "float" };
        let mut seen: Vec<char> = t.chars().filter(|&c| spaces(c)).collect();
        seen.sort_unstable();
        seen.dedup();
        let removes: String = seen.iter().map(|&c| format!(".replace(\"{}\", \"\")", char_text(c))).collect();
        Some(format!("{f}() reads a number without spaces in it: {g}(x{removes})"))
    } else if let Some((mark, whole)) = thousands(t) {
        // `1.234`, `1,234`: a decimal to some, a thousand and more to others.
        let (what, decimal) = match mark {
            '.' => ("point", "use float(x), or int(float(x)) to drop what is after the point".to_string()),
            _ if int => ("comma", "int(float(x.replace(\",\", \".\"))) drops what is after it".to_string()),
            _ => ("comma", format!("float(x.replace(\",\", \".\")) reads {}", t.replace(',', "."))),
        };
        Some(format!("if the {what} is between thousands, {f}(x.replace(\"{mark}\", \"\")) reads {whole}; if it is a decimal {what}, {decimal}"))
    } else if lead.find(',').is_some_and(|k| k + 1 < lead.len()) && lead.replace(',', ".").parse::<f64>().is_ok() {
        Some("write the decimal point as a point, as in 3.7: x.replace(\",\", \".\") changes it".to_string())
    } else if int && lead.parse::<i64>().is_err() && lead.parse::<f64>().is_ok() {
        Some(if number(t) {
            format!("int() reads whole numbers, as in 13: for {t}, use float(x), or int(float(x)) to drop what is after the point")
        } else {
            format!("int() reads a whole number alone, without other text: float(\"{lead}\") would work")
        })
    } else if t.chars().any(|c| c.is_numeric() && !c.is_ascii_digit()) {
        // `١٢٣`, `１２`: digits of another script, which Python reads once what it refuses is out
        // (`other_digits`). For `int()`, U+066B makes the block `float`, and so does a point that
        // can't be between thousands (`between_thousands`): `१.२३४` is 1234 in de-DE-u-nu-deva, so
        // it stays `int`, which Python refuses instead of reading 1.234.
        let g = if t.contains('\u{66b}') || t.contains('.') && !between_thousands(t, '.') { "float" } else { f };
        let replaces = other_digits(t);
        Some(format!("{f}() reads the digits 0 to 9 only: for other digits, convert in a block, as in @py(x) {{ {g}(x{replaces}) }}"))
    } else if !lead.is_empty() && lead.len() < t.len() && lead.parse::<f64>().is_ok() && !t[lead.len()..].chars().any(char::is_numeric) {
        Some(format!("{f}() reads the number alone, without other text: '{lead}' would work"))
    } else if !t.chars().any(|c| c.is_ascii_digit()) {
        Some("the text has no digits: a number is written with digits, as in 13".to_string())
    } else {
        None
    }
}

/// `1 234,5`, `1’234.5`, `1,234.56`: digits in groups of three after the first one to three, one
/// separator between them (a space, U+00A0, U+202F, U+2009, `'`, U+2019, a comma or a point),
/// perhaps a decimal part, as a locale writes a number: what removes the separator (5.10). One
/// point or comma before three digits and no more (`1.234`) may be a decimal one, and a first
/// group that starts with 0 (`0.123`) is no locale's: `None`. Plain spaces may also be between
/// two numbers (`640 480`), and so may commas; points may be an address's (`192.168.100.200`).
fn grouped_hint(t: &str, int: bool) -> Option<String> {
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    let first = body.bytes().take_while(u8::is_ascii_digit).count();
    let sep = body[first..].chars().next()?;
    if !(1..=3).contains(&first) || body.starts_with('0') || !matches!(sep, ' ' | '\u{a0}' | '\u{202f}' | '\u{2009}' | '\'' | '\u{2019}' | ',' | '.') {
        return None;
    }
    let mut rest = &body[first..];
    let mut groups = 0;
    while let Some(r) = rest.strip_prefix(sep) {
        let b = r.as_bytes();
        if b.len() < 3 || !b[..3].iter().all(u8::is_ascii_digit) || b.get(3).is_some_and(u8::is_ascii_digit) {
            return None;
        }
        rest = &r[3..];
        groups += 1;
    }
    let decimal = match rest.chars().next() {
        None => None,
        Some(d @ ('.' | ',')) if d != sep && rest.len() > 1 && rest[1..].bytes().all(|b| b.is_ascii_digit()) => Some(d),
        _ => return None,
    };
    if groups == 1 && decimal.is_none() && matches!(sep, '.' | ',') {
        return None;
    }
    let (and, swap) = if decimal == Some(',') { (" and a decimal comma", ".replace(\",\", \".\")") } else { ("", "") };
    let f = if int && decimal.is_none() { "int" } else { "float" };
    let name = match sep {
        ' ' => return Some(format!("if the spaces are between thousands, {f}(x.replace(\" \", \"\"){swap}) reads it; if they are between numbers, x{swap}.split().map({f}) reads each")),
        ',' if decimal.is_none() => return Some(format!("if the commas are between thousands, {f}(x.replace(\",\", \"\")) reads it; if they are between numbers, x.split(\",\").map({f}) reads each")),
        '.' if decimal.is_none() => return Some(format!("if the points are between thousands, {f}(x.replace(\".\", \"\")) reads it")),
        '\u{a0}' => "no-break spaces (U+00A0)",
        '\u{202f}' => "narrow no-break spaces (U+202F)",
        '\u{2009}' => "thin spaces (U+2009)",
        '\'' => "apostrophes",
        '\u{2019}' => "apostrophes (U+2019)",
        ',' => "commas",
        _ => "points",
    };
    Some(format!("the text has {name} between thousands{and}: {f}(x.replace(\"{}\", \"\"){swap})", char_text(sep)))
}

/// `1.234`, `-1,234`: one point or comma before exactly three digits, and the text without it;
/// not after a 0 (`0.123`), which is no thousand.
fn thousands(t: &str) -> Option<(char, String)> {
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    let (whole, part) = body.split_once(['.', ','])?;
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    let mark = body[whole.len()..].chars().next()?;
    ((1..=3).contains(&whole.len()) && digits(whole) && !whole.starts_with('0') && part.len() == 3 && digits(part)).then(|| (mark, t.replacen(mark, "", 1)))
}

/// `١٬٢٣٤٫٥` (ar-EG, fa-IR): the text with U+066C, the Arabic thousands separator, taken out and
/// U+066B, the decimal one, as a point, and the replaces a hint writes for that (5.10).
fn arabic_marks(t: &str) -> (String, String) {
    let mut replaces = String::new();
    if t.contains('\u{66c}') {
        replaces.push_str(".replace(\"\u{66c}\", \"\")");
    }
    if t.contains('\u{66b}') {
        replaces.push_str(".replace(\"\u{66b}\", \".\")");
    }
    (t.replace('\u{66c}', "").replace('\u{66b}', "."), replaces)
}

/// The replaces that make `t`, in digits of another script, text Python's `float()` reads (5.10):
/// the bidi marks Intl writes before a sign (U+061C ar-EG, U+200E fa-IR and ps-AF, U+200F ckb),
/// as Python escapes since they are invisible; ASCII commas between thousands (`১,২৩৪.৫` bn-BD;
/// `between_thousands`); and `arabic_marks`' U+066C and U+066B.
fn other_digits(t: &str) -> String {
    let mut replaces: String = ['\u{61c}', '\u{200e}', '\u{200f}'].into_iter().filter(|&c| t.contains(c)).map(|c| format!(".replace(\"\\u{:04x}\", \"\")", c as u32)).collect();
    if between_thousands(t, ',') {
        replaces.push_str(".replace(\",\", \"\")");
    }
    replaces + &arabic_marks(t).1
}

/// Whether the marks `mark` (a comma or a point) in `t`, in digits of another script, can be
/// between thousands, as `grouped_hint` reads ASCII ones: after the sign and bidi marks one to
/// three digits, the first not a zero (`zero_digit`), two or three digits to each next mark (the
/// Indian grouping), three after the last, none in the decimal part (after U+066B or the other of
/// `,` and `.`). So the commas bn, mr, ne and my write with their digits (`১,২৩৪.৫`,
/// `১২,৩৪,৫৬৭.৫`) are, and a decimal comma (`৩,৫`, `০,১২৩`, `১২৩৪,৫৬৭`) is not: taking it out
/// would turn 0.123 into 123.
fn between_thousands(t: &str, mark: char) -> bool {
    let (whole, part) = t.split_once(|c| c != mark && matches!(c, ',' | '.' | '\u{66b}')).unwrap_or((t, ""));
    let mut groups = whole.split(mark);
    let first = groups.next().unwrap_or_default().trim_start_matches(['+', '-', '\u{61c}', '\u{200e}', '\u{200f}']);
    let digits = |g: &str| if g.chars().all(char::is_numeric) { g.chars().count() } else { 0 };
    let rest: Vec<usize> = groups.map(digits).collect();
    (1..=3).contains(&digits(first)) && !first.starts_with(zero_digit) && !part.contains(mark) && rest.last() == Some(&3) && rest.iter().all(|n| (2..=3).contains(n))
}

/// Whether `c` is the zero of its script's digits (`0`, `०`, `০`, `໐`): Unicode encodes decimal
/// digits in runs of ten from zero, so it is a numeric character after numeric ones in tens or
/// none (the math digits run on, ten after ten; Brahmi's follow its twenty numbers).
fn zero_digit(c: char) -> bool {
    let before = (1..=c as u32).map_while(|n| char::from_u32(c as u32 - n).filter(|p| p.is_numeric())).count();
    c.is_numeric() && before % 10 == 0
}

/// A character as a V2 string writes it in a hint: an invisible space as its escape (`\u{a0}`).
fn char_text(c: char) -> String {
    if matches!(c, '\u{a0}' | '\u{202f}' | '\u{2009}') {
        format!("\\u{{{:x}}}", c as u32)
    } else {
        c.to_string()
    }
}

/// `int(input())` once the input has ended (5.10).
fn null_number(f: &str) -> Flow {
    flow("TypeError", format!("{f}() can't convert null"))
        .hint(Some("input() gives null when the input has ended, and a function without return gives null: check for null first"))
}

/// A handle where V2 wants a number (Python's `Decimal` or `Fraction`, a numpy array): the
/// TypeError, with what converts it in its own language (5.10). For `int()` of an integer beyond
/// 64 bits that conversion gives the same handle back, so the hint says what can be done instead.
pub(crate) fn number_error<T>(message: &str, h: &crate::engines::handles::HandleRef, int: bool) -> Exec<T> {
    let tag = &*h.tag;
    let js = matches!(tag, "js" | "ts");
    let hint = if h.is_native() {
        h.native_ops().to_string()
    } else if int && h.big_int() {
        let (digits, float) = if js { ("h.toString()", "Number(h)") } else { ("str(h)", "float(h)") };
        format!("this integer needs more than 64 bits, which V2's int doesn't have: keep the math in the block, or use @{tag}(h) {{ {digits} }} for its digits or @{tag}(h) {{ {float} }}")
    } else {
        let conv = match (js, int) {
            (true, true) => "Math.trunc(Number(h))",
            (true, false) => "Number(h)",
            (false, true) => "int(h)",
            (false, false) => "float(h)",
        };
        format!("convert it in its language, as in @{tag}(h) {{ {conv} }}")
    };
    Err(flow("TypeError", message).hint(Some(hint)))
}

/// `float(x)` (5.10): strings via `f64::from_str` after trimming (`nan`, `inf`, `infinity`), the
/// exponent read whole (`lexer::parse_float`).
fn float(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    Ok(Value::Float(match &args[0] {
        Value::Float(x) => *x,
        Value::Int(n) => *n as f64,
        Value::Bool(b) => *b as i64 as f64,
        Value::Str(s) => match crate::syntax::lexer::parse_float(s.trim()) {
            Ok(x) => x,
            Err(_) => return Err(number_text(format!("invalid float: '{s}'"), s.trim(), false)),
        },
        Value::Handle(h) => return number_error("float() can't convert handle", h, false),
        Value::Null => return Err(null_number("float")),
        other => return type_error(format!("float() can't convert {}", other.type_name())),
    }))
}

/// The most items one `range()` list or `*` repetition makes (5.3): past it, a machine's memory
/// would run out first.
pub(crate) const MAX_ITEMS: u64 = 100_000_000;

/// `range(end)` / `range(start, end, step = 1)`: a list of ints, sized before it is built. One
/// argument is the end; arguments are positional only (5.10).
fn range(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let Value::List(given) = &args[0] else { unreachable!("a rest parameter is a list") };
    let (start, step, count) = range_bounds(&given.borrow())?;
    if count > MAX_ITEMS {
        return Err(flow("ValueError", format!("range too large: a list of {count} items ({MAX_ITEMS} at most)"))
            .hint(Some("for a long loop, write for i in 0..n, which makes no list")));
    }
    let mut items = Vec::new();
    if usize::try_from(count).ok().and_then(|n| items.try_reserve_exact(n).ok()).is_none() {
        return value_error("range too large");
    }
    let mut i = start as i128;
    for _ in 0..count {
        items.push(Value::Int(i as i64));
        i += step as i128;
    }
    Ok(Value::list(items))
}

/// `range()`'s arguments (`given`, its rest parameter): the first item, the step and how many
/// items. A `for` over `range(…)` counts with them without making the list (5.8).
pub(crate) fn range_bounds(given: &[Value]) -> Exec<(i64, i64, u64)> {
    let (start, end, step) = match given {
        [] => return fail("ArityError", "range() missing required argument 'end'"),
        [end] => (&Value::Int(0), end, &Value::Int(1)),
        [start, end] => (start, end, &Value::Int(1)),
        [start, end, step] => (start, end, step),
        more => return fail("ArityError", format!("range() takes 3 positional arguments but {} were given", more.len())),
    };
    let (start, end, step) = (int_arg(start, "range", "start")?, int_arg(end, "range", "end")?, int_arg(step, "range", "step")?);
    if step == 0 {
        return value_error("range() step must not be zero");
    }
    // Number of items: ceil((end - start) / step) when that is positive.
    let span = end as i128 - start as i128;
    let count = if (span > 0) == (step > 0) && span != 0 { (span.abs() + step.unsigned_abs() as i128 - 1) / step.unsigned_abs() as i128 } else { 0 };
    Ok((start, step, count as u64))
}

fn from_json(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let text = str_arg(&args[0], "from_json", "text")?;
    json::parse(text)
}

fn to_json(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let indent = match &args[1] {
        Value::Null => None,
        Value::Int(n) if *n >= 0 => Some(*n as usize),
        Value::Int(n) => return value_error(format!("to_json() argument 'indent' must be >= 0, got {n}")),
        other => {
            return type_error(format!("to_json() argument 'indent' must be an int or null, got {}", other.type_name()))
        }
    };
    Ok(Value::Str(json::stringify(&args[0], indent)?.into()))
}

/// `read_file(path, binary: false)`: relative to the working directory; text is strict UTF-8
/// without one leading BOM (Windows tools write one), no newline translation (5.10).
fn read_file(it: &mut Interp, args: Vec<Value>, at: Span) -> Exec<Value> {
    let path = str_arg(&args[0], "read_file", "path")?;
    shell_shorthand("read", path)?;
    let binary = bool_arg(&args[1], "read_file", "binary")?;
    slash_after_a_file("read", path)?;
    let read = read_path(path);
    // As `input`: a pipe that Ctrl+C closed hasn't ended.
    stop_if_interrupted();
    let mut bytes = match read {
        Ok(Some(b)) => b,
        // More than a str or bytes holds: a huge file, or a device that never ends (/dev/zero).
        Ok(None) => {
            // Forms that give a block's value (a `with` statement gives none). A device has no
            // end to seek from: it would be read until the memory runs out.
            let first = r#"for its first MiB: @py(path) { open(path, "rb").read(1 << 20) }"#;
            let hint = if std::fs::metadata(path).is_ok_and(|m| m.is_file()) {
                format!(r#"{first}; for its last: @py(path) {{ f = open(path, "rb"); f.seek(-(1 << 20), 2); f.read() }}"#)
            } else {
                first.to_string()
            };
            return Err(flow("IOError", format!("cannot read '{}': it holds more than 1 GiB, the most V2 reads at once: read it in pieces in a block", shown_path(path))).hint(Some(hint)));
        }
        Err(e) => {
            // A relative path starts in the folder v2 runs in; the file may be next to the script.
            let p = std::path::Path::new(path);
            let beside = it.sm.file(at.file).path.parent().filter(|dir| e.kind() == std::io::ErrorKind::NotFound && p.is_relative() && dir.join(p).is_file());
            let hint = beside.map(|_| {
                format!("relative paths start in the folder you ran v2 from; for the file next to the script: read_file({})", super::module::beside_script(path))
            });
            return file_error_hint("read", path, &e, hint);
        }
    };
    if binary {
        return Ok(Value::Bytes(bytes.into()));
    }
    const MARK: &[u8] = b"\xEF\xBB\xBF";
    let mark = if bytes.starts_with(MARK) { MARK.len() } else { 0 };
    bytes.drain(..mark);
    match String::from_utf8(bytes) {
        Ok(text) => Ok(Value::Str(text.into())),
        Err(e) => {
            // The file as it is again.
            let (e, mut bytes) = (e.utf8_error(), e.into_bytes());
            bytes.splice(..0, MARK[..mark].iter().copied());
            let kind = not_utf8_kind(&bytes, true);
            // A log another program is still writing: a code page's advice would garble it.
            if kind.ends_with("Windows-1252") && cut_utf8(&bytes[..mark + e.valid_up_to()], &e) {
                return Err(flow("IOError", format!("'{}' is UTF-8 but ends inside a character (a program may still be writing it)", shown_path(path)))
                    .hint(Some(r#"read it again once it is written, or without the cut character: @py(path) { open(path, encoding="utf-8-sig", errors="ignore", newline="").read() }"#)));
            }
            // Text in another encoding is read by a block that knows it (V2's strings are UTF-8).
            let fix = match kind {
                k if k.ends_with("binary data") => "read it with binary: true".to_string(),
                k if k.starts_with("it is UTF-16") => "save it as UTF-8, or read it in a @py block: @py(path) { open(path, encoding=\"utf-16\").read() }".to_string(),
                k if k.starts_with("it is UTF-32") => "save it as UTF-8, or read it in a @py block: @py(path) { open(path, encoding=\"utf-32\").read() }".to_string(),
                _ => format!("save it as UTF-8, or read it in a @py block with {}", code_page_way()),
            };
            Err(flow("IOError", format!("'{}' is not valid UTF-8: {kind}", shown_path(path))).hint(Some(fix)))
        }
    }
}

/// The bytes at `path`, or `None` past `process::read_cap()` (1 GiB), read no further, so a
/// device that never ends can't use up the memory (5.10). Standard input by any of its
/// names is V2's own stream, as for input(): what input() holds comes first, then the rest from
/// where the descriptor is (after what the shell read, for a file). Opened again, a pipe would
/// lose the one and a file would start over.
fn read_path(path: &str) -> std::io::Result<Option<Vec<u8>>> {
    let cap = process::read_cap();
    let mut buf = Vec::new();
    if matches!(path, "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0") {
        return Ok(super::stdin::rest(cap, &mut buf)?.then_some(buf));
    }
    let file = std::fs::File::open(path)?;
    // A regular file says its size: one too big is refused before it is read.
    let size = file.metadata().ok().filter(std::fs::Metadata::is_file).map_or(0, |m| m.len());
    if size > cap as u64 {
        return Ok(None);
    }
    Ok(process::read_capped(file, cap, size as usize, &mut buf)?.then_some(buf))
}

/// `write_file(path, data, append: false)`: a str as UTF-8 or bytes as is; creates or
/// truncates, or with `append` adds to the end, creating a missing file (5.10).
fn write_file(it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let path = str_arg(&args[0], "write_file", "path")?;
    shell_shorthand("write", path)?;
    let bytes: &[u8] = match &args[1] {
        Value::Str(s) => s.as_bytes(),
        Value::Bytes(b) => b,
        other => {
            let hint = match other {
                Value::List(_) => Some(r#"write one item per line with xs.join("\n") (read it back with read_file(f).lines()), or the whole list with to_json(xs)"#),
                Value::Dict(_) => Some("write it as JSON with to_json(d) (read it back with from_json(read_file(f)))"),
                Value::Int(_) | Value::Float(_) | Value::Bool(_) => Some("write it as text with str(x)"),
                _ => None,
            };
            return Err(flow("TypeError", format!("write_file() argument 'data' must be a str or bytes, got {}", other.type_name())).hint(hint));
        }
    };
    let append = bool_arg(&args[2], "write_file", "append")?;
    // `write_file("/dev/stdout", data)`: V2's own stdout or stderr, written through V2's own
    // stream, so it comes after what print wrote and a redirected file isn't opened again at its
    // start and cut short (5.10).
    match path {
        "/dev/stdout" | "/dev/fd/1" | "/proc/self/fd/1" => {
            it.out.write_bytes(bytes)?;
            return Ok(Value::Null);
        }
        "/dev/stderr" | "/dev/fd/2" | "/proc/self/fd/2" => return to_stderr(it, bytes),
        _ => {}
    }
    slash_after_a_file("write", path)?;
    let r = if append {
        std::fs::OpenOptions::new().append(true).create(true).open(path).and_then(|mut f| f.write_all(bytes))
    } else {
        std::fs::write(path, bytes)
    };
    match r {
        Ok(()) => Ok(Value::Null),
        Err(e) => file_error("write", path, &e),
    }
}

/// A path that ends in a slash (`f.txt/`, `f.txt/.`: `module::trim_separators`) names a folder:
/// refused before the OS sees it, with a hint, when the name before the slash is a file (or a
/// device: not a folder), or, for a write, nothing in a folder that is there (5.10). A folder, or a
/// link to one, goes on, and so does `/`, which has no name: what is wrong with it is the OS's.
fn slash_after_a_file(verb: &str, path: &str) -> Exec<()> {
    let name = super::module::trim_separators(path);
    if name.len() == path.len() || std::path::Path::new(name).file_name().is_none() {
        return Ok(());
    }
    let why = match std::fs::metadata(name) {
        Ok(m) if m.is_dir() => return Ok(()),
        Ok(m) if m.is_file() => "it is a file, not a folder",
        Ok(_) => "it is not a folder",
        // A link that leads nowhere, or a folder on the way that isn't there, is the OS's to say.
        Err(_) if verb == "write" && std::fs::symlink_metadata(name).is_err() && std::path::Path::new(name).parent().is_some_and(|d| d.as_os_str().is_empty() || d.is_dir()) => {
            "with the slash at its end it names a folder, which isn't there"
        }
        Err(_) => return Ok(()),
    };
    let data = if verb == "write" { ", …" } else { "" };
    Err(flow("IOError", format!("cannot {verb} '{}': {why}", shown_path(path)))
        .hint(Some(format!("leave out the slash at its end: {}({}{data})", builtin_name(verb), quoted_text(name)))))
}

/// `exists(path)`: whether `fs::metadata` succeeds, symlinks followed. Only a path a shell would
/// expand is an error (5.10).
fn exists(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let path = str_arg(&args[0], "exists", "path")?;
    if path.is_empty() {
        return Ok(Value::Bool(false));
    }
    // `exists("~/.config/x")` would be false for a file that is there: refused as in the others.
    shell_shorthand("check", path)?;
    Ok(Value::Bool(std::fs::metadata(path).is_ok()))
}

/// `list_dir(path)`: the entry names, sorted by code point (5.10).
fn list_dir(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let path = str_arg(&args[0], "list_dir", "path")?;
    shell_shorthand("list", path)?;
    let failed = |e: std::io::Error| file_error("list", path, &e);
    let entries = match std::fs::read_dir(path) {
        Ok(rd) => rd,
        Err(e) => return failed(e),
    };
    let mut names = Vec::new();
    for entry in entries {
        let name = match entry {
            Ok(entry) => entry.file_name(),
            Err(e) => return failed(e),
        };
        match name.into_string() {
            Ok(name) => names.push(name),
            Err(bad) => {
                let shown = shown_path(&bad.to_string_lossy());
                // A name that can't be renamed (an upload, a share): a block lists the folder as bytes.
                return Err(flow("IOError", format!("cannot list '{}': the name '{shown}' is not valid UTF-8 (\u{FFFD} marks what isn't), and V2's strings are: rename it", shown_path(path)))
                    .hint(Some("to list such names as they are, keep them as bytes in a @py block: @py(d) { import os; os.listdir(os.fsencode(d)) }, and open one there with os.path.join(os.fsencode(d), name)")));
            }
        }
    }
    names.sort();
    Ok(Value::list(names.into_iter().map(|n| Value::Str(n.into())).collect()))
}

/// `make_dir(path)`: with any missing parents; an existing folder is fine (5.10).
fn make_dir(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let path = str_arg(&args[0], "make_dir", "path")?;
    shell_shorthand("create", path)?;
    match std::fs::create_dir_all(path) {
        Ok(()) => Ok(Value::Null),
        Err(e) => file_error("create", path, &e),
    }
}

/// `remove_file(path)`: a file, never a folder; a link, not what it points to, as `rm` does
/// (5.10); written with a slash at its end (`link/`) it names the folder, refused as one.
fn remove_file(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let path = str_arg(&args[0], "remove_file", "path")?;
    shell_shorthand("remove", path)?;
    slash_after_a_file("remove", path)?;
    match std::fs::remove_file(path) {
        Ok(()) => Ok(Value::Null),
        Err(e) => file_error("remove", path, &e),
    }
}

/// `script_dir()`: the folder of the file containing the call, not the entry file's (5.10).
fn script_dir(it: &mut Interp, _args: Vec<Value>, at: Span) -> Exec<Value> {
    let path = &it.sm.file(at.file).path;
    Ok(Value::str(&path.parent().unwrap_or(path).to_string_lossy()))
}

/// Whether `name` is a program in a node_modules/.bin of the current folder or one above it.
fn npm_tool(name: &str) -> bool {
    if name.contains('/') {
        return false;
    }
    let Ok(cwd) = std::env::current_dir() else { return false };
    cwd.ancestors().map(|d| d.join("node_modules").join(".bin")).any(|bin| bin.join(name).is_file())
}

/// A named argument a builtin doesn't take, that people try: what to write instead.
pub(crate) fn named_hint(builtin: &str, name: &str) -> Option<String> {
    if builtin != "exec" || !matches!(name, "env" | "cwd" | "dir" | "environment") {
        return None;
    }
    Some(r#"exec takes argv and input only: for a variable or another folder, start a shell, as in exec(["sh", "-c", "cd web && NODE_ENV=production npm run build"])"#.to_string())
}

/// `exec(argv, input = null)`: a program run without a shell, found like an engine command
/// (7.5) with the cwd as base; its outputs captured whole and decoded leniently, its tree
/// killed when it ends. Returns `{code, stdout, stderr}`; a non-zero code is not an error (5.10).
fn exec(it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let items = match &args[0] {
        Value::List(l) => l.borrow().clone(),
        // `exec("git status")`: its words, as the list exec takes; a program's path with a space
        // stays whole.
        Value::Str(s) => {
            let whole = std::path::Path::new(&**s).is_file();
            let words: Vec<&str> = if whole { vec![&**s] } else { s.split_whitespace().collect() };
            if words.is_empty() {
                return type_error("exec() argument 'argv' must be a list, got str");
            }
            // `exec("cd web")`: a command of the shell needs the shell, so the list alone won't do.
            if let Some(h) = shell_command_hint(words[0], s.trim().strip_prefix(words[0]).unwrap_or_default(), "") {
                return Err(flow("TypeError", "exec() argument 'argv' must be a list, got str").hint(Some(h)));
            }
            let list = if !whole && shell_line(s) { format!("\"sh\", \"-c\", {}", quoted_text(s)) } else { words.iter().map(|w| quoted_text(w)).collect::<Vec<_>>().join(", ") };
            return type_error(format!("exec() argument 'argv' must be a list, got str — as in exec([{list}]): exec runs a program, without a shell"));
        }
        other => return type_error(format!("exec() argument 'argv' must be a list, got {}", other.type_name())),
    };
    let mut argv = Vec::with_capacity(items.len());
    for (i, v) in items.iter().enumerate() {
        match v {
            // Rust's "nul byte found in provided data" would name the program, not the item.
            Value::Str(s) if s.contains('\0') => {
                return value_error(format!("exec() argument 'argv' holds a NUL character at [{i}]: {}: a program's name and arguments can't contain one", quoted_text(s)));
            }
            Value::Str(s) => argv.push(OsString::from(&**s)),
            other => return type_error(format!("exec() argument 'argv' must hold only str, got {} at [{i}]", other.type_name())),
        }
    }
    let Some(Value::Str(name)) = items.first() else {
        return value_error("exec() argument 'argv' must not be empty");
    };
    let name: &str = name;
    let input = match &args[1] {
        Value::Null => None,
        Value::Str(s) => Some(s.as_bytes().to_vec()),
        Value::Bytes(b) => Some(b.to_vec()),
        other => return type_error(format!("exec() argument 'input' must be a str, bytes or null, got {}", other.type_name())),
    };
    let lookup = Lookup::from_env();
    argv[0] = match first_program(name, &lookup) {
        Some(p) => p.into_os_string(),
        None if name.contains('/') => {
            let p: std::path::PathBuf = lookup.cwd.join(name).components().collect();
            if p.is_dir() {
                return io_error(format!("exec: cannot start '{name}': it is a folder, not a program"));
            }
            if std::fs::metadata(&p).is_err_and(|e| matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR))) {
                let (why, hint) = match shorthand(name) {
                    Some((why, hint)) => (why, Some(hint)),
                    None => ("there is no such file".to_string(), words_hint(name, &items, &lookup).or_else(|| unexpanded_hint(name))),
                };
                return Err(flow("IOError", format!("exec: cannot start '{name}': {why}")).hint(hint));
            }
            // A path that names nothing usable, or goes through a folder that may not be entered:
            // starting it gives the OS's reason.
            p.into_os_string()
        }
        None => {
            // `env -i`, cron: nothing was searched (round 16).
            let unset = lookup.path.as_ref().is_none_or(|p| p.is_empty());
            let why = if unset { "not found, as PATH isn't set: set it, or give the program's full path" } else { "not found on PATH" };
            // Ubuntu has python3 and no python.
            let python3 = (name == "python" && !unset).then(|| first_program("python3", &lookup)).flatten();
            // A program in the current folder: V2 looks only on PATH, as a shell does (5.10).
            let here = first_program(&format!("./{name}"), &lookup).and_then(|p| p.file_name().map(|f| f.to_string_lossy().into_owned()));
            let (rest, more) = items[1..].split_at(items.len().min(2) - 1);
            let hint = if let Some(hint) = shell_command_hint(name, &joined(rest), &joined(more)) {
                Some(hint)
            } else if python3.is_some() {
                Some("this system names it python3: write exec([\"python3\", …])".to_string())
            } else if let Some(file) = here {
                let shown = format!("./{file}");
                unmarked_hint(&lookup.cwd.join(&file), &shown, true)
                    .or_else(|| Some(format!("V2 doesn't look in the current folder for a bare name: write exec([{}])", quoted_text(&shown))))
            } else {
                // A tool an npm package installed for the project (prettier, tsc, eslint).
                npm_tool(name)
                    .then(|| format!("{name} is in node_modules/.bin, where npm puts a package's programs: run it with npx, as in exec([\"npx\", {}, …])", quoted_text(name)))
                    .or_else(|| words_hint(name, &items, &lookup))
                    .or_else(|| unexpanded_hint(name))
            };
            return Err(flow("IOError", format!("exec: cannot start '{name}': {why}")).hint(hint));
        }
    };
    it.out.flush_or_stop();
    // A Python program writes a pipe in the locale's encoding: UTF-8 instead, unless the user
    // chose (5.10).
    let utf8 = std::env::var_os("PYTHONIOENCODING").is_none().then(|| (OsString::from("PYTHONIOENCODING"), OsString::from("utf-8")));
    // The program sees the name as written (`ls`), as from a shell (7.5).
    crate::build::packed::starting(crate::build::trial::EXEC, "".as_ref(), &mut Vec::new());
    let ran = process::run_captured_as(&argv, Some(std::ffi::OsStr::new(name)), None, utf8.as_slice(), None, input);
    // A signal that came while the program ran (its own `kill $PPID` too) ends the run here.
    stop_if_interrupted();
    let c = match ran {
        Ok(c) => c,
        Err(e) => {
            let file = std::path::Path::new(&argv[0]);
            let lost = if e.code == Some(libc::ENOENT) { lost_interpreter(file) } else { None };
            let why = lost.as_ref().map_or(e.reason, |p| format!("its #! line names '{}', which isn't there", shown_path(p)));
            // A command line that is too long.
            let hint = (e.code == Some(libc::E2BIG))
                .then(|| "pass the data another way: as input (one per line), in a file, or a part at a time".to_string())
                .or_else(|| match lost {
                    Some(p) if p.ends_with('\r') => Some("the file's lines end as on Windows (\\r\\n): save it with Unix line ends (\\n)".to_string()),
                    Some(p) if !p.contains('/') => Some(format!("a #! line needs the program's full path, as in #!/usr/bin/env {p}")),
                    _ => None,
                })
                .or_else(|| unmarked_hint(file, name, false))
                .or_else(|| script_hint(name).filter(|_| file.is_file()));
            return Err(flow("IOError", format!("exec: cannot start '{name}': {why}")).hint(hint));
        }
    };
    // Past what a str holds: an endless program (`yes`), or a zip bomb unpacked to stdout.
    if c.too_much {
        return io_error(format!("exec: '{}' wrote more than 1 GiB of output: send it to a file in the command, or read it in pieces in a block", shown_path(name)));
    }
    let code = match (c.status.code, c.status.signal) {
        (_, Some(signal)) => 128 + signal as i64,
        (Some(code), None) => code as i64,
        (None, None) => -1,
    };
    let mut result = DictMap::new();
    result.insert(Rc::from("code"), Value::Int(code));
    result.insert(Rc::from("stdout"), Value::Str(child_text(c.stdout).into()));
    result.insert(Rc::from("stderr"), Value::Str(child_text(c.stderr).into()));
    Ok(Value::dict(result))
}

/// `sleep(seconds)` on the interpreter thread; an interrupt still ends the run through the
/// watchdog (5.10, 6.5).
fn sleep(it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let (secs, shown) = match &args[0] {
        Value::Int(n) => (*n as f64, n.to_string()),
        Value::Float(x) => (*x, float_str(*x)),
        other => return type_error(format!("sleep() argument 'seconds' must be an int or float, got {}", other.type_name())),
    };
    if secs < 0.0 {
        return value_error(format!("sleep() argument 'seconds' must not be negative, got {shown}"));
    }
    match Duration::try_from_secs_f64(secs) {
        Ok(d) => {
            // What was printed before a wait is out during it, and survives an interrupt.
            it.out.flush_or_stop();
            std::thread::sleep(d)
        }
        Err(_) => return value_error(format!("sleep() argument 'seconds' is out of range: {shown}")),
    }
    Ok(Value::Null)
}

/// `time()`: seconds since 1970-01-01 UTC as a float (5.10).
fn time(_it: &mut Interp, _args: Vec<Value>, _at: Span) -> Exec<Value> {
    Ok(Value::Float(match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }))
}

/// `min`/`max`: the arguments, or a single list argument's items; all numbers or all strings.
/// An item replaces the best only when strictly smaller (larger), so the first wins ties (5.10).
fn extreme(args: Vec<Value>, name: &str, want: Ordering) -> Exec<Value> {
    let Value::List(values) = &args[0] else { unreachable!("the rest parameter is a list") };
    let values = values.borrow();
    let only;
    let items = match &values[..] {
        [Value::List(l)] => {
            only = l.borrow();
            &only[..]
        }
        all => all,
    };
    let Some(first) = items.first() else { return value_error(format!("{name}() of an empty list")) };
    let kind = |v: &Value| match v {
        Value::Int(_) | Value::Float(_) => Some(0),
        Value::Str(_) => Some(1),
        _ => None,
    };
    if let Some(bad) = items.iter().find(|v| kind(v).is_none()) {
        let hint = handle_hint(bad, &format!("{name}(h)"), &format!("Math.{name}(...h)"), &format!("math.{name}(table.unpack(h))"));
        return type_error(format!("{name}() needs numbers or strings, got {}{hint}", bad.type_name()));
    }
    if let Some(other) = items.iter().find(|v| kind(v) != kind(first)) {
        return type_error(format!("{name}() can't compare {} and {}", first.type_name(), other.type_name()));
    }
    let mut best = first.clone();
    for x in &items[1..] {
        if order(x, &best, name)? == Some(want) {
            best = x.clone();
        }
    }
    Ok(best)
}

/// `sum(xs)`: a list of numbers folded from `0` with 5.3's `+` (5.10).
fn sum(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let items = match &args[0] {
        Value::List(l) => l.borrow(),
        other => return type_error(format!("sum() argument 'xs' must be a list, got {}", other.type_name())),
    };
    let mut total = Value::Int(0);
    for (i, x) in items.iter().enumerate() {
        total = match (&total, x) {
            (Value::Int(a), Value::Int(b)) if a.checked_add(*b).is_some() => Value::Int(a + b),
            (Value::Float(a), Value::Float(b)) => Value::Float(a + b),
            (_, Value::Int(_) | Value::Float(_)) => binop(BinOp::Add, &total, x)?,
            _ => return type_error(format!("sum() needs a list of numbers, got {} at [{i}]", x.type_name())),
        };
    }
    Ok(total)
}

/// `abs(x)` of an int (overflow is a ValueError) or a float (5.10).
fn abs(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    match &args[0] {
        Value::Int(n) => match n.checked_abs() {
            Some(a) => Ok(Value::Int(a)),
            None => value_error("integer overflow in abs()"),
        },
        Value::Float(x) => Ok(Value::Float(x.abs())),
        other => type_error(format!("abs() needs an int or float, got {}", other.type_name())),
    }
}

/// `round(x, digits = 0)`: a float printed as `${x:.Nf}` prints it (ties to even on the exact
/// binary value) and read back; `digits` 0 gives an int. An int comes back unchanged (5.10).
fn round(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let digits = int_arg(&args[1], "round", "digits")?;
    if digits < 0 {
        return value_error(format!("round() argument 'digits' must be >= 0, got {digits}"));
    }
    let x = match &args[0] {
        Value::Int(n) => return Ok(Value::Int(*n)),
        Value::Float(x) => *x,
        other => return type_error(format!("round() argument 'x' must be an int or float, got {}", other.type_name())),
    };
    if digits == 0 {
        // NaN, infinity and floats beyond i64 have no int, as in int() (5.10).
        return match format!("{x:.0}").parse::<i64>() {
            Ok(n) if x.is_finite() => Ok(Value::Int(n)),
            _ => value_error(format!("cannot convert {} to int", float_str(x))),
        };
    }
    // No f64 needs more than 323 decimals.
    if digits >= 324 || !x.is_finite() {
        return Ok(Value::Float(x));
    }
    let text = format!("{x:.prec$}", prec = digits as usize);
    Ok(Value::Float(text.parse().expect("a formatted finite float")))
}

/// `div(a, b)`: integer division rounded down, so `div(a, b) * b + a % b == a` (5.10).
fn div(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let a = int_arg(&args[0], "div", "a")?;
    let b = int_arg(&args[1], "div", "b")?;
    if b == 0 {
        return value_error("division by zero");
    }
    let Some(q) = a.checked_div(b) else { return value_error("integer overflow in div()") };
    Ok(Value::Int(if a % b != 0 && (a < 0) != (b < 0) { q - 1 } else { q }))
}

/// `assert(cond, message = "assertion failed")`: a falsy `cond` throws an AssertionError at
/// the call (5.10).
fn assert(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let message = str_arg(&args[1], "assert", "message")?;
    if args[0].truthy() {
        Ok(Value::Null)
    } else {
        fail("AssertionError", message)
    }
}

/// `env(name, default = null)`, decoded lossily (5.10).
fn env(_it: &mut Interp, mut args: Vec<Value>, _at: Span) -> Exec<Value> {
    let name = str_arg(&args[0], "env", "name")?;
    if name.contains('\0') {
        return value_error(format!("invalid environment variable name: {}: a name can't contain a NUL character", quoted_text(name)));
    }
    if name.is_empty() || name.contains('=') {
        return value_error(format!("invalid environment variable name: '{name}'"));
    }
    Ok(match std::env::var_os(name) {
        Some(v) => Value::Str(v.to_string_lossy().into_owned().into()),
        None => args.pop().unwrap_or(Value::Null),
    })
}

/// `exit(code = 0)`: ends the run at once; no `catch` or `finally` runs (5.8, 5.10).
fn exit(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let code = int_arg(&args[0], "exit", "code")?;
    Err(match i32::try_from(code) {
        Ok(c) => Flow::Exit(c),
        Err(_) => flow("ValueError", format!("exit code {code} is out of range"))
            .hint(Some("exit() takes a code from -2147483648 to 2147483647, and a shell sees only 0-255: use those for a code a shell checks")),
    })
}

/// A `str` argument, or `TypeError: print() argument 'sep' must be a str, got int`.
#[inline]
pub fn str_arg<'a>(v: &'a Value, func: &str, param: &str) -> Exec<&'a str> {
    match v {
        Value::Str(s) => Ok(s),
        _ => not_a_str(v, func, param),
    }
}

#[cold]
fn not_a_str<T>(v: &Value, func: &str, param: &str) -> Exec<T> {
    match v {
        // A pathlib.Path or a JS URL: its text is str(h).
        Value::Handle(h) => {
            let hint = if h.is_native() { h.native_ops().to_string() } else { format!("pass its text, as in {func}(str(h))") };
            Err(flow("TypeError", format!("{func}() argument '{param}' must be a str, got handle")).hint(Some(hint)))
        }
        other => type_error(format!("{func}() argument '{param}' must be a str, got {}", other.type_name())),
    }
}

/// A `bool` argument, or `TypeError: read_file() argument 'binary' must be a bool, got int`.
pub fn bool_arg(v: &Value, func: &str, param: &str) -> Exec<bool> {
    match v {
        Value::Bool(b) => Ok(*b),
        other => type_error(format!("{func}() argument '{param}' must be a bool, got {}", other.type_name())),
    }
}

/// `print(...values, sep: " ", end: "\n", stderr: false)`: one write to `Out`, or with
/// `stderr` one write to the host's stderr after flushing `Out` (5.10).
fn print(it: &mut Interp, args: Vec<Value>, at: Span) -> Exec<Value> {
    let sep = str_arg(&args[1], "print", "sep")?;
    let end = str_arg(&args[2], "print", "end")?;
    let on_stderr = bool_arg(&args[3], "print", "stderr")?;
    let Value::List(values) = &args[0] else { unreachable!("the rest parameter is a list") };
    // The rest parameter's list was made for this call: its items are taken, not copied.
    let values = std::mem::take(&mut *values.borrow_mut());
    // The whole text first, so a value that can't be shown prints nothing (5.10); a string or an
    // int goes straight in.
    let mut text = String::with_capacity(24);
    for (i, v) in values.iter().enumerate() {
        if i > 0 {
            text.push_str(sep);
        }
        match v {
            Value::Str(s) => text.push_str(s),
            Value::Int(n) => super::value::push_int(&mut text, *n),
            _ => text.push_str(&it.str_of(v, at)?),
        }
    }
    text.push_str(end);
    if !on_stderr {
        it.out.write_str(&text)?;
        return Ok(Value::Null);
    }
    to_stderr(it, text.as_bytes())
}

/// `print(stderr: true)` and `write_file("/dev/stderr", …)`: one write to the host's stderr
/// after `Out` is flushed, so on one stream the text keeps program order (5.10).
pub(crate) fn to_stderr(it: &mut Interp, bytes: &[u8]) -> Exec<Value> {
    it.out.flush_or_stop();
    match write_stderr(bytes) {
        Ok(()) => Ok(Value::Null),
        Err(e) => io_error(format!("cannot write to stderr: {}", os_message(&e))),
    }
}

/// Program text for the host's stderr (`print(stderr: true)`, a block's stderr text, 9.9), written
/// at once. A reader that went away (`v2 x.v2 2>&1 | head`) stops the run quietly with 141, as on
/// stdout (6.5); another failure is returned.
pub fn write_stderr(bytes: &[u8]) -> std::io::Result<()> {
    stop_if_interrupted();
    let r = {
        let mut err = std::io::stderr().lock();
        err.write_all(bytes).and_then(|_| err.flush())
    };
    match r {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => process::exit_broken_pipe(),
        Err(e) => Err(e),
        Ok(()) => {
            wrote_stderr(bytes);
            Ok(())
        }
    }
}

/// `error(type, message, data = null)`: an error value with no location until raised (5.9).
fn error(_it: &mut Interp, args: Vec<Value>, _at: Span) -> Exec<Value> {
    let kind = str_arg(&args[0], "error", "type")?;
    if kind.is_empty() {
        return fail("ValueError", "error() argument 'type' must not be empty");
    }
    str_arg(&args[1], "error", "message")?;
    let [Value::Str(kind), Value::Str(message), data] = &args[..] else { unreachable!("two strs and any data") };
    Ok(Value::Error(Rc::new(super::error::ErrorValue::with_data(kind.into(), message.clone(), data.clone()))))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn output_cut_inside_its_last_character_stays_utf8() {
        // 5.10: UTF-8 cut inside its last character (`head -c`): only that one is U+FFFD.
        let cut = "Łódź utf8\nŁódź".as_bytes();
        let cut = &cut[..cut.len() - 1];
        assert_eq!(child_text(cut.to_vec()), "Łódź utf8\nŁód\u{FFFD}");
    }

    #[test]
    fn utf16_output_is_decoded() {
        // With a byte order mark; an odd last byte is U+FFFD.
        let mut bom = vec![0xFF, 0xFE];
        bom.extend(utf16le("héllo 日本"));
        assert_eq!(child_text(bom.clone()), "héllo 日本");
        bom.push(b'x');
        assert_eq!(child_text(bom), "héllo 日本\u{FFFD}");
        let be: Vec<u8> = [0xFE, 0xFF].into_iter().chain("ok".encode_utf16().flat_map(u16::to_be_bytes)).collect();
        assert_eq!(child_text(be), "ok");
        // Without one it is taken for UTF-8.
        let plain = utf16le("Ubuntu\r\ndocker-desktop\r\n");
        assert_eq!(child_text(plain.clone()), String::from_utf8_lossy(&plain).into_owned());
        // UTF-8, and binary data with NULs on both sides, stay as they were.
        assert_eq!(child_text("café\n".into()), "café\n");
        let ints = [1u8, 0, 0, 0, 2, 0, 0, 0];
        assert_eq!(child_text(ints.to_vec()), String::from_utf8_lossy(&ints));
    }

}
