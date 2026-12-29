//! The `v2` binary: argument parsing, threads and exit codes (INTERNALS 1.2, 1.3, 6.5, 19.1).

// `unsafe` is only where an `#[allow(unsafe_code)]` says why it has to be, and each block says why it is right.
#![deny(unsafe_code)]
#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(not(all(target_arch = "x86_64", target_pointer_width = "64", target_os = "linux")))]
compile_error!("V2 builds and runs on Linux on 64-bit Intel/AMD (x86-64) only");

/// `print!`/`println!`/`eprint!`/`eprintln!` that never panic: a closed or broken stdout or
/// stderr must not turn an exit path into a panic (101) or an abort (6.5). Write errors are
/// ignored; the exit code says what happened. After an interrupt nothing more is printed to
/// stderr: the thread stops there and the run ends with 130 (6.5).
macro_rules! stdout {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = write!(std::io::stdout().lock(), $($t)*);
    }};
}
macro_rules! stdoutln {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stdout().lock(), $($t)*);
    }};
}
macro_rules! stderr {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        $crate::engines::process::stop_if_interrupted();
        let text = format!($($t)*);
        let _ = std::io::stderr().lock().write_all(text.as_bytes());
        $crate::runtime::builtins::wrote_stderr(text.as_bytes());
    }};
}
macro_rules! stderrln {
    ($($t:tt)*) => {{
        use std::io::Write as _;
        $crate::engines::process::stop_if_interrupted();
        let _ = writeln!(std::io::stderr().lock(), $($t)*);
        $crate::runtime::builtins::wrote_stderr(b"\n");
    }};
}

mod adapters;
#[allow(unsafe_code)] // The allocator.
mod alloc;
mod build;
mod cli;
mod codec;
mod config;
mod doctor;
mod engines;
mod ffi;
mod runtime;
mod syntax;
#[allow(unsafe_code)] // System calls, as safe functions.
mod sys;
#[cfg(test)]
mod testing;

use std::io::Write;
use std::process;

use cli::Command;

#[global_allocator]
static SMALL: alloc::Small = alloc::Small;

/// The interpreter thread's stack for a recursion limit (INTERNALS 1.3, 5.9): address space, which
/// takes memory only as calls use it.
pub fn stack_for(max_calls: usize) -> usize {
    match max_calls {
        0..=10_000 => 256 << 20,
        10_001..=40_000 => 1 << 30,
        _ => 4 << 30,
    }
}

/// The smallest one: each a quarter of the one before, they are tried when the system won't reserve
/// a bigger one (a virtual memory limit, `ulimit -v`): recursion then stops sooner.
const SMALLEST_STACK: usize = 16 << 20;

/// The stack the interpreter thread got, for its recursion guard.
static INTERP_STACK_BYTES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(256 << 20);

pub fn interp_stack_bytes() -> usize {
    INTERP_STACK_BYTES.load(std::sync::atomic::Ordering::Relaxed)
}

/// Under an address-space limit, a stack bigger than a quarter of it leaves too little for
/// the heap, and deep recursion ends in an abort ("memory allocation of 104 bytes failed")
/// instead of V2's stack error.
pub fn stack_cap() -> usize {
    sys::address_limit().map_or(usize::MAX, |limit| (limit / 4) as usize)
}

/// Exit code for usage and configuration errors (INTERNALS 18.5, 19.1).
const EXIT_USAGE: i32 = 2;
/// Exit code for an internal panic (INTERNALS 6.5).
const EXIT_PANIC: i32 = 101;

fn main() {
    // This thread reads the config: a small block or two for each environment variable (5.1).
    alloc::mine();
    // glibc gives each thread that allocates an arena of its own, each holding 64 MiB of address
    // space: under `ulimit -v` they, not the program, would use it up. One arena then.
    if sys::address_limit().is_some() {
        #[allow(unsafe_code)] // it needs what only this place knows
        // SAFETY: no other thread runs yet.
        unsafe { sys::one_malloc_arena() };
    }
    // A program `v2 build` made with this runtime in it (23.6): every argument is the program's,
    // and none of what follows about `v2`'s own command line applies.
    let carried = build::carried::find();
    let raw: Vec<std::ffi::OsString> = if carried.is_some() { Vec::new() } else { std::env::args_os().skip(1).collect() };
    // A file V2 couldn't name in its messages and paths: said so, not "no such file" (19.1).
    let file = match raw.first() {
        Some(w) if w == "check" => raw.get(1),
        // Not a flag, nor one of the trial run's arguments, which may be any (after --).
        Some(w) if w == "build" => raw[1..].iter().take_while(|w| *w != "--").find(|w| !w.as_encoded_bytes().starts_with(b"-")),
        first => first,
    };
    if let Some(file) = file.filter(|f| f.to_str().is_none()) {
        stderrln!("v2: the file name '{}' is not valid UTF-8, which V2 needs: the name is in another encoding; rename it", syntax::span::shown_path(&file.to_string_lossy()));
        exit(EXIT_USAGE);
    }
    let args: Vec<String> = raw.iter().map(|a| a.to_string_lossy().into_owned()).collect();

    // A panic anywhere is a V2 bug: one line on stderr, exit 101 (6.5). The write can't fail
    // into a second panic.
    std::panic::set_hook(Box::new(|info| {
        if !ffi::crash::reporting() {
            let _ = writeln!(std::io::stderr().lock(), "v2: internal error: {}", panic_message(info));
        }
    }));

    let command = match carried.map(Command::Carried).map_or_else(|| cli::parse(&args), Ok) {
        Ok(c) => c,
        Err(cli::UsageError(msg)) => {
            stderrln!("v2: {}", syntax::span::shown_path(&msg));
            // `v2 -dash.v2`: a script whose name starts with - (19.1).
            if let Some(first) = args.first().filter(|a| a.starts_with('-')) {
                let named = [first.clone(), format!("{first}.v2")].into_iter().find(|f| std::path::Path::new(f).is_file());
                if let Some(file) = named.map(|f| syntax::span::shown_path(&f)) {
                    stderrln!("to run the file {file}, write: v2 ./{file}");
                }
            }
            stderrln!("run `v2 --help` for usage");
            exit(EXIT_USAGE);
        }
    };

    match command {
        Command::Help => {
            stdout!("{}", cli::HELP);
            exit(0);
        }
        Command::Version => {
            stdoutln!("{}", cli::version_line());
            exit(0);
        }
        _ => {}
    }

    // Config is loaded before the script is parsed (ch. 18), and before the interpreter thread
    // starts, whose stack goes by its recursion_limit; errors exit 2.
    let start = match &command {
        Command::Script { file, .. } | Command::Check { file } | Command::Build { file, .. } => Some(folder_of(file)),
        // The cwd with its links followed, as a run of a script there starts from the script's
        // real folder (18.1).
        Command::Doctor => {
            let cwd = std::env::current_dir().unwrap_or_default();
            Some(std::fs::canonicalize(&cwd).unwrap_or(cwd))
        }
        _ => None,
    };
    let cfg = match start.map_or_else(|| Ok(config::Config::default()), |dir| load_config(&dir)) {
        Ok(cfg) => cfg,
        Err(code) => exit(code),
    };
    let max_calls = match &command {
        Command::Carried(found) => found.max_calls(),
        _ => cfg.recursion_limit(),
    };

    // Before any thread starts: only the interpreter thread takes SIGINT and the others (6.5). (Not
    // sooner: until then they end v2, even while it waits for its config.)
    engines::process::take_interrupts(false);
    let watchdog = engines::process::Watchdog::start();
    let mut command = Some((command, cfg));
    let mut interpreter = None;
    let mut refused = None;
    let cap = stack_cap();
    let sizes = std::iter::successors(Some(stack_for(max_calls)), |s| Some(s / 4)).take_while(|&s| s >= SMALLEST_STACK);
    for size in sizes.filter(|&s| s <= cap || s == SMALLEST_STACK) {
        INTERP_STACK_BYTES.store(size, std::sync::atomic::Ordering::Relaxed);
        // The closure gets the command only when the thread starts.
        let (tx, rx) = std::sync::mpsc::channel::<(Command, config::Config)>();
        match std::thread::Builder::new().name("v2-interp".into()).stack_size(size).spawn(move || {
            engines::process::take_interrupts(true);
            alloc::mine();
            match rx.recv() {
                Ok((command, cfg)) => run(command, std::rc::Rc::new(cfg)),
                Err(_) => 0,
            }
        }) {
            Ok(handle) => {
                let _ = tx.send(command.take().expect("sent once"));
                interpreter = Some(handle);
                break;
            }
            Err(e) => refused = Some(e),
        }
    }
    let code = match interpreter {
        Some(handle) => {
            let code = handle.join().unwrap_or(EXIT_PANIC);
            // A signal that came as the run ended is handled here, then checked below.
            engines::process::take_interrupts(true);
            code
        }
        // The system's limit, not a bug in V2.
        None => {
            let why = refused.map(|e| e.to_string()).unwrap_or_default();
            // The same error for a memory limit and a process limit: both are named.
            stderrln!("v2: cannot start the interpreter thread: {why}");
            stderrln!("a limit set for this shell may be too low: on memory (ulimit -v; V2 needs about 50 MB, deep recursion about 300 MB) or on processes and threads (ulimit -u)");
            1
        }
    };
    watchdog.stop();
    // The run dir goes on every exit path; the interrupt path removes it itself (6.5, 20.3).
    config::rundir::remove();
    // An interrupt that came while the run was ending still ends it with 130 (6.5).
    if engines::process::interrupted() {
        engines::process::exit_interrupted();
    }
    exit(code);
}

/// Runs on the interpreter thread and returns the process exit code.
fn run(command: Command, cfg: std::rc::Rc<config::Config>) -> i32 {
    // Debug builds only: a deliberate panic for the exit-101 test (INTERNALS 22.2).
    #[cfg(debug_assertions)]
    if std::env::var_os("V2_TEST_PANIC").is_some() {
        panic!("V2_TEST_PANIC is set");
    }
    match command {
        Command::Script { file, args } => runtime::run_script(&file, args, cfg),
        Command::Check { file } => doctor::check(&file),
        Command::Build { file, pack } => build::program::build(&file, pack.as_ref(), cfg),
        Command::Doctor => doctor::doctor(cfg),
        Command::CacheClean => build::cache::clean(),
        Command::Carried(found) => build::carried::run(found),
        Command::Help | Command::Version => unreachable!("handled in main"),
    }
}

/// The folder a script lives in (its config's start folder, 18.1): the real file's, a symlink
/// followed, as `script_dir()` and imports see it.
fn folder_of(file: &str) -> std::path::PathBuf {
    let path = std::fs::canonicalize(file).unwrap_or_else(|_| std::path::PathBuf::from(file));
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    }
}

/// Load the configuration, or print the error and give exit code 2 (18.5).
pub(crate) fn load_config(start: &std::path::Path) -> Result<config::Config, i32> {
    config::load(start).map_err(|e| {
        stderrln!("{}", syntax::span::shown_text(&e.0));
        EXIT_USAGE
    })
}

fn panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    let text = info.payload_as_str().unwrap_or("unknown panic");
    match info.location() {
        Some(loc) => format!("{text} ({}:{})", loc.file(), loc.line()),
        None => text.to_string(),
    }
}

/// Flush the standard streams, then end the process with `code` (6.5).
fn exit(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    process::exit(code)
}
