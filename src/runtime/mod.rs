//! The tree-walking interpreter (INTERNALS ch. 5, 6).

pub mod builtins;
pub mod call;
pub mod env;
pub mod error;
pub mod interp;
pub mod jit;
pub mod methods;
pub mod module;
pub mod ops;
pub mod parallel;
pub mod strings;
pub mod value;

use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;

use crate::engines::registry::Registry;
use crate::engines::resolve::CacheMode;
use crate::syntax::span::{os_message, LoadError, SourceMap};
use crate::syntax::{check, lexer, parser};
use error::{render_diag, render_error, Flow};
use interp::Interp;

/// `v2 FILE [ARGS...]` on the interpreter thread; returns the exit code (6.1, 6.5).
pub fn run_script(path: &str, args: Vec<String>, cfg: Rc<crate::config::Config>) -> i32 {
    // A missing FILE or a folder: what to do next (19.1).
    if let Some(msg) = crate::cli::entry_error(path, &args.iter().map(String::as_str).collect::<Vec<_>>(), "v2") {
        stderrln!("v2: {msg}");
        return 2;
    }
    // A Python or JS file given to V2 gets a note after its errors.
    let note = || {
        if let Some(note) = crate::cli::foreign_file_note(path) {
            stderrln!("{note}");
        }
    };
    let mut sm = SourceMap::new();
    let file = match sm.load(Path::new(path)) {
        Ok(id) => id,
        Err(LoadError::Io(msg, hint)) => {
            stderrln!("v2: {msg}");
            // What to do next (19.1).
            if let Some(h) = hint {
                stderrln!("{h}");
            }
            return 2;
        }
        Err(LoadError::NotUtf8 { display, line, col, message }) => {
            stderrln!("{display}:{line}:{col}: SyntaxError: {message}");
            return 1;
        }
    };
    let mut program = match lexer::lex(&sm, file).and_then(|toks| parser::parse_program(&sm, toks)) {
        Ok(p) => p,
        Err(d) => {
            stderr!("{}", render_diag(&sm, &d));
            note();
            return 1;
        }
    };
    // Static checks report every violation, in source order (4.5).
    let diags = check::check(&program);
    if !diags.is_empty() {
        for d in &diags {
            stderr!("{}", render_diag(&sm, d));
        }
        note();
        return 1;
    }
    crate::syntax::resolve::resolve(&mut program);
    // Every file the import literals name, depth-first; their diagnostics wait for the
    // import that reaches them (6.1 step 2).
    let mut parsed = HashMap::new();
    module::parse_graph(&mut sm, file, &program, &mut parsed);
    // A script v2 build can build runs as its program when there is one (INTERNALS 23.5).
    let cached = crate::build::runs::find(path, &sm, file, &program, &parsed);
    if let Some(c) = &cached {
        c.run_built(&args);
    }
    let started = std::time::Instant::now();
    let mut interp = Interp::new(sm, parsed, crate::interp_stack_bytes(), Registry::real(cfg, CacheMode::ReadWrite));
    interp.args = args;
    let result = interp.run(file, &program);
    // Program output comes before the error that ended it (5.10). Output that can't be written
    // at the end is reported, and a run that would have exited 0 exits 1 (6.5).
    let mut broken = false;
    let flushed = lost(&mut interp.out, &mut broken);
    if let Some(m) = &flushed {
        builtins::start_line();
        stderrln!("v2: {m}");
    }
    let ended_early = result.is_err();
    let code = match result {
        Ok(()) => 0,
        Err(Flow::Error(e)) => {
            // On a line of its own, after `print("x", end: "")` too (2.4).
            builtins::start_line();
            stderr!("{}", render_error(&interp.sm, &e));
            note();
            // No usable toolchain is exit 3 (6.5, 19.1).
            if &*e.kind == "LangNotFoundError" {
                3
            } else {
                1
            }
        }
        Err(Flow::Exit(code)) => code,
        Err(Flow::Return(_) | Flow::Break | Flow::Continue) => {
            unreachable!("return, break and continue are placed statically (4.5)")
        }
    };
    let code = end_run(&mut interp, code, ended_early, flushed, broken);
    // A run that took a while: its program built for the next start (23.5).
    if let Some(c) = cached.filter(|_| started.elapsed() >= crate::build::runs::WORTH_BUILDING && !crate::engines::process::interrupted()) {
        c.build_later();
    }
    code
}

/// Output that never reached stdout and that no `IOError` told the program about (6.5). A
/// reader that went away (`| head`) is no error to report: the run ends as it would (`broken`),
/// but a run that would have exited 0 exits 141.
fn lost(out: &mut builtins::Out, broken: &mut bool) -> Option<String> {
    match out.flush() {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
            *broken = true;
            None
        }
        Err(e) => Some(format!("cannot write to stdout: {}", os_message(&e))),
        Ok(()) => out.lost.take().map(|m| m.to_string()),
    }
}

/// The end of a run whose program has ended with `code`, its output flushed (`flushed`: what
/// that lost, already reported) and its uncaught error printed: the exit code (6.5). A script's
/// run, and a built program's that carries this runtime (23.6).
pub(crate) fn end_run(interp: &mut Interp, code: i32, ended_early: bool, flushed: Option<String>, mut broken: bool) -> i32 {
    // Then the engines stop: `bye`, one shared grace period that still forwards their output,
    // kill and reap; late output is flushed too (6.5, 8.7).
    let cut_off = interp.shutdown_sessions();
    let late = lost(&mut interp.out, &mut broken);
    if let (None, Some(m)) = (&flushed, &late) {
        builtins::start_line();
        stderrln!("v2: {m}");
    }
    // A worker the grace period cut off: a note each, which doesn't change the exit code; none
    // when stdout's reader went away, as nothing else is reported then (8.7).
    if !broken {
        for note in cut_off {
            builtins::start_line();
            stderrln!("{note}");
        }
    }
    // `exit(n)` or an uncaught error: a block's live display may never have ended (6.5).
    if ended_early {
        crate::engines::process::cursor_back();
    }
    match code {
        0 if broken => crate::engines::process::EXIT_BROKEN_PIPE,
        0 if flushed.is_some() || late.is_some() => 1,
        // A worker reported an error no V2 call could raise (a JS timer's, a Python thread's).
        0 if interp.reported => 1,
        code => code,
    }
}
