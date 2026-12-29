//! Run engines and compiled programs as child processes (INTERNALS 15.5, 17.3).
//!
//! A run-engine block is written to a temp file in the run dir and run by its engine's command,
//! once per reach: block args arrive as `V2_ARG_*` variables (17.4), output streams live, and in
//! expression position the block's value is what it printed. A `build:` language's block runs
//! the program its build made (`build::built_custom`) the same way.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use super::process::{self, ChildProc, Pipe, Spawn};
use super::resolve::ResolvedEngine;
use super::spec::CustomKind;
use crate::runtime::builtins::{lend_terminal, terminal_back};
use crate::runtime::error::{flow, ErrorValue, Exec, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::stdin::{self, Relay};
use crate::runtime::value::{DictMap, Value};
use crate::syntax::ast::EngineBlock;
use crate::syntax::span::Span;

/// The last bytes of a run's stderr that `ExitError` keeps (17.3).
const STDERR_TAIL: usize = 4096;

/// At least so many of them are looked through for the line where a compiled program stopped (15.5): Go's trace of a deep
/// recursion has a hundred calls.
const STDERR_READ: usize = 64 * 1024;

/// Numbers the temp files of a run (`<run>/run/{tag}-{n}.{ext}`).
static NEXT_FILE: AtomicUsize = AtomicUsize::new(1);

/// A value's type as 17.4's messages name it, when a run engine can't take it at any depth.
fn unsendable(v: &Value) -> Option<&'static str> {
    match v {
        Value::Bytes(_) => Some("bytes"),
        Value::Func(_) => Some("func"),
        Value::Handle(_) => Some("handle"),
        Value::Error(_) => Some("error"),
        Value::List(l) => l.borrow().iter().find_map(unsendable),
        Value::Dict(d) => d.borrow().values().find_map(unsendable),
        _ => None,
    }
}

fn non_finite(v: &Value) -> bool {
    match v {
        Value::Float(x) => !x.is_finite(),
        Value::List(l) => l.borrow().iter().any(non_finite),
        Value::Dict(d) => d.borrow().values().any(non_finite),
        _ => false,
    }
}

/// 17.4: `V2_ARG_<name>` for each arg; a `str` as is, anything else as compact JSON.
fn arg_vars(args: &[(Rc<str>, Value, Span)]) -> Result<Vec<(OsString, OsString)>, (Flow, Span)> {
    let mut vars = Vec::with_capacity(args.len());
    for (name, value, span) in args.iter() {
        let ok_name = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !ok_name {
            return Err((flow("ValueError", format!("block arg '{name}' can't be used as an environment variable name")), *span));
        }
        if let Some(kind) = unsendable(value) {
            return Err((flow("ConvertError", format!("block arg '{name}': a {kind} can't be passed to a run language")), *span));
        }
        if non_finite(value) {
            return Err((flow("ConvertError", format!("block arg '{name}': NaN and infinity have no JSON form")), *span));
        }
        let text = match value {
            Value::Str(s) => s.to_string(),
            other => crate::codec::json::stringify(other, None).map_err(|f| (f, *span))?,
        };
        if text.contains('\0') {
            return Err((flow("ConvertError", format!("block arg '{name}' contains a NUL character")), *span));
        }
        vars.push((OsString::from(format!("V2_ARG_{name}")), OsString::from(text)));
    }
    Ok(vars)
}

/// 17.3 step 1–2: the source written to a new file in the run dir.
fn write_source(tag: &str, ext: &str, body: &str) -> Result<PathBuf, String> {
    let dir = crate::config::rundir::run_dir()?.join("run");
    let name = format!("{tag}-{}.{ext}", NEXT_FILE.fetch_add(1, Ordering::Relaxed));
    crate::config::rundir::write_new(&dir, &name, &body.replace("\r\n", "\n"))
        .map_err(|e| format!("cannot run @{tag}: V2 couldn't write the block into {}: {}", dir.display(), crate::syntax::span::os_message(&e)))
}

/// Removes the temp file on every path (17.3 step 6).
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// What a finished run left: its status, its stdout (expression position) and stderr's end.
struct Finished {
    status: process::ExitInfo,
    stdout: Vec<u8>,
    /// All of it, or its last `STDERR_READ` bytes and more.
    stderr: Vec<u8>,
    timed_out: bool,
    /// Its output in expression position passed `read_cap`, and the tree was stopped.
    too_much: bool,
}

/// 17.3 steps 3–5: spawn, stream, time out, then kill what is left of the tree and reap.
fn run(argv: &[OsString], env: &[(OsString, OsString)], capture: bool, limit: Option<Duration>) -> Result<Finished, process::SpawnError> {
    // The inherited `V2_ARG_*` variables, which the child doesn't get (a nested `v2`'s, 17.4).
    let remove: Vec<OsString> = std::env::vars_os().map(|(k, _)| k).filter(|k| k.to_string_lossy().starts_with("V2_ARG_")).collect();
    let stdout = if capture { Pipe::Piped } else { Pipe::Inherit };
    let no_thread = |e| process::spawn_error(&argv[0], &e);
    // It reads on where V2 and the blocks before it stopped.
    let (stdin, held) = stdin::for_program();
    if stdin == Pipe::Inherit {
        lend_terminal(false); // (Before it starts: it may change the terminal's settings at once.)
    }
    let spawned = ChildProc::spawn(&Spawn { argv, env, stdin, stdout, stderr: Pipe::Piped, remove: &remove, keep: &[], cwd: None });
    let mut child = spawned.inspect_err(|_| {
        stdin::give(&held);
        terminal_back(false);
    })?;
    let relay = child.take_stdin().map(|to| Relay::start(to, held)).transpose().map_err(no_thread)?;
    // stderr: copied to V2's stderr as it comes, its last bytes kept.
    let err = child.take_stderr();
    let tee = process::spawn_helper(std::thread::Builder::new(), move || {
        let mut kept: Vec<u8> = Vec::new();
        if let Some(mut pipe) = err {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut host = std::io::stderr().lock();
                        // A reader that went away stops the run quietly with 141, as V2's own
                        // stderr writes do (6.5); another failure is ignored, as for V2's diagnostics.
                        if let Err(e) = host.write_all(&chunk[..n]).and_then(|_| host.flush()) {
                            if e.kind() == std::io::ErrorKind::BrokenPipe {
                                process::exit_broken_pipe();
                            }
                        }
                        kept.extend_from_slice(&chunk[..n]);
                        if kept.len() > 2 * STDERR_READ {
                            kept.drain(..kept.len() - STDERR_READ);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        }
        kept
    });
    let tee = tee.map_err(no_thread)?;
    let out = child.take_stdout().map(|pipe| process::drain(Some(pipe), child.kill_handle())).transpose().map_err(no_thread)?;
    let timer = limit.map(|l| process::push_timer(Some(l), child.kill_handle()));
    let exit = child.wait_exit();
    // Background processes the block started stop with it (DOCS 13.1).
    child.kill_tree();
    let timed_out = timer.as_ref().is_some_and(process::TimerGuard::fired);
    drop(timer);
    terminal_back(exit.is_some_and(|e| e.signal.is_some()));
    if let Some(relay) = relay {
        relay.end();
    }
    let stdout = out.map_or(Some(Vec::new()), |h| h.join().unwrap_or(Some(Vec::new())));
    let stderr = tee.join().unwrap_or_default();
    let status = child.reap();
    Ok(Finished { status, too_much: stdout.is_none(), stdout: stdout.unwrap_or_default(), stderr, timed_out })
}

/// 17.3 step 7 for a finished run: its value (in expression position: what it printed, one
/// trailing line break removed), `None` in statement position, or the error. `tag` names the
/// block: `@c block exited with status 3`.
fn finish(tag: &str, done: &Finished, want_value: bool, limit: Option<Duration>) -> Result<Option<String>, Flow> {
    if done.too_much {
        // V2 stopped it, not the block's own failure: as exec says it (5.10).
        return Err(flow("IOError", format!("@{tag} block wrote more than 1 GiB of output: send it to a file in the block, or read it in pieces")));
    }
    if done.timed_out {
        let secs = limit.map_or(0.0, |l| l.as_secs_f64());
        return Err(flow("TimeoutError", format!("@{tag} block ran longer than call_timeout ({secs}s) and was stopped")));
    }
    if !done.status.success() {
        let message = match (done.status.code, done.status.signal) {
            (_, Some(_)) => format!("@{tag} block was {}", done.status.describe()),
            (Some(code), None) => format!("@{tag} block exited with status {code}"),
            (None, None) => format!("@{tag} block ended with an unknown status"),
        };
        // A tail cut out of a longer stderr starts after its first line break (17.3).
        let mut tail = &done.stderr[done.stderr.len().saturating_sub(STDERR_TAIL)..];
        if done.stderr.len() > STDERR_TAIL {
            if let Some(nl) = tail.iter().position(|&b| b == b'\n') {
                tail = &tail[nl + 1..];
            }
        }
        let mut data = DictMap::new();
        data.insert(Rc::from("status"), done.status.code.map_or(Value::Null, |c| Value::Int(c as i64)));
        data.insert(Rc::from("signal"), done.status.signal.map_or(Value::Null, |s| Value::Int(s as i64)));
        data.insert(Rc::from("stderr"), Value::str(&String::from_utf8_lossy(tail)));
        let mut e = ErrorValue::new("ExitError", message);
        e.data = Value::dict(data);
        e.lang = Some(tag.into());
        return Err(Flow::Error(Rc::new(e)));
    }
    if !want_value {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&done.stdout);
    Ok(Some(text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(&text).to_string()))
}

impl Interp {
    /// A run-engine block (17.3), reached: `args` already evaluated, the directive check done. A
    /// `build:` language's block runs the program its build made.
    pub(crate) fn run_engine_block(&mut self, engine: &Rc<ResolvedEngine>, b: &EngineBlock, args: &[(Rc<str>, Value, Span)], want_value: bool, at: Span) -> Exec<Value> {
        let tag = engine.spec.id.clone();
        let mut env = arg_vars(args).map_err(|(f, span)| self.raise(f, span))?;
        // A built program runs what `v2 build` made with `build:`, beside `run:` too (23.6).
        if engine.spec.custom.as_ref().is_some_and(|c| c.kind == CustomKind::Build || (self.carried && c.build.is_some())) {
            let program = self.built_custom(b, engine)?;
            crate::build::packed::starting(crate::build::trial::BLOCK, "".as_ref(), &mut Vec::new());
            return self.run_program(&tag, &[program.into_os_string()], &env, want_value, self.timeouts(&tag).call, b);
        }
        let path = write_source(&tag, engine.spec.ext.as_deref().unwrap_or(&tag), &b.body).map_err(|m| self.raise(flow("IOError", m), at))?;
        let file = TempFile(path);
        let argv: Vec<OsString> = self
            .registry
            .run_command(engine)
            .into_iter()
            .map(|a| match a.to_str() {
                Some(s) if s.contains("{file}") => OsString::from(s.replace("{file}", &file.0.to_string_lossy())),
                _ => a,
            })
            .collect();
        crate::build::packed::starting(&tag, &argv[0], &mut env);
        self.run_program(&tag, &argv, &env, want_value, self.timeouts(&tag).call, b)
    }

    /// 17.3 steps 3-5 and 7 (2.1): a run engine's command or a compiled block's program (15.5),
    /// with stdout streamed (statement position) or captured as the value, stderr shown live and
    /// its tail kept, `limit` as `call_timeout`, the tree killed at the end, `ExitError`: at the block, or at the line of it where a
    /// compiled program says that it stopped.
    pub(crate) fn run_program(&mut self, tag: &str, argv: &[OsString], env: &[(OsString, OsString)], want_value: bool, limit: Option<Duration>, b: &EngineBlock) -> Exec<Value> {
        // Program order: what V2 printed goes out before the block's own output (17.3 step 3).
        self.out.flush_or_stop();
        let ran = run(argv, env, want_value, limit);
        process::stop_if_interrupted();
        let done = ran.map_err(|spawn| {
            // A program that V2 built is there, whatever keeps it from running: only another is the language's own.
            let program = std::path::Path::new(&argv[0]);
            let long = "its block args are too long for the system (128 KB each at most): pass a file's path, or use exec with input:";
            let f = match crate::build::cache::built(program) {
                _ if spawn.code == Some(libc::E2BIG) => flow("IOError", format!("cannot run {}: {}", self.block_name(b), spawn.reason)).hint(Some(long.to_string())),
                true => flow("IOError", crate::build::cache::noexec(program).map_or(spawn.message, |why| format!("cannot run {}: {why}", self.block_name(b)))),
                false => flow("LangNotFoundError", spawn.message),
            };
            self.raise(f, b.tag.span)
        })?;
        // A block in statement position writes V2's stdout itself: when its reader has gone
        // (`v2 x.v2 | head`), the block died of SIGPIPE, and the run ends as for V2's own print,
        // quietly with 141 (6.5).
        let sigpipe = done.status.code == Some(141) || done.status.signal == Some(13);
        if !want_value && !done.status.success() && sigpipe && process::stdout_gone() {
            process::exit_broken_pipe();
        }
        let text = finish(tag, &done, want_value, limit).map_err(|f| {
            let at = self.stopped_at(b, tag, &done.status, &String::from_utf8_lossy(&done.stderr));
            self.raise(f, at.unwrap_or(b.tag.span))
        })?;
        Ok(text.map_or(Value::Null, |t| Value::str(&t)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::process::tests::{helper, serial};

    fn ran(role: &str, capture: bool, limit: Option<Duration>) -> Finished {
        let (argv, env) = helper(role);
        run(&argv, &env, capture, limit).expect("the helper starts")
    }

    fn error_of(r: Result<Option<String>, Flow>) -> Rc<ErrorValue> {
        match r {
            Err(Flow::Error(e)) => e,
            other => panic!("expected an error, got {:?}", other.map_err(|_| ())),
        }
    }

    #[test]
    fn a_program_s_output_is_its_value_or_goes_to_stdout() {
        // 2.1: in expression position the value is stdout minus one line break; in statement
        // position stdout is the host's own (nothing captured) and the value is null.
        let _serial = serial();
        // The helper is the test binary, whose harness prints a line of its own first.
        let done = ran("say:hello", true, None);
        assert!(done.stdout.ends_with(b" hello\n"), "{}", String::from_utf8_lossy(&done.stdout));
        let value = finish("t", &done, true, None).ok().flatten().unwrap();
        assert!(value.ends_with(" hello") && !value.ends_with('\n'), "{value}");
        let done = ran("say:streamed", false, None);
        assert!(done.stdout.is_empty() && done.status.success());
        assert!(matches!(finish("t", &done, false, None), Ok(None)));
    }

    #[test]
    fn a_failing_program_is_an_engine_exit_error_with_its_stderr_tail() {
        // 2.1, 17.3: the message names the block and the status; `data` holds the status, no
        // signal, and the last 4 KiB of stderr, cut at a line start.
        let _serial = serial();
        let done = ran("fail:3", true, None);
        assert!(done.stderr.len() > STDERR_TAIL, "200 lines are more than the 4 KiB tail");
        let e = error_of(finish("c", &done, true, None));
        assert_eq!((&*e.kind, &*e.message, e.lang.as_deref()), ("ExitError", "@c block exited with status 3", Some("c")));
        let Value::Dict(data) = &e.data else { panic!("data is a dict") };
        let data = data.borrow();
        assert!(matches!(data.get("status"), Some(Value::Int(3))));
        assert!(matches!(data.get("signal"), Some(Value::Null)));
        let Some(Value::Str(tail)) = data.get("stderr") else { panic!("stderr is a str") };
        assert!(tail.len() <= STDERR_TAIL && tail.starts_with("stderr line ") && tail.trim_end().ends_with("stderr line 199 of a failing program"), "{tail}");
    }

    #[test]
    fn a_program_past_its_timeout_is_stopped_with_its_tree() {
        // 2.1, 17.3: past `call_timeout` the program and what it started are killed, and the
        // block raises TimeoutError.
        let _serial = serial();
        let marker = crate::testing::temp("tree").join("marker");
        let start = std::time::Instant::now();
        let done = ran(&format!("grandchild:{}", marker.display()), true, Some(Duration::from_millis(500)));
        assert!(done.timed_out && start.elapsed() < Duration::from_secs(10));
        let e = error_of(finish("c", &done, true, Some(Duration::from_millis(500))));
        assert_eq!((&*e.kind, &*e.message), ("TimeoutError", "@c block ran longer than call_timeout (0.5s) and was stopped"));
        // The grandchild would write the marker 1.5 s after it started, had it lived.
        std::thread::sleep(Duration::from_millis(2000));
        assert!(!marker.exists(), "the grandchild outlived the timeout");
    }
}
