//! Engine sessions: one worker process per bridged engine for the whole run, its state machine,
//! the handshake, the re-entrant request loop and shutdown (INTERNALS ch. 8, 9.7-9.10). The
//! child-process rules and the watchdog are in `engines/process`; frames in `engines/vep`;
//! values in `codec/vep`.

use std::ffi::OsString;
use std::io::{IsTerminal, Read, Write};
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value as Json};

use super::handles::{CallableTable, ReleaseQueue};
use super::process::{self, ChildProc, ExitInfo, Pipe, Spawn, Threads, TimerGuard};
use super::resolve::ResolvedEngine;
use super::spec::VersionPattern;
use super::vep::{self, Caps, Frame, FrameReader, Hello, Part, Stream, Target, TooLong, WriteErr};
use crate::codec::vep::{plain_frame, PlainFrame, Wire};
use crate::runtime::error::{flow, ErrorValue, Exec, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::stdin;
use crate::runtime::value::{Callable, Value};
use crate::syntax::span::Span;

pub type SessionId = usize;

/// Cross-language crossings in progress at most, across all engines (9.7, DOCS 8.4).
pub const MAX_XDEPTH: u32 = 64;

/// What each worker has after `bye` to end in, not counting the time it waits for a CPU (8.7); one
/// whose output has ended, to end by itself (8.6).
const GRACE: Duration = Duration::from_secs(1);
/// The most all of them have, waits for a CPU included.
const BUSY_GRACE: Duration = Duration::from_secs(10);
/// How often the end looks at their threads.
const LOOK: Duration = Duration::from_millis(100);

/// A worker that got `bye` and hasn't ended (8.7).
struct Ending {
    id: SessionId,
    /// At the last look.
    threads: Threads,
    /// Since `bye`: the time, how much of it a thread waited for a CPU, and the CPU time of all.
    time: Duration,
    waited: Duration,
    ran: Duration,
}

impl Ending {
    /// Its threads are `now`, `passed` after the last look.
    fn look(&mut self, now: Threads, passed: Duration) {
        let mut waited = Duration::ZERO;
        for (id, t) in &now {
            let was = self.threads.get(id).copied().unwrap_or_default();
            self.ran += t.ran.saturating_sub(was.ran);
            let waits_still = t.ready && (t.ran, t.waited) == (was.ran, was.waited);
            waited += if waits_still { passed } else { t.waited.saturating_sub(was.waited) };
        }
        self.time += passed;
        self.waited += waited.min(passed);
        self.threads = now;
    }

    /// How much of its `GRACE` is over. Threads that take the CPU from each other wait too, so what
    /// they ran counts by itself, but for no more than the time.
    fn used(&self) -> Duration {
        (self.time - self.waited).max(self.ran.min(self.time))
    }
}

/// Why a session stopped (8.1).
#[derive(Debug)]
pub enum DeadReason {
    SpawnFailed(Rc<ErrorValue>),
    StartupTimeout(Duration),
    CallTimeout(Duration),
    Protocol,
    Exited { exit: Option<ExitInfo>, during: Option<Rc<str>>, at: Option<Span> },
}

/// 8.1's states after spawning (a session is created when its worker starts).
#[derive(Debug)]
pub enum State {
    Handshaking,
    Ready,
    Closing,
    Closed,
    Dead(DeadReason),
}

pub struct Timeouts {
    pub startup: Option<Duration>,
    pub call: Option<Duration>,
}

/// A host request awaiting its reply (9.7).
struct Pending {
    id: u64,
    /// What the request does, for messages: `a call to 'ratio'`.
    name: Rc<str>,
    timer: Option<TimerGuard>,
    startup: bool,
    /// The worker waits for input itself (`stdin::FOR_BLOCKS`), and isn't timed until it asks again (8.5).
    waits: bool,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.waits {
            stdin::wait_over();
        }
    }
}

pub struct Session {
    /// The engine's tag: `py`, `js` (which also runs ts).
    pub key: Rc<str>,
    pub engine: Rc<ResolvedEngine>,
    pub state: State,
    child: Option<ChildProc>,
    reader: Option<FrameReader<Box<dyn Read + Send>>>,
    writer: Option<Box<dyn Write>>,
    pub hello: Option<Hello>,
    pub(crate) caps: Caps,
    next_id: u64,
    pending: Vec<Pending>,
    pub releases: ReleaseQueue,
    pub callables: CallableTable,
    timeouts: Timeouts,
    /// The V2 errors sent into this worker during the outermost request (for the first one, during
    /// `init` too), by their tag's `ref`, so one that comes back gets its own data and cause, not the
    /// worker's copy (9.6).
    sent_errors: Vec<(u64, Rc<ErrorValue>)>,
    next_ref: u64,
}

impl Session {
    /// Waits for a worker whose output has ended to end by itself, up to `limit`; whether it had to be killed (8.6).
    fn let_end(&self, limit: Duration) -> bool {
        self.child.as_ref().filter(|c| c.exited().is_none()).is_some_and(|c| {
            let timer = process::push_timer(Some(limit), c.kill_handle());
            c.wait_exit();
            timer.fired()
        })
    }

    /// Kill the worker's tree and reap it (8.3, 8.6).
    fn stop(&mut self) -> Option<ExitInfo> {
        self.reader = None;
        self.writer = None;
        self.pending.clear();
        self.child.take().map(|c| {
            c.kill_tree();
            c.reap()
        })
    }
}

/// A `ret` (9.6): its decoded value, and for `load`/`module` the export lists (9.4): each
/// export's name with its constant (`None` for a function), and the names it lacks.
pub struct Reply {
    pub value: Value,
    pub exports: Vec<(Rc<str>, Option<Value>)>,
    pub missing: Vec<Rc<str>>,
    /// A module's public names, when it lacks a name asked for: for the did-you-mean (9.4).
    pub names: Vec<Rc<str>>,
    /// The hint the worker gives that error (9.4), such as a dual package's (13.5).
    pub hint: Option<Rc<str>>,
}

/// Most `cause` levels an `err` is read to (9.6).
const MAX_CAUSES: usize = 8;

/// A worker's argv and environment (8.3, 14.1): the resolved argv, the spec's fixed arguments
/// with `{adapter}` filled in, and the spec's environment on top of the host's (a `NODE_PATH`
/// the user has is inherited untouched).
pub fn worker_command(e: &ResolvedEngine, adapter: &Path) -> (Vec<OsString>, Vec<(OsString, OsString)>) {
    let mut argv = e.argv.clone();
    // A Node that strips types only when asked: the .ts files an @import names load too. Asked,
    // it warns at startup, before the adapter can drop that warning (7.2).
    if &*e.spec.id == "js" && e.version.is_some_and(super::spec::node_needs_strip_flag) {
        argv.push("--experimental-strip-types".into());
        argv.push("--disable-warning=ExperimentalWarning".into());
    }
    for a in &e.spec.fixed_args {
        argv.push(if &**a == "{adapter}" { adapter.as_os_str().to_os_string() } else { OsString::from(&**a) });
    }
    let env = e.spec.env.iter().map(|(k, v)| (OsString::from(&**k), OsString::from(&**v))).collect();
    (argv, env)
}

/// What a worker that exited with code 0 during startup means (8.4): V2 speaks to the program over
/// a channel (`channel`) that a wrapper in the command may keep for itself, as `conda run` does
/// (`conda_run_advice`: then what to write instead). `id`: the engine's; `fds`: the worker speaks
/// on two pipes of its own (js and lua, 9.9); `hello`: its `hello` arrived (a wrapper that held
/// the program's output until it ended), so it wasn't "without a word".
fn wrapper_note(id: &str, argv: &[OsString], fds: bool, hello: bool) -> String {
    let (over, must) = channel(fds);
    let mut note = if hello {
        format!("; it ended before V2 could talk to it over {over}: a command that runs it through another program must {must}")
    } else {
        format!("; it ended without a word to V2, which talks to the program over {over}: a command that runs it through another program must {must}")
    };
    if let Some(advice) = conda_run_advice(id, argv, fds, true) {
        note.push_str(&format!("; {advice}"));
    }
    note
}

/// After startup, a js session's crash (a ts block's too) ends `; NODE_OPTIONS is set (…), which
/// it reads as it starts: unset it or fix it` when it is set: a heap limit there stops Node later
/// (8.4, 8.6).
fn node_options_note(key: &str) -> String {
    let set = if key == "js" { super::spec::startup_variables(key) } else { Vec::new() };
    if set.is_empty() {
        String::new()
    } else {
        format!("; {}", super::spec::startup_vars_fix(&set))
    }
}

/// How V2 talks to a worker (8.4, 9.9), and what a command that runs it through another program
/// must do with that: two pipes it inherits, named in `V2_VEP_FDS` (`fds`: js and lua), or its
/// standard input and output.
fn channel(fds: bool) -> (&'static str, &'static str) {
    if fds {
        ("two pipes it inherits (named in V2_VEP_FDS)", "leave them open")
    } else {
        ("its standard input and output", "pass them through")
    }
}

/// A command that runs the program with `conda run` (`mamba run`, `micromamba run`), from its words
/// alone (8.4, 19.2): what to write instead. `conda run` passes standard input and output through
/// only with `--no-capture-output` (or `--live-stream`); micromamba's `run` (mamba 2's too) passes
/// them through and has no such option, so py through it gets no advice, but for `mamba` after a
/// failure (`failed`): mamba 1 hands `run` to conda's. With `fds` (js and lua) each of them closes
/// the two pipes, so only naming the environment's own program works. `None` for any other command.
fn conda_run_advice(id: &str, argv: &[OsString], fds: bool, failed: bool) -> Option<String> {
    let words: Vec<String> = argv.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    let stem = |w: &str| Path::new(w).file_stem().map(|s| s.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    let at = words.iter().position(|w| matches!(stem(w).as_str(), "conda" | "mamba" | "micromamba"))?;
    let run = words.iter().skip(at + 1).position(|w| w == "run").map(|i| i + at + 1)?;
    let tool = stem(&words[at]);
    let captures = tool == "conda" || (tool == "mamba" && failed);
    let passed = !captures || words[run + 1..].iter().any(|w| w == "--no-capture-output" || w == "--live-stream");
    if passed && !fds {
        return None;
    }
    // `-n sales`, `--name sales` or `--name=sales`: the environment's own python, node or lua.
    let name = words[run + 1..].windows(2).find(|w| w[0] == "-n" || w[0] == "--name").map(|w| w[1].clone());
    let name = name.or_else(|| words[run + 1..].iter().find_map(|w| w.strip_prefix("--name=").map(str::to_string)));
    let program = match id {
        "py" => "python",
        "js" => "node",
        _ => id,
    };
    let place = name.map_or_else(String::new, |n| format!(" (envs/{n}/bin/{program} in {tool}'s folder)"));
    Some(if fds {
        let even = if tool == "conda" { ", even with --no-capture-output" } else { "" };
        format!("{tool} run closes them{even}: name the environment's {program}{place} in [lang.{id}] program")
    } else if tool == "mamba" {
        format!("if this is mamba 1, whose run is conda's, it passes them through only with --no-capture-output: add it after run, or name the environment's {program}{place} in [lang.{id}] program")
    } else {
        format!("{tool} run passes them through only with --no-capture-output: add it after run, or name the environment's {program}{place} in [lang.{id}] program")
    })
}

/// Doctor's note for an engine whose command runs it with `conda run` in a way that can't work
/// (19.2): 8.4's advice, from the command's words, with no process started.
pub(crate) fn conda_run_note(e: &ResolvedEngine) -> Option<String> {
    if e.spec.session_of.is_some() {
        return None;
    }
    let fds = e.spec.protocol_fds;
    let advice = conda_run_advice(&e.spec.id, &e.argv, fds, false)?;
    Some(format!("V2 talks to the program over {}, and {advice}", channel(fds).0))
}

/// `5 s`, `0.3 s`.
fn secs(d: Duration) -> String {
    format!("{} s", d.as_secs_f64())
}

/// `exited with code 1`, `was killed by signal 11 (SIGSEGV)` (8.2).
fn exit_phrase(exit: Option<&ExitInfo>) -> String {
    match exit {
        Some(e) if e.signal.is_some() => format!("was {}", e.describe()),
        Some(e) => format!("exited with {}", e.describe().trim_start_matches("exit ")),
        None => "exited".into(),
    }
}

/// What to do about a value that can't cross (10.1, 10.4): a ConvertError's hint, from its
/// message and the language it was in.
fn marshal_hint(message: &str, lang: &str) -> Option<&'static str> {
    if message.starts_with("value too large to send") {
        return Some("write it to a file and pass the file's path, or send it in parts");
    }
    // A dict keyed by dates or tuples: V2's keys are strings. (Python's message for a key of what
    // the object's to_dict() gave, a pandas Series indexed by dates, names its own block, 11.5.)
    if message.starts_with("to_data(): can't convert") && message.contains("(key of type ") {
        return Some(match lang {
            "py" => "make its keys strings in the block, as in @py(h) { {str(k): v for k, v in h.items()} }",
            _ => "make its keys strings in the block, as in @js(h) { Object.fromEntries([...h].map(([k, v]) => [String(k), v])) }",
        });
    }
    let code = message.split("unpaired surrogate (U+").nth(1)?.get(..4)?;
    let escaped = u32::from_str_radix(code, 16).is_ok_and(|c| (0xDC80..=0xDCFF).contains(&c));
    Some(match lang {
        // What Python's surrogateescape makes of bytes that aren't UTF-8.
        "py" if escaped => {
            "the text holds bytes that aren't UTF-8, which Python keeps as U+DC80 to U+DCFF (file names, environment variables and program output can): send it as bytes, os.fsencode(s), or with those bytes replaced, s.encode(\"utf-8\", \"surrogateescape\").decode(\"utf-8\", \"replace\")"
        }
        "py" => "replace it in the block: s.encode(\"utf-8\", \"replace\").decode()",
        _ => "replace it in the block: s.toWellFormed()",
    })
}

/// JavaScript calls a callback with all it has (`xs.map(f)` passes the item, its index and the
/// array) and a JS function ignores the extras: so does a V2 function called from JavaScript,
/// passed in or imported with `from v2` (DOCS 8.2).
fn drop_js_extras(f: &Value, pos: &mut Vec<Value>) {
    if let Value::Func(func) = f {
        if let Some(sig) = func.sig() {
            if sig.rest.is_none() && pos.len() > sig.params.len() {
                pos.truncate(sig.params.len());
            }
        }
    }
}

/// A V2 function a worker called with fewer arguments than it declares (Node's `emit("data")`,
/// DOCS 8.2): its own ArityError gets the hint to give those parameters a default. `given`: the
/// number of positional arguments and the names of the named ones.
fn fewer_args_hint(f: &Value, given: &(usize, Vec<Rc<str>>), e: &ErrorValue) {
    let Value::Func(func) = f else { return };
    let Some(sig) = func.sig() else { return };
    let name = func.name();
    if &*e.kind != "ArityError" || e.hint.get().is_some() || !e.message.starts_with(&format!("{name}() missing required argument")) {
        return;
    }
    // From the first one missing, each parameter needs a default (none without one may follow).
    let Some(first) = sig.params.iter().enumerate().position(|(i, (p, d))| !d && i >= given.0 && !given.1.iter().any(|g| **g == **p)) else { return };
    let names: Vec<&str> = sig.params[first..].iter().filter(|(_, d)| !d).map(|(p, _)| *p).collect();
    let Some((last, rest)) = names.split_last() else { return };
    let params: Vec<String> = sig
        .params
        .iter()
        .enumerate()
        .map(|(i, (p, d))| match d {
            true => format!("{p} = …"),
            false if i >= first => format!("{p} = null"),
            false => p.to_string(),
        })
        .chain(sig.rest.iter().map(|r| format!("...{r}")))
        .collect();
    let which = if rest.is_empty() { format!("{last} a default") } else { format!("{} and {last} defaults", rest.join(", ")) };
    let params = params.join(", ");
    let example = if sig.named { format!("func {name}({params})") } else { format!("({params}) => …") };
    let _ = e.hint.set(format!("it was called with fewer arguments (Node's emit and callbacks often do): give {which}, as in {example}").into());
}

pub(crate) fn depth_error() -> Flow {
    flow("RecursionError", format!("cross-language call depth limit ({MAX_XDEPTH}) exceeded"))
}

impl Interp {
    /// Start a worker with `argv`/`env` and shake hands with it (8.3, 8.4).
    pub fn start_session(
        &mut self,
        engine: Rc<ResolvedEngine>,
        argv: &[OsString],
        env: &[(OsString, OsString)],
        timeouts: Timeouts,
        at: Span,
    ) -> Exec<SessionId> {
        self.check_depth(at)?;
        let key = engine.spec.session_of.clone().unwrap_or_else(|| engine.spec.id.clone());
        // For an adapter without `dup2`: the protocol on two pipes of its own (9.9).
        let fds = engine.spec.protocol_fds.then(|| Ok::<_, std::io::Error>((std::io::pipe()?, std::io::pipe()?))).transpose();
        // No pipes is a worker that couldn't start.
        let (fds, no_pipes) = match fds {
            Ok(fds) => (fds, None),
            Err(e) => (None, Some(e)),
        };
        let mut keep: Vec<BorrowedFd> = fds.iter().flat_map(|((to_worker, _), (_, from_worker))| [to_worker.as_fd(), from_worker.as_fd()]).collect();
        let mut env = env.to_vec();
        // The child gets them at 3 and 4 (`Spawn.keep`).
        if keep.len() == 2 {
            env.push(("V2_VEP_FDS".into(), "3,4".into()));
        }
        // V2's stdin is the worker's too (9.9), unless V2 is in the terminal's background: a child, in a session of its own,
        // isn't stopped there, and would take what is typed for the shell. py.py puts it at 0 once the protocol is off it.
        process::remember_terminal();
        let own_stdin = crate::sys::in_foreground(crate::sys::STDIN) != Some(false);
        let copy = (own_stdin && &*key == "py").then(|| crate::sys::STDIN.try_clone_to_owned().ok()).flatten();
        if let Some(stdin) = &copy {
            keep.push(stdin.as_fd());
            env.push(("V2_STDIN_FD".into(), "3".into()));
        }
        // Before Node starts, which keeps the terminal's settings then, to set them at its end.
        if &*key == "js" && (!own_stdin || crate::sys::in_foreground(crate::sys::STDERR) == Some(false)) {
            env.push(("V2_BACKGROUND".into(), "1".into()));
        }
        crate::build::packed::starting(&key, &argv[0], &mut env);
        let (stdin, stdout) = match fds {
            Some(_) => (if own_stdin { Pipe::Inherit } else { Pipe::Null }, Pipe::Stderr),
            None => (Pipe::Piped, Pipe::Piped),
        };
        let spawned = match no_pipes {
            Some(e) => Err(process::spawn_error(&argv[0], &e)),
            None => ChildProc::spawn(&Spawn { argv, env: &env, stdin, stdout, stderr: Pipe::Inherit, remove: &[], keep: &keep, cwd: None }),
        };
        let mut child = match spawned {
            Ok(c) => c,
            Err(spawn) => {
                let e = ErrorValue::new("LangNotFoundError", spawn.message);
                // EMFILE: the program is there; the open-files limit stops V2 from starting it.
                if spawn.reason.contains("Too many open files") {
                    let _ = e.hint.set("the open-files limit (ulimit -n) is too low for V2 and its workers: raise it, as in ulimit -n 1024".into());
                }
                let e = Rc::new(e);
                let s = self.new_session(key, engine, None, None, None, timeouts);
                self.sessions[s].state = State::Dead(DeadReason::SpawnFailed(e.clone()));
                return Err(self.raise(Flow::Error(e), at));
            }
        };
        let (reader, writer): (Box<dyn Read + Send>, Box<dyn Write>) = match fds {
            // The child's ends close here, so the host sees the worker's end of input.
            Some(((to_worker, writer), (reader, from_worker))) => {
                drop((to_worker, from_worker));
                let reader = crate::engines::process::UntilExit::new(reader, child.kill_handle());
                (Box::new(reader), Box::new(writer))
            }
            None => {
                let pipe = child.take_stdout().expect("piped stdout");
                let pipe = crate::engines::process::UntilExit::new(pipe, child.kill_handle());
                (Box::new(pipe), Box::new(child.take_stdin().expect("piped stdin")))
            }
        };
        let s = self.new_session(key, engine, Some(reader), Some(writer), Some(child), timeouts);
        self.handshake(s, at)?;
        Ok(s)
    }

    /// A worker isn't started at the depth limit, where `init` would be one crossing too many (8.4).
    pub(crate) fn check_depth(&self, at: Span) -> Exec<()> {
        if self.xdepth >= MAX_XDEPTH {
            return Err(self.raise(depth_error(), at));
        }
        Ok(())
    }

    /// A session over any channel, before its handshake (the tests' scripted workers).
    #[cfg(test)]
    pub fn attach_session(
        &mut self,
        engine: Rc<ResolvedEngine>,
        reader: Box<dyn Read + Send>,
        writer: Box<dyn Write>,
        child: Option<ChildProc>,
        timeouts: Timeouts,
    ) -> SessionId {
        let key = engine.spec.session_of.clone().unwrap_or_else(|| engine.spec.id.clone());
        self.new_session(key, engine, Some(reader), Some(writer), child, timeouts)
    }

    fn new_session(
        &mut self,
        key: Rc<str>,
        engine: Rc<ResolvedEngine>,
        reader: Option<Box<dyn Read + Send>>,
        writer: Option<Box<dyn Write>>,
        child: Option<ChildProc>,
        timeouts: Timeouts,
    ) -> SessionId {
        self.sessions.push(Session {
            key,
            engine,
            state: State::Handshaking,
            child,
            reader: reader.map(FrameReader::new),
            writer,
            hello: None,
            caps: Caps::default(),
            next_id: 0,
            pending: Vec::new(),
            releases: Rc::default(),
            callables: CallableTable::default(),
            timeouts,
            sent_errors: Vec::new(),
            next_ref: 0,
        });
        self.sessions.len() - 1
    }

    fn tag(&self, s: SessionId) -> Rc<str> {
        self.sessions[s].key.clone()
    }

    fn timer(&self, s: SessionId, limit: Option<Duration>) -> Option<TimerGuard> {
        self.sessions[s].child.as_ref().map(|c| process::push_timer(limit, c.kill_handle()))
    }

    /// Kill the worker and record why (9.11, 8.6).
    fn kill_session(&mut self, s: SessionId, reason: DeadReason) {
        self.sessions[s].stop();
        self.sessions[s].state = State::Dead(reason);
    }

    /// Kill the worker, and the ProtocolError `msg` (9.11).
    fn broke_protocol(&mut self, s: SessionId, msg: String, at: Span) -> Flow {
        self.kill_session(s, DeadReason::Protocol);
        self.raise(flow("ProtocolError", msg), at)
    }

    fn protocol_violation(&mut self, s: SessionId, what: &str, got: &[u8], at: Span) -> Flow {
        let msg = vep::protocol_error(&self.tag(s), what, got);
        self.broke_protocol(s, msg, at)
    }

    /// The worker's stdout ended, or a write to it failed: an interrupt (not reported), a timer
    /// that killed it, or a crash (8.5, 8.6).
    fn worker_gone(&mut self, s: SessionId, pending: &Pending, at: Span) -> Flow {
        // Its output can end a moment before it does, and only its own exit status says why.
        self.sessions[s].let_end(GRACE);
        process::stop_if_interrupted();
        // Something that it started may have changed the terminal too. (In `v2 x.v2 | less` a pager has it now.)
        let raw = process::RAW_MODE.swap(false, std::sync::atomic::Ordering::SeqCst);
        if raw || pending.waits || crate::sys::STDOUT.is_terminal() {
            crate::runtime::builtins::lend_terminal(true);
            crate::runtime::builtins::terminal_back(true);
        }
        let tag = self.tag(s);
        let fired = pending.timer.as_ref().is_some_and(TimerGuard::fired);
        let limit = if pending.startup { self.sessions[s].timeouts.startup } else { self.sessions[s].timeouts.call };
        if fired {
            let limit = limit.unwrap_or_default();
            if pending.startup {
                let path = self.sessions[s].engine.argv[0].to_string_lossy().into_owned();
                self.kill_session(s, DeadReason::StartupTimeout(limit));
                // (Node.js can stand still as it starts under one.)
                let memory = super::spec::limit_fix(&tag).map(|f| format!("; {f}")).unwrap_or_default();
                return flow(
                    "TimeoutError",
                    format!("language '{tag}' did not start within {} ({path}); raise [lang.{tag}] startup_timeout if it is only slow{memory}", secs(limit)),
                );
            }
            self.kill_session(s, DeadReason::CallTimeout(limit));
            return flow(
                "TimeoutError",
                format!("{} in language '{tag}' exceeded call_timeout ({}); the language was stopped", pending.name, secs(limit)),
            );
        }
        let pid = self.sessions[s].hello.as_ref().map(|h| h.pid);
        let exit = self.sessions[s].stop();
        let during = (!pending.startup).then(|| pending.name.clone());
        self.sessions[s].state = State::Dead(DeadReason::Exited { exit, during, at: Some(at) });
        let how = exit.map_or_else(|| "an unknown exit status".to_string(), |e| e.describe());
        if pending.startup {
            // A clean exit during startup: a wrapper that kept the protocol from the program (8.4),
            // or held its output until it ended (then its `hello` came). By the session's engine: a
            // session a ts block started is js's.
            let session = &self.sessions[s];
            let fds = session.engine.spec.protocol_fds;
            let wrapper = if exit.is_some_and(|e| e.code == Some(0)) { wrapper_note(&tag, &session.engine.argv, fds, session.hello.is_some()) } else { String::new() };
            // A variable the program reads as it starts may be why (8.4).
            let set = super::spec::startup_variables(&session.engine.spec.id);
            let vars = if set.is_empty() { String::new() } else { format!("; {}", super::spec::startup_vars_fix(&set)) };
            // Node.js reserves about 1 GB of address space as it starts (round 16).
            let limit = super::spec::limit_fix(&tag).map(|f| format!("; {f}")).unwrap_or_default();
            return flow("LangCrashError", format!("language '{tag}' exited during startup ({how}); see its error output above, if any{wrapper}{vars}{limit}"));
        }
        let pid = pid.map_or_else(String::new, |p| format!(" (pid {p})"));
        let node = node_options_note(&tag);
        flow("LangCrashError", format!("language '{tag}'{pid} exited during {} ({how}); see its error output above, if any{node}", pending.name))
    }

    /// 8.4: preload noise to stderr, `hello` (VEP/1, caps, version), then `init`, all within
    /// `startup_timeout`.
    pub(crate) fn handshake(&mut self, s: SessionId, at: Span) -> Exec<()> {
        let tag = self.tag(s);
        let timer = self.timer(s, self.sessions[s].timeouts.startup);
        let startup = Pending { id: 0, name: "startup".into(), timer, startup: true, waits: false };
        let hello = loop {
            let line = match self.sessions[s].reader.as_mut().map(FrameReader::read_line) {
                Some(Ok(Some(line))) => line,
                Some(Err(TooLong)) => return Err(self.broke_protocol(s, format!("frame from language '{tag}' exceeds 64 MiB"), at)),
                _ => {
                    let flow = self.worker_gone(s, &startup, at);
                    return Err(self.raise(flow, at));
                }
            };
            let (noise, frame) = vep::split_noise(&line);
            if !noise.is_empty() {
                self.out.flush_or_stop();
                stderrln!("{}", String::from_utf8_lossy(noise));
            }
            if frame.is_empty() {
                continue;
            }
            match vep::parse_hello(frame) {
                Ok(h) => break h,
                Err(what) => {
                    let t = serde_json::from_slice::<Json>(frame).ok().and_then(|j| j.get("t").and_then(Json::as_str).map(str::to_string));
                    let msg = match t {
                        Some(t) if t != "hello" => format!("language '{tag}' sent '{t}' before hello"),
                        // 9.3: `language 'py' speaks VEP/2; this V2 speaks VEP/1`.
                        _ if what.starts_with("speaks VEP/") => format!("language '{tag}' {what}"),
                        _ => vep::protocol_error(&tag, &what, frame),
                    };
                    return Err(self.broke_protocol(s, msg, at));
                }
            }
        };
        // A launcher or alias may run another interpreter than the one probed (8.4). A session a ts
        // block started is held to js's minimum.
        let spec = self.sessions[s].engine.spec.clone();
        let spec = spec.session_of.as_deref().and_then(|o| self.registry.canonical(o).cloned()).unwrap_or(spec);
        // `major.minor` is enough: Lua's own version has no patch level (`_VERSION`, 14.6).
        if let (Some(min), Some(v)) = (spec.min_version, VersionPattern::Generic.find(&hello.version)) {
            if spec.too_old(v).is_some() {
                let path = self.sessions[s].engine.argv[0].to_string_lossy().into_owned();
                let e = Rc::new(ErrorValue::new(
                    "LangNotFoundError",
                    format!("{} {} at {path} is too old (needs {})", spec.language, hello.version, spec.needs(min)),
                ));
                self.kill_session(s, DeadReason::SpawnFailed(e.clone()));
                return Err(self.raise(Flow::Error(e), at));
            }
        }
        self.sessions[s].caps = hello.caps;
        self.sessions[s].hello = Some(hello);
        // Canonical, like the `.v2` paths in `load` frames, so a worker sees one spelling of it (2.1, 9.3).
        let root = &self.registry.config().root;
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        let root = root.to_string_lossy().into_owned();
        // The init request would be one crossing too many: the worker never gets going.
        if self.xdepth >= MAX_XDEPTH {
            drop(startup);
            self.kill_session(s, DeadReason::Exited { exit: None, during: None, at: Some(at) });
            return Err(self.raise(depth_error(), at));
        }
        // Where V2's output goes, as it is now: a resize later isn't passed on (9.9).
        let terminals = [crate::sys::STDOUT, crate::sys::STDERR].map(process::terminal_size);
        if terminals.iter().any(Option::is_some) {
            process::TOLD_TERMINAL.store(true, std::sync::atomic::Ordering::SeqCst);
        }
        let stdin = match self.sessions[s].caps.reverse {
            true => self.wire(s).encode(&Value::func(Callable::Builtin(&stdin::FOR_BLOCKS)), "stdin")?,
            false => Json::Null.into(),
        };
        let init = vep::init(&root, &self.argv(), terminals, stdin);
        match self.exchange(s, init, startup, at) {
            Ok(_) => {
                self.sessions[s].state = State::Ready;
                Ok(())
            }
            // The host already stopped it (timeout, crash, protocol): its error stands.
            Err(f) if matches!(self.sessions[s].state, State::Dead(_)) => Err(f),
            // `init` answered with `err`, whatever its type (8.4).
            Err(Flow::Error(e)) => {
                self.kill_session(s, DeadReason::Exited { exit: None, during: None, at: Some(at) });
                let flow = flow("LangCrashError", format!("language '{tag}' failed to start: {}", e.message));
                Err(self.raise(flow, at))
            }
            Err(f) => {
                self.kill_session(s, DeadReason::Exited { exit: None, during: None, at: Some(at) });
                Err(f)
            }
        }
    }

    /// The script's path, as `load` frames have it, and its arguments: a block's `sys.argv` (9.3).
    fn argv(&self) -> Vec<String> {
        let path = self.sm.files().first().map_or(String::new(), |f| f.path.to_string_lossy().into_owned());
        // A built program's `args()` is its compiled code's: every argument is the program's (23.6).
        let given = || std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
        let mut all = if self.carried { given() } else { self.args.clone() };
        all.insert(0, path);
        all
    }

    /// 8.2's error for a session that has stopped; `None` while it runs.
    fn not_running(&self, s: SessionId) -> Option<Flow> {
        let tag = self.tag(s);
        let why = match &self.sessions[s].state {
            State::Ready => return None,
            State::Dead(DeadReason::SpawnFailed(e)) => return Some(flow(&e.kind, e.message.clone())),
            State::Dead(DeadReason::Exited { exit, during, at: place }) => {
                let mut w = exit_phrase(exit.as_ref());
                if let Some(d) = during {
                    w.push_str(&format!(" during {d}"));
                }
                if let Some(a) = place {
                    w.push_str(&format!(" at {}:{}", self.sm.file(a.file).display, a.line));
                }
                Some(w)
            }
            State::Dead(DeadReason::CallTimeout(d)) => Some(format!("exceeded call_timeout ({})", secs(*d))),
            State::Dead(DeadReason::StartupTimeout(d)) => Some(format!("did not start within {}", secs(*d))),
            State::Dead(DeadReason::Protocol) => Some("broke the protocol".into()),
            State::Handshaking | State::Closing | State::Closed => Some("shut down".into()),
        };
        why.map(|why| flow("LangCrashError", format!("language '{tag}' is not running (stopped earlier: {why}); languages are not restarted")))
    }

    /// The use of a session that is not running (8.2, 8.6).
    pub(crate) fn check_alive(&mut self, s: SessionId, at: Span) -> Exec<()> {
        let tag = self.tag(s);
        if let Some(flow) = self.not_running(s) {
            return Err(self.raise(flow, at));
        }
        // A death while idle is noticed at the next use (8.6).
        let idle_exit = if self.sessions[s].pending.is_empty() { self.sessions[s].child.as_ref().and_then(ChildProc::exited) } else { None };
        if let Some(exit) = idle_exit {
            process::stop_if_interrupted();
            self.kill_session(s, DeadReason::Exited { exit: Some(exit), during: None, at: Some(at) });
            let msg = format!("language '{tag}' exited while idle ({}){}", exit.describe(), node_options_note(&tag));
            return Err(self.raise(flow("LangCrashError", msg), at));
        }
        Ok(())
    }

    /// Send one frame, the session's queued releases first (9.10): written before it, they can't
    /// fill the pipe while the worker writes its answer. A release for a handle the frame names,
    /// which may be its last holder, waits for a later frame (11.2). A write error is the worker
    /// going away (9.1).
    fn send(&mut self, s: SessionId, frame: &Part) -> Result<(), WriteErr> {
        // Never into the run's worker from a copy (5.15: `request` refuses first).
        if crate::runtime::parallel::in_copy() {
            return Err(WriteErr::Io);
        }
        self.out.flush_or_stop();
        stdin::settle();
        let session = &mut self.sessions[s];
        let Some(w) = session.writer.as_mut() else { return Err(WriteErr::Io) };
        if session.caps.handles {
            let queued = std::mem::take(&mut *session.releases.borrow_mut());
            if !queued.is_empty() {
                let named = crate::codec::vep::handle_ids(frame);
                let (later, now): (Vec<u64>, Vec<u64>) = queued.into_iter().partition(|id| named.contains(id));
                session.releases.borrow_mut().extend(later);
                if !now.is_empty() {
                    vep::write_frame(w.as_mut(), &vep::release(&now))?;
                }
            }
        }
        let sent = vep::write_frame(w.as_mut(), frame);
        if let Err(WriteErr::TooBig(_)) = sent {
            // Nothing went out, so the `fn` tags it carried were never sent (10.1, 11.8).
            session.callables.release(&crate::codec::vep::fn_ids(frame));
        }
        sent
    }

    /// A request to the worker (`load`, `module`, `call`, `op`) and its reply, serving the
    /// worker's calls into V2 meanwhile (9.7). `name` describes it for messages.
    pub fn request(&mut self, s: SessionId, frame: impl Into<Part>, name: &str, at: Span) -> Exec<Reply> {
        let frame = frame.into();
        // The worker is the run's, not a copy's (5.15).
        if crate::runtime::parallel::in_copy() {
            let what = format!("reach {}'s worker ({name})", self.tag(s));
            return Err(self.raise(crate::runtime::parallel::refused(&what), at));
        }
        if let Err(flow) = self.check_alive(s, at) {
            self.sessions[s].callables.release(&crate::codec::vep::fn_ids(&frame));
            return Err(flow);
        }
        let timer = self.timer(s, self.sessions[s].timeouts.call);
        let pending = Pending { id: 0, name: name.into(), timer, startup: false, waits: false };
        let reply = self.exchange(s, frame, pending, at);
        // A signal that came while the worker answered: the next statement doesn't run (6.5).
        process::stop_if_interrupted();
        reply
    }

    fn exchange(&mut self, s: SessionId, mut frame: Part, mut pending: Pending, at: Span) -> Exec<Reply> {
        if self.xdepth >= MAX_XDEPTH {
            self.sessions[s].callables.release(&crate::codec::vep::fn_ids(&frame));
            return Err(self.raise(depth_error(), at));
        }
        let session = &mut self.sessions[s];
        session.next_id += 1;
        let id = session.next_id;
        if let Part::Map(members) = &mut frame {
            members.push(("id".into(), json!(id).into()));
        }
        pending.id = id;
        if let Err(e) = self.send(s, &frame) {
            let flow = match e {
                WriteErr::TooBig(n) => {
                    let message = vep::too_big_message(&self.tag(s), n);
                    flow("ConvertError", message.clone()).hint(marshal_hint(&message, &self.tag(s)))
                }
                WriteErr::Io => self.worker_gone(s, &pending, at),
            };
            return Err(self.raise(flow, at));
        }
        self.xdepth += 1;
        self.sessions[s].pending.push(pending);
        let result = self.await_reply(s, id, at);
        self.xdepth -= 1;
        let session = &mut self.sessions[s];
        if let Some(i) = session.pending.iter().position(|p| p.id == id) {
            session.pending.truncate(i);
        }
        // Not at the end of `init`: the worker's first block may raise what it was sent during it.
        if session.pending.is_empty() && matches!(session.state, State::Ready) {
            session.sent_errors.clear();
        }
        result
    }

    pub(crate) fn wire(&mut self, s: SessionId) -> Wire<'_> {
        let session = &mut self.sessions[s];
        Wire {
            session: s,
            tag: session.key.clone(),
            caps: session.caps,
            releases: &session.releases,
            callables: &mut session.callables,
            sm: &self.sm,
            routes: &self.routes,
        }
    }

    /// A request's reply, unless its output couldn't be written: its later output went nowhere either, and goes with the
    /// IOError (9.9).
    fn replied(&mut self, reply: Reply, unwritten: Option<Flow>, at: Span) -> Exec<Reply> {
        match unwritten {
            None => Ok(reply),
            Some(flow) => {
                self.out.discard();
                Err(self.raise(flow, at))
            }
        }
    }

    fn await_reply(&mut self, s: SessionId, id: u64, at: Span) -> Exec<Reply> {
        let mut unwritten = None; // this request's output that couldn't be written (9.9)
        loop {
            // Every frame sent so far is handled: what the worker printed goes out before V2
            // waits, so a file or a pipe gets it as it comes (9.9). A failure here may be an
            // earlier request's output, so it waits for the next write, as at other flushes.
            if !self.sessions[s].reader.as_ref().is_some_and(|r| r.has_buffered()) {
                self.out.flush_or_stop();
            }
            let read = match self.sessions[s].reader.as_mut() {
                Some(r) => r.read_line(),
                None => Ok(None),
            };
            let line = match read {
                Ok(Some(line)) => line,
                Err(TooLong) => return Err(self.broke_protocol(s, format!("frame from language '{}' exceeds 64 MiB", self.tag(s)), at)),
                Ok(None) => return Err(self.gone_now(s, at)),
            };
            let caps = self.sessions[s].caps;
            let innermost = self.sessions[s].pending.last().map(|p| p.id);
            match plain_frame(&line) {
                Some(PlainFrame::Ret { id: r, value }) if r == id && innermost == Some(id) => {
                    return self.replied(Reply { value, exports: Vec::new(), missing: Vec::new(), names: Vec::new(), hint: None }, unwritten, at);
                }
                Some(PlainFrame::Call { id: c, target, args, kwargs }) if caps.reverse => {
                    self.serve_call(s, c, target, args, kwargs, at)?;
                    continue;
                }
                _ => {}
            }
            let frame = match vep::parse_frame(&line, caps) {
                Ok(f) => f,
                Err(what) => return Err(self.protocol_violation(s, &what, &line, at)),
            };
            match frame {
                Frame::Ret { id: r, .. } | Frame::Err { id: r, .. } if Some(r) != innermost || r != id => {
                    let what = format!("reply to request {r}, which is not the innermost pending request");
                    return Err(self.protocol_violation(s, &what, &line, at));
                }
                Frame::Ret { value, exports, missing, names, hint, .. } => {
                    let reply = self.wire(s).decode(&value).and_then(|value| {
                        let (exports, missing) = self.export_lists(s, exports.as_ref(), missing.as_ref())?;
                        // Only for a message: anything but a list of strings counts as none.
                        let names = names.as_ref().and_then(Json::as_array).map(|l| l.iter().filter_map(Json::as_str).map(Rc::from).collect()).unwrap_or_default();
                        Ok(Reply { value, exports, missing, names, hint: hint.as_deref().map(Rc::from) })
                    });
                    return match reply {
                        Ok(reply) => self.replied(reply, unwritten, at),
                        Err(what) => Err(self.protocol_violation(s, &what, &line, at)),
                    };
                }
                Frame::Err { error: e, .. } => {
                    // Its error wins, so a failed write of the request's output is never raised.
                    if let Some(Flow::Error(lost)) = unwritten {
                        self.out.discard();
                        self.out.lost.get_or_insert(lost.message.clone());
                    }
                    return Err(match self.foreign_error_at(s, &e, 0, at) {
                        Ok(err) => self.raise(Flow::Error(err), at),
                        Err(what) => self.protocol_violation(s, &what, &line, at),
                    });
                }
                Frame::Call { id: c, target, args, kwargs } => {
                    let mut wire = self.wire(s);
                    let args = args.iter().map(|a| wire.decode(a)).collect::<Result<Vec<_>, _>>();
                    let read = args.and_then(|args| Ok((args, kwargs.iter().map(|(k, v)| Ok((Rc::from(k.as_str()), wire.decode(v)?))).collect::<Result<Vec<_>, String>>()?)));
                    match read {
                        Ok((args, kwargs)) => self.serve_call(s, c, target, args, kwargs, at)?,
                        Err(what) => return Err(self.protocol_violation(s, &what, &line, at)),
                    }
                }
                Frame::Out { stream, text, error } => {
                    self.reported |= error;
                    if let Err(flow) = self.forward(stream, &text) {
                        unwritten.get_or_insert(flow);
                    }
                }
                Frame::Release { fns } => self.sessions[s].callables.release(&fns),
            }
        }
    }

    /// An `out` frame: stdout through `Out`, stderr after `Out` is flushed (9.9). A failed write
    /// is for the request that wrote it, or shows at the end of the run (6.5).
    fn forward(&mut self, stream: Stream, text: &str) -> Exec<()> {
        match stream {
            Stream::Stdout => self.out.write_str(text),
            Stream::Stderr => {
                self.out.flush_or_stop();
                // A closed pipe stops the run there (6.5); other failures are ignored, as for V2's own
                // diagnostics.
                let _ = crate::runtime::builtins::write_stderr(text.as_bytes());
                Ok(())
            }
        }
    }

    /// A worker's `call` into V2, answered with `ret` or `err`; the request's timer is paused
    /// meanwhile (8.5, 9.7). `exit()` inside it sends no reply (6.5).
    fn serve_call(&mut self, s: SessionId, c: u64, target: Target, mut pos: Vec<Value>, named: Vec<(Rc<str>, Value)>, at: Span) -> Exec<()> {
        if let Some(t) = self.sessions[s].pending.last().and_then(|p| p.timer.as_ref()) {
            t.pause();
        }
        let given: (usize, Vec<Rc<str>>) = (pos.len(), named.iter().map(|(k, _)| k.clone()).collect());
        self.xdepth += 1;
        let callee = match target {
            _ if self.xdepth > MAX_XDEPTH => Err(depth_error()),
            Target::Fn(n) => self.sessions[s].callables.get(n).ok_or_else(|| flow("ProtocolError", format!("unknown callable id {n}"))),
            Target::Route(n) => self.route_target(n as usize, at),
        };
        let result = callee.and_then(|f| {
            if &*self.sessions[s].key == "js" {
                drop_js_extras(&f, &mut pos);
            }
            let r = self.call_value(&f, pos, named, at);
            if let Err(Flow::Error(e)) = &r {
                fewer_args_hint(&f, &given, e);
            }
            r
        });
        self.xdepth -= 1;
        let waits = stdin::waits();
        if let Err(Flow::Exit(code)) = result {
            return Err(Flow::Exit(code));
        }
        // The session died inside the callback (a nested request to it failed): the callback's
        // error, or 8.2's "not running", goes on up (8.6).
        if matches!(self.sessions[s].state, State::Dead(_)) {
            result?;
            let flow = self.not_running(s).expect("a dead session");
            return Err(self.raise(flow, at));
        }
        let reply = match result.and_then(|v| self.wire(s).encode(&v, "the result")) {
            Ok(j) => vep::ret(c, j),
            Err(Flow::Error(e)) => vep::err(c, self.error_payload(s, &e)),
            Err(other) => return Err(other),
        };
        let mut sent = self.send(s, &reply);
        if let Err(WriteErr::TooBig(n)) = sent {
            let msg = vep::too_big_message(&self.tag(s), n);
            sent = self.send(s, &vep::err(c, json!({"type": vep::WIRE_CONVERT, "message": msg, "foreign_type": null, "trace": []})));
        }
        if sent.is_err() {
            return Err(self.gone_now(s, at));
        }
        let waits = self.sessions[s].pending.last_mut().is_some_and(|p| {
            p.waits = waits.unwrap_or(p.waits);
            p.waits
        });
        if !waits {
            self.resume(s);
        }
        Ok(())
    }

    fn resume(&mut self, s: SessionId) {
        if let Some(t) = self.sessions[s].pending.last().and_then(|p| p.timer.as_ref()) {
            t.resume();
        }
    }

    /// The innermost request's worker is gone.
    fn gone_now(&mut self, s: SessionId, at: Span) -> Flow {
        let flow = match self.sessions[s].pending.pop() {
            Some(pending) => self.worker_gone(s, &pending, at),
            None => self.not_running(s).unwrap_or_else(|| flow("LangCrashError", format!("language '{}' exited", self.tag(s)))),
        };
        self.raise(flow, at)
    }

    /// The `error` of an `err` answering a V2 error: its kind and message, and the error itself
    /// as a tag with a `ref`, so that it comes back unchanged (9.6).
    fn error_payload(&mut self, s: SessionId, e: &Rc<ErrorValue>) -> Json {
        let mut tag = match self.wire(s).encode_passing(&Value::Error(e.clone()), "the error") {
            Ok(tag) => tag,
            // Data or a cause that can't cross is left out of what the worker gets; type, message,
            // location and trace still go, and the `ref` brings the whole error home.
            Err(_) => {
                let mut bare = ErrorValue::clone(e);
                (bare.data, bare.cause) = (Value::Null, Value::Null);
                self.wire(s).encode_passing(&Value::Error(Rc::new(bare)), "the error").unwrap_or(Json::Null)
            }
        };
        if let Some(m) = tag.as_object_mut() {
            let session = &mut self.sessions[s];
            session.next_ref += 1;
            m.insert("ref".into(), json!(session.next_ref));
            session.sent_errors.push((session.next_ref, e.clone()));
        }
        json!({"type": vep::kind_to_wire(&e.kind), "message": &*e.message, "foreign_type": null, "trace": [], "v2": tag})
    }

/// A `ret`'s `exports` and `missing` (9.4): absent members are empty lists. `Err`: what is
    /// wrong, for a fatal ProtocolError (9.11).
    #[allow(clippy::type_complexity)]
    fn export_lists(&mut self, s: SessionId, exports: Option<&Json>, missing: Option<&Json>) -> Result<(Vec<(Rc<str>, Option<Value>)>, Vec<Rc<str>>), String> {
        let mut out = Vec::new();
        for e in exports.map(|e| e.as_array().ok_or("a 'ret' with a bad 'exports'")).transpose()?.into_iter().flatten() {
            let bad = || "a 'ret' with a bad 'exports' entry".to_string();
            let name = e.get("name").and_then(Json::as_str).ok_or_else(bad)?;
            let value = match e.get("kind").and_then(Json::as_str) {
                Some("func") => None,
                Some("value") => Some(self.wire(s).decode(e.get("value").ok_or_else(bad)?)?),
                _ => return Err(bad()),
            };
            out.push((Rc::from(name), value));
        }
        let mut names = Vec::new();
        for m in missing.map(|m| m.as_array().ok_or("a 'ret' with a bad 'missing'")).transpose()?.into_iter().flatten() {
            names.push(Rc::from(m.as_str().ok_or("a 'ret' with a bad 'missing'")?));
        }
        Ok((out, names))
    }

    /// Whether the line at `span` starts with ( or [ and the code line above it ends as an
    /// expression can, so JavaScript, without a ; there, read the two as one (DOCS 4). Not for a
    /// bracket that is never closed, which a ; doesn't mend.
    fn joined_line(&self, span: Span, message: &str) -> bool {
        let unclosed = ["end of input", "<eof>", "Unexpected eof", "missing ) after"].iter().any(|m| message.contains(m));
        if unclosed || !self.sm.line_text(span.file, span.line).trim_start().starts_with(['(', '[']) {
            return false;
        }
        let above = (1..span.line).rev().map(|n| self.sm.line_text(span.file, n).trim_end()).find(|l| !l.trim().is_empty());
        above.and_then(|l| l.chars().last()).is_some_and(|c| c.is_alphanumeric() || "_$)]'\"`".contains(c))
    }

    /// An `err` from the worker as a V2 error (9.6), with its chained causes: located at its
    /// innermost frame in a block, with the foreign frames before V2's (12.6). A V2 error that went
    /// through the worker comes back as it was, location and trace included.
    /// `at`: the V2 call site, whose frames follow the foreign ones, but not a cause's (`depth` from 1).
    fn foreign_error_at(&mut self, s: SessionId, e: &Map<String, Json>, depth: usize, at: Span) -> Result<Rc<ErrorValue>, String> {
        let called = (depth == 0).then_some(at);
        if let Some(tag) = e.get("v2").filter(|t| !t.is_null()) {
            let mut err = match self.wire(s).decode(tag)? {
                Value::Error(err) => err,
                _ => return Err("an 'err' whose 'v2' is not an error".into()),
            };
            // One V2 sent gets its own data, cause and frames back: the worker's copy (decoded above,
            // so its handles are counted and released) has only what its language could keep.
            let sent = tag.get("ref").and_then(Json::as_u64).and_then(|r| self.sessions[s].sent_errors.iter().find(|(n, _)| *n == r));
            if let (Some((_, original)), Some(x)) = (sent, Rc::get_mut(&mut err)) {
                x.data = original.data.clone();
                x.cause = original.cause.clone();
                if let Some(frames) = original.trace.get() {
                    x.trace.take();
                    let _ = x.trace.set(frames.clone());
                }
                if let Some(hint) = original.hint.get() {
                    let _ = x.hint.set(hint.clone());
                }
            }
            // A V2 error that crossed foreign code keeps its own frames, with the foreign ones
            // between the callback's and those below the request (9.6).
            let foreign = self.foreign_frames(s, e, at).frames;
            if let (Some(x), false) = (Rc::get_mut(&mut err), foreign.is_empty()) {
                let mut old: Vec<Rc<str>> = x.trace.take().map(|t| t.to_vec()).unwrap_or_default();
                if old.is_empty() {
                    // Never raised in V2: this is its first raise (5.9).
                    old = called.map_or_else(Vec::new, |at| self.trace_at(at).to_vec());
                }
                let keep = old.len().saturating_sub(self.call_depth() + 1);
                let trace: Vec<Rc<str>> = old[..keep].iter().cloned().chain(foreign).chain(old[keep..].iter().cloned()).collect();
                let _ = x.trace.set(trace.into());
            }
            return Ok(err);
        }
        let kind = e.get("type").and_then(Json::as_str).ok_or("an 'err' without a string 'type'")?;
        let message = e.get("message").and_then(Json::as_str).ok_or("an 'err' without a string 'message'")?;
        // The kinds an adapter may report (9.6), by their wire names; any other `type` is a
        // foreign exception's, so a worker can't raise a host-only kind such as LangNotFoundError.
        const KINDS: [&str; 7] = ["ForeignError", "ImportError", "NameError", "ValueError", vep::WIRE_CONVERT, "ProtocolError", "Error"];
        let mut err = if KINDS.contains(&kind) {
            let mut err = ErrorValue::new(vep::kind_from_wire(kind), message);
            err.foreign_type = e.get("foreign_type").and_then(Json::as_str).map(Rc::from);
            if kind == vep::WIRE_CONVERT {
                // The adapter's own (a table too big to send: how to send part of it, 11.5) wins.
                let own = e.get("hint").and_then(Json::as_str).map(Rc::from);
                if let Some(hint) = own.or_else(|| marshal_hint(message, &self.tag(s)).map(Rc::from)) {
                    let _ = err.hint.set(hint);
                }
            }
            err
        } else {
            let mut err = ErrorValue::new("ForeignError", message);
            err.foreign_type = Some(kind.into());
            err
        };
        // The adapter's own hint (a file of the user's that hides a standard module, a file that
        // open() can't read as UTF-8, 9.6; an ImportError's installed package whose module is
        // named otherwise, which wins over the host's install line, 13.5).
        if let Some(hint) = e.get("hint").and_then(Json::as_str).filter(|_| matches!(&*err.kind, "ForeignError" | "ImportError")) {
            let hint = crate::build::packed::hint(&self.sessions[s].key, &err, "", Some(hint.into()));
            let _ = err.hint.set(hint.unwrap_or_default().into());
        }
        let frames = self.foreign_frames(s, e, at);
        if &*err.kind == "ForeignError" {
            // A foreign exception's own simple fields (Node's `code: "ENOENT"`, the n of
            // `sys.exit(n)` as `exit_code`) are its data (9.6).
            if let Some(data) = e.get("data").filter(|d| d.as_object().is_some_and(|o| !o.is_empty())) {
                err.data = self.wire(s).decode(data)?;
            }
            // A block's own require() or import() of a package Node didn't find, or import of a
            // module Python has not: the hints an @import of it gets (13.5).
            let code = e.get("data").and_then(|d| d.get("code")).and_then(Json::as_str);
            let hint = match (&*self.tag(s), &frames.at) {
                _ if err.hint.get().is_some() => None,
                ("js", _) => code.and_then(|c| super::imports::block_module_hint(message, c)),
                ("py", Some((_, b, true))) if err.foreign_type.as_deref() == Some("ModuleNotFoundError") => self.package_hint(s, b.unit_id.file, message, true),
                _ => None,
            };
            if let Some(hint) = crate::build::packed::hint(&self.sessions[s].key, &err, code.unwrap_or_default(), hint) {
                let _ = err.hint.set(hint.into());
            }
        }
        err.lang = Some(self.tag(s));
        if let Some((span, b, innermost)) = frames.at {
            let lang = crate::syntax::scan::canonical_tag(&b.tag.text);
            // `const a = [1, 2]` then `[3, 4].forEach(…)`: JavaScript joined the two lines.
            if &*err.kind == "ForeignError" && matches!(lang, "js" | "ts") && err.hint.get().is_none() && !message.contains("as part of the one above") && self.joined_line(span, message) {
                let _ = err.hint.set("JavaScript reads this line as part of the one above, as in a(…) or a[…]: end the line above with ;".into());
            }
            let _ = err.span.set(span);
            err.lang = Some(lang.into());
            // In a function that V2 calls the names are the file's; `unit_ran` has those of a block being run.
            if innermost && called.is_some() && b.directives.exports.is_some() {
                self.hint_missing_name(&b, &err, |name| self.held_at_top(b.unit_id.file, name));
            }
        }
        let mut trace = frames.frames;
        if let Some(at) = called {
            trace.extend(self.trace_at(at).iter().cloned());
        }
        let _ = err.trace.set(trace.into());
        if let Some(cause) = e.get("cause").filter(|c| !c.is_null() && depth < MAX_CAUSES) {
            let cause = cause.as_object().ok_or("an 'err' with a bad 'cause'")?;
            err.cause = Value::Error(self.foreign_error_at(s, cause, depth + 1, at)?);
        }
        Ok(Rc::new(err))
    }

    /// The orderly end (8.7): `bye` to every running session, newest first, then a drain that
    /// forwards `out` frames from all of them as they come, and kills each worker whose `GRACE` is
    /// over; at the end what is left of their trees is killed and reaped. After an interrupt the
    /// watchdog kills the workers instead (6.5). Returns a note for each worker that was still
    /// running when its time was over, for the end of the run to print.
    pub fn shutdown_sessions(&mut self) -> Vec<String> {
        process::stop_if_interrupted();
        // Each line with the session it came from; `None` once that worker's output has ended.
        let (lines, rx) = std::sync::mpsc::channel::<(SessionId, Option<Vec<u8>>)>();
        let mut closing = Vec::new();
        // The sessions whose output is still being read.
        let mut open: Vec<Ending> = Vec::new();
        for s in (0..self.sessions.len()).rev() {
            if !matches!(self.sessions[s].state, State::Ready) {
                continue;
            }
            let session = &mut self.sessions[s];
            if let Some(w) = session.writer.as_mut() {
                let _ = vep::write_frame(w.as_mut(), &vep::bye());
            }
            session.writer = None; // close its stdin
            session.pending.clear();
            session.state = State::Closing;
            closing.push(s);
            // Each worker's stdout is read on its own thread, so one that ignores `bye` cannot
            // hold up another's exit output.
            if let Some(mut reader) = session.reader.take() {
                let lines = lines.clone();
                let drain = move || {
                    while let Ok(Some(line)) = reader.read_line() {
                        if lines.send((s, Some(line))).is_err() {
                            return;
                        }
                    }
                    let _ = lines.send((s, None));
                };
                if process::spawn_helper(std::thread::Builder::new().name("v2-drain".into()), drain).is_ok() {
                    let threads = session.child.as_ref().map(|c| c.threads()).unwrap_or_default();
                    open.push(Ending { id: s, threads, time: Duration::ZERO, waited: Duration::ZERO, ran: Duration::ZERO });
                }
            }
        }
        // The workers cut off.
        let mut cut: Vec<SessionId> = Vec::new();
        let (mut looked, mut all) = (Instant::now(), Duration::ZERO);
        while !open.is_empty() {
            let used = open.iter().map(Ending::used).max().unwrap_or_default();
            let next = looked + GRACE.saturating_sub(used).clamp(Duration::from_millis(5), LOOK);
            let now = Instant::now();
            if now >= next {
                // Woken much later than it asked: V2 was stopped (Ctrl+Z), and the workers with it (8.5).
                let passed = (now - looked).min(2 * LOOK);
                all += passed;
                open.retain_mut(|e| {
                    let child = self.sessions[e.id].child.as_ref();
                    e.look(child.map(|c| c.threads()).unwrap_or_default(), passed);
                    if e.used() < GRACE && all < BUSY_GRACE {
                        return true;
                    }
                    if let Some(child) = child {
                        // One that exited just then, its output not read to the end yet, ended in time.
                        if child.exited().is_none() {
                            cut.push(e.id);
                        }
                        child.kill_tree();
                    }
                    false
                });
                looked = now;
                continue;
            }
            match rx.recv_timeout(next - now) {
                Ok((s, Some(line))) if open.iter().any(|e| e.id == s) => {
                    if let Ok(Frame::Out { stream, text, error }) = vep::parse_frame(&line, Caps::default()) {
                        self.reported |= error;
                        if let Err(Flow::Error(lost)) = self.forward(stream, &text) {
                            self.out.lost.get_or_insert(lost.message.clone());
                        }
                    }
                }
                Ok((s, None)) => open.retain(|e| e.id != s),
                Ok(_) | Err(_) => {}
            }
        }
        // Those whose output ended may go on for a moment, as in 8.6: the same one for all. (One cut off above may not be
        // gone yet; it has its note.)
        let from = Instant::now();
        let late: Vec<SessionId> = closing.iter().copied().filter(|s| !cut.contains(s) && self.sessions[*s].let_end(GRACE.saturating_sub(from.elapsed()))).collect();
        cut.extend(late);
        // In the order the engines started.
        cut.sort_unstable();
        let notes = cut.into_iter().map(|s| still_running_note(&self.sessions[s].key, &self.sessions[s].engine.spec.language)).collect();
        for s in closing {
            self.sessions[s].stop();
            self.sessions[s].state = State::Closed;
        }
        let _ = self.out.flush();
        notes
    }
}

/// 8.7: a worker the end cut off, by its session's key: what may have kept it running,
/// and what to do so the script waits for it.
fn still_running_note(key: &str, language: &str) -> String {
    let (what, fix) = match key {
        "py" => ("a thread or an exit handler that hadn't ended", "join it, or wait for it in an exported function"),
        // A promise alone doesn't keep Node.js running.
        "js" => ("a timer, a server or a child process", "wait for it in an exported async function"),
        _ => ("work it hadn't finished", "wait for it in an exported function"),
    };
    format!("v2: note: {language} was still running {} s after the script ended ({what}), and was stopped: {fix}", GRACE.as_secs())
}

#[cfg(test)]
#[allow(unsafe_code)] // the tests' own system calls
mod tests;
