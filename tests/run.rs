//! The V2 test harness (INTERNALS 22.2), run with `cargo test --test run`.
//!
//! Every `tests/**/*.v2` file outside a `fixtures/` folder is a test. It runs as `v2 <file>` from
//! its own folder with a fresh temporary home and stdout/stderr captured. Its stdin is `<name>.in`,
//! once through a pipe and once the file itself, or an empty closed pipe without one. Leading `//`
//! header comments set expectations:
//!
//! ```text
//! // exit: 1                  expected exit code (default 0)
//! // stderr: <text>           must appear in stderr; repeatable, matched in order
//! // args: a b                arguments passed after the file name
//! // timeout: 60              seconds before the test is killed (default 30)
//! // stdin: file              `<name>.in` only as the file
//! ```
//!
//! A `#!` first line comes before the header.
//!
//! Stdout must equal `<name>.out`, and must be empty without that file. A
//! test with neither a `.out` file nor a `stderr:` line is rejected. `// requires: py js` skips a
//! test when an engine is missing: one generated probe per run asks `has_lang` for every tag
//! named; a skip is listed in the summary and never counts as a pass, and with
//! `V2_TEST_REQUIRE=py,js` it is a failure.
//!
//! The command-line cases (`--version`, `--help`, usage errors) are ordinary Rust tests below.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_v2");
const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Skips the test where one of these languages isn't here, or fails it when `V2_TEST_REQUIRE` names
/// it (22.2).
macro_rules! needs {
    ($($tag:expr),+) => {
        $(if !needs($tag) {
            return;
        })+
    };
}

// ---------------------------------------------------------------------------------------------
// Headers

#[derive(Debug, PartialEq)]
struct Header {
    exit: i32,
    stderr: Vec<String>,
    args: Vec<String>,
    timeout: u64,
    /// Only as the file: a program that a block starts gets what V2 has read ahead of a file, not of a
    /// pipe (9.9).
    stdin_file: bool,
    requires: Vec<String>,
    /// Why the test's output differs when it is built (23.4): `V2_TEST_BUILD` skips it.
    built: Option<String>,
}

fn parse_header(src: &str) -> Result<Header, String> {
    let mut h = Header {
        exit: 0,
        stderr: Vec::new(),
        args: Vec::new(),
        timeout: DEFAULT_TIMEOUT_SECS,
        stdin_file: false,
        requires: Vec::new(),
        built: None,
    };
    let src = src.strip_prefix('\u{feff}').unwrap_or(src);
    // A `#!` first line (DOCS 3.1) comes before the header.
    let src = if src.starts_with("#!") { src.split_once('\n').map_or("", |(_, rest)| rest) } else { src };
    for line in src.lines() {
        let Some(comment) = line.trim_end_matches('\r').strip_prefix("//") else {
            break;
        };
        let Some((key, value)) = comment.trim_start().split_once(':') else {
            continue;
        };
        let value = value.trim();
        match key.trim() {
            "exit" => h.exit = value.parse().map_err(|_| format!("bad `exit:` header `{value}`"))?,
            "stderr" => h.stderr.push(value.to_string()),
            "args" => h.args = value.split_whitespace().map(String::from).collect(),
            "timeout" => {
                h.timeout = value.parse().map_err(|_| format!("bad `timeout:` header `{value}`"))?
            }
            "stdin" if value == "file" => h.stdin_file = true,
            "requires" => h.requires = value.split_whitespace().map(String::from).collect(),
            "built" => h.built = Some(value.to_string()),
            _ => {} // an ordinary comment that happens to contain a colon
        }
    }
    Ok(h)
}

// ---------------------------------------------------------------------------------------------
// Running one test

enum Outcome {
    Pass,
    Fail(String),
    Skip(String),
}

/// A fresh, empty home directory per test (INTERNALS 22.2, isolation).
struct TempHome(PathBuf);

impl TempHome {
    fn new() -> TempHome {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "v2-test-home-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp home");
        TempHome(dir)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// `v2` with an isolated environment: fresh HOME, rustup/cargo homes kept, and no
/// inherited `V2_LANG_*` overrides (nor `V2_ENGINE_*`, their name before 11.6), nor a developer's
/// activated venv (`VIRTUAL_ENV`, which doctor's notes and an ImportError's hint read): a test
/// that wants one sets it.
fn v2_command(home: &Path) -> Command {
    program_command(Path::new(BIN), home)
}

/// `v2_command`'s environment for another program: a built test (`V2_TEST_BUILD`, 23.4).
fn program_command(program: &Path, home: &Path) -> Command {
    let real_home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    let rustup = std::env::var_os("RUSTUP_HOME").map(PathBuf::from).unwrap_or(real_home.join(".rustup"));
    let cargo = std::env::var_os("CARGO_HOME").map(PathBuf::from).unwrap_or(real_home.join(".cargo"));
    let mut cmd = Command::new(program);
    for (key, _) in std::env::vars_os() {
        let key_text = key.to_string_lossy().to_ascii_uppercase();
        if key_text.starts_with("V2_LANG_") || key_text.starts_with("V2_ENGINE_") {
            cmd.env_remove(&key);
        }
    }
    cmd.env_remove("VIRTUAL_ENV");
    // An activated venv's bin (Scripts) folder on the developer's PATH changes which Python the
    // runs find, and so their hints: left out (the second review of round 19), worked out once
    // per test process, as WSL's PATH has dozens of /mnt/c folders to look at. A test that wants
    // one sets PATH itself.
    static PATH_WITHOUT_VENVS: std::sync::OnceLock<Option<std::ffi::OsString>> = std::sync::OnceLock::new();
    let path = PATH_WITHOUT_VENVS.get_or_init(|| {
        let path = std::env::var_os("PATH")?;
        let all: Vec<PathBuf> = std::env::split_paths(&path).collect();
        let kept: Vec<&PathBuf> = all.iter().filter(|d| !d.parent().is_some_and(|p| p.join("pyvenv.cfg").is_file())).collect();
        if kept.len() < all.len() { std::env::join_paths(kept).ok() } else { None }
    });
    if let Some(path) = path {
        cmd.env("PATH", path);
    }
    cmd.env("HOME", home).env("RUSTUP_HOME", rustup).env("CARGO_HOME", cargo);
    // CI's minimum-versions job compiles @rust blocks with the oldest Rust V2 supports (22.5).
    if let Some(toolchain) = std::env::var_os("V2_TEST_RUST_TOOLCHAIN") {
        cmd.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    // Zig's global cache (its standard library built once) stays the real one, as rustup's and
    // cargo's homes do: in a fresh HOME every @zig build would start over.
    let zig_cache = std::env::var_os("ZIG_GLOBAL_CACHE_DIR").map(PathBuf::from).or_else(|| std::env::var_os("XDG_CACHE_HOME").map(|x| PathBuf::from(x).join("zig"))).unwrap_or(real_home.join(".cache").join("zig"));
    cmd.env("ZIG_GLOBAL_CACHE_DIR", zig_cache);
    // Go's build and module caches too: a fresh one builds Go's standard library again (22.5).
    let go_cache = std::env::var_os("GOCACHE").map(PathBuf::from).or_else(|| std::env::var_os("XDG_CACHE_HOME").map(|x| PathBuf::from(x).join("go-build"))).unwrap_or(real_home.join(".cache").join("go-build"));
    let go_path = std::env::var_os("GOPATH").and_then(|p| std::env::split_paths(&p).next()).unwrap_or(real_home.join("go"));
    let go_mods = std::env::var_os("GOMODCACHE").map(PathBuf::from).unwrap_or(go_path.join("pkg").join("mod"));
    cmd.env("GOCACHE", go_cache).env("GOMODCACHE", go_mods);
    // tests/custom's bridged engines run the scripted adapter; a script that doesn't declare
    // `fake` ignores the variable (22.2, 18.4).
    cmd.env("V2_LANG_FAKE", fake_adapter());
    cmd
}

/// A Lua for the conformance kit, looked up as V2 looks (7.2): `lua5.5`, `lua5.4` (Debian and
/// Ubuntu name them so), then `lua`, on PATH.
fn lua_program() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    let names: &[&str] = &["lua5.5", "lua5.4", "lua"];
    names.iter().find_map(|n| std::env::split_paths(&path).map(|d| d.join(n)).find(|p| p.is_file()))
}

/// A Cargo example, which `cargo test` builds next to the binary (22.3).
fn example(name: &str) -> PathBuf {
    let dir = Path::new(BIN).parent().expect("the binary's folder").join("examples");
    dir.join(name)
}

/// `tests/tools/fake_adapter.rs` (22.3).
fn fake_adapter() -> PathBuf {
    example("fake_adapter")
}

/// The conformance kit (`tests/tools/vep_check.rs`, 17.6) run against an adapter: its report when it
/// fails.
fn kit_check(kit: &str, argv: &[&std::ffi::OsStr], env: &[(&str, &str)]) -> Result<(), String> {
    let kit = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/custom/kit").join(kit);
    let out = Command::new(example("vep_check")).arg(kit).arg("--").args(argv).envs(env.iter().copied()).stdin(Stdio::null()).output().unwrap();
    if out.status.success() {
        Ok(())
    } else {
        Err(format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
    }
}

#[test]
fn the_conformance_kit_passes_the_fake_adapter() {
    // 17.6, 22.3: every check of the kit, on the scripted adapter.
    let fake = fake_adapter();
    if let Err(report) = kit_check("fake.kit.json", &[fake.as_os_str()], &[]) {
        panic!("{report}");
    }
}

#[test]
fn the_conformance_kit_passes_the_lua_adapter() {
    // 17.6: the built-in Lua adapter (5.8; first written from the spec alone) passes every check.
    let Some(lua) = lua_program().filter(|_| needs("lua")) else {
        return;
    };
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapters/lua.lua");
    if let Err(report) = kit_check("lua.kit.json", &[lua.as_os_str(), adapter.as_os_str()], &[]) {
        panic!("{report}");
    }
}

#[test]
fn the_conformance_kit_passes_the_python_adapter() {
    // 17.6: the built-in py adapter is the reference the kit is held to, so a check that the
    // spec doesn't ask for fails here first.
    needs!("py");
    let (code, stdout, stderr, _home) = run_with_files(&[("exe.v2", "@py { import sys; print(sys.executable) }\n")], &["exe.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let python = std::ffi::OsString::from(stdout.trim());
    let adapter = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/adapters/py.py");
    let argv = [python.as_os_str(), "-B".as_ref(), "-u".as_ref(), adapter.as_os_str()];
    if let Err(report) = kit_check("py.kit.json", &argv, &[("PYTHONUTF8", "1"), ("PYTHONIOENCODING", "utf-8")]) {
        panic!("{report}");
    }
}

#[test]
fn the_python_adapters_errors_read_the_same_on_pypy() {
    // DOCS 5's PyPy note: a trace leaves PyPy's import machinery out, the hint names a file that
    // hides a standard module, and datetime's types keep their names, so these tests' .out files
    // hold on PyPy too. Skipped where pypy3 isn't on PATH (CI doesn't install it).
    let path = std::env::var_os("PATH").unwrap_or_default();
    let Some(pypy) = std::env::split_paths(&path).map(|d| d.join("pypy3")).find(|p| p.is_file()) else {
        let _ = writeln!(std::io::stderr(), "SKIP the_python_adapters_errors_read_the_same_on_pypy (pypy3 not on PATH)");
        return;
    };
    let tests = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut failures = Vec::new();
    for rel in ["engines/py/syntax_in_module.v2", "engines/py/shadow/hidden_in_block.v2", "engines/py/to_v2_items.v2"] {
        let file = tests.join(rel);
        let header = parse_header(&std::fs::read_to_string(&file).expect("test exists")).expect("header parses");
        let expected = std::fs::read(file.with_extension("out")).expect(".out exists");
        let home = TempHome::new();
        let mut cmd = v2_command(&home.0);
        cmd.arg(file.file_name().expect("has a name"))
            .env("V2_LANG_PY", &pypy)
            .current_dir(file.parent().expect("has a folder"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = wait_with_timeout(cmd.spawn().expect("v2 starts"), Vec::new(), Duration::from_secs(120)).unwrap_or_else(|e| panic!("{rel}: {e}"));
        if let Outcome::Fail(why) = judge(&header, Some(expected), output) {
            failures.push(format!("{rel} on PyPy: {why}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// Wait for `child` with a deadline. Stdin is fed and stdout/stderr (those that are piped) are
/// drained on helper threads, so neither a child that never reads its input nor a chatty child
/// can block the harness; on the deadline the child is killed.
fn wait_with_timeout(mut child: Child, input: Vec<u8>, timeout: Duration) -> Result<Output, String> {
    let start = Instant::now();
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        }); // the pipe closes when the writer finishes
    }
    fn drain(stream: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<Vec<u8>> {
        std::thread::spawn(move || {
            let mut v = Vec::new();
            if let Some(mut s) = stream {
                let _ = s.read_to_end(&mut v);
            }
            v
        })
    }
    let out_t = drain(child.stdout.take());
    let err_t = drain(child.stderr.take());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {} s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(format!("wait failed: {e}")),
        }
    };
    Ok(Output { status, stdout: out_t.join().unwrap_or_default(), stderr: err_t.join().unwrap_or_default() })
}

/// `cmd` started with no input, its output kept.
#[track_caller]
fn start(cmd: &mut Command) -> Child {
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("start the program")
}

/// `cmd` run to its end with no input: exit code, stdout and stderr.
#[track_caller]
fn finish(cmd: &mut Command) -> (Option<i32>, String, String) {
    finish_with(cmd, Stdio::null())
}

/// The same with `input` as its stdin.
#[track_caller]
fn finish_with(cmd: &mut Command, input: Stdio) -> (Option<i32>, String, String) {
    let child = cmd.stdin(input).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("start the program");
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(300)).unwrap();
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    (out.status.code(), text(&out.stdout), text(&out.stderr))
}

/// `cmd` under a limit, as `ulimit` sets one (RLIMIT_AS is `-v`, in bytes).
fn with_limit(cmd: &mut Command, what: libc::__rlimit_resource_t, bytes: libc::rlim_t) -> &mut Command {
    let limit = libc::rlimit { rlim_cur: bytes, rlim_max: bytes };
    let set = move || if unsafe { libc::setrlimit(what, &limit) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) };
    // SAFETY: setrlimit is async-signal-safe and touches only the child.
    unsafe { std::os::unix::process::CommandExt::pre_exec(cmd, set) }
}

/// `cmd` without huge pages, for a test that measures memory: with them what a program touches is 2 MB more or less, by what
/// the kernel has at hand.
fn without_huge_pages(cmd: &mut Command) -> &mut Command {
    // SAFETY: prctl is async-signal-safe and touches only the child.
    let set = || if unsafe { libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) };
    unsafe { std::os::unix::process::CommandExt::pre_exec(cmd, set) }
}

/// `cmd` run to its end with stdout on a full disk: exit code and stderr.
#[track_caller]
fn on_a_full_disk(cmd: &mut Command) -> (Option<i32>, String) {
    let child = cmd.stdin(Stdio::null()).stdout(failing_stdout()).stderr(Stdio::piped()).spawn().expect("start the program");
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(120)).unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// Whether `done` comes true within `secs` seconds.
fn wait_until(secs: u64, done: impl Fn() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while !done() {
        if Instant::now() > deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    true
}

/// The process id that a program writes to `file`, once it is there.
#[track_caller]
fn pid_in(file: &Path) -> u32 {
    let pid = || std::fs::read_to_string(file).ok().and_then(|s| s.trim().parse().ok());
    assert!(wait_until(60, || pid().is_some()), "no process id in {}", file.display());
    pid().unwrap()
}

/// Send `sig` to a process that this test started.
fn signal(pid: u32, sig: i32) {
    // SAFETY: a plain signal to a process of this test's.
    unsafe { libc::kill(pid as libc::pid_t, sig) };
}

/// `files` (path, text) written under `dir`, with their folders.
fn write_files(dir: &Path, files: &[(&str, &str)]) {
    for (path, text) in files {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
}

/// A home with these files (path, text) in it.
fn home_with(files: &[(&str, &str)]) -> TempHome {
    let home = TempHome::new();
    write_files(&home.0, files);
    home
}

/// `parts` are in `text`, one after the other.
#[track_caller]
fn in_order(text: &str, parts: &[&str]) {
    let mut at = 0;
    for part in parts {
        let i = text[at..].find(part).unwrap_or_else(|| panic!("{part:?} not in order in:\n{text}"));
        at += i + part.len();
    }
}

/// What a run that ends with exit code 0 wrote: stdout and stderr.
#[track_caller]
fn ok((code, stdout, stderr): (Option<i32>, String, String)) -> (String, String) {
    assert_eq!(code, Some(0), "{stderr}");
    (stdout, stderr)
}

/// The C runtime of built programs (23.3), and the one of those with blocks, compiled in a home of their own: each
/// test would compile them again in its new one, 5 seconds of a CPU.
fn compiled_runtime() -> TempHome {
    let home = home_with(&[("plain.v2", "print(1)\n"), ("blocks.v2", "print(has_lang(\"py\"))\n")]);
    for name in ["plain.v2", "blocks.v2"] {
        // (Where they don't compile, the tests say why.)
        let _ = v2_command(&home.0).args(["build", name]).current_dir(&home.0).output();
    }
    home
}

fn run_test(path: &Path, engines: &Engines, runtime: Option<&TempHome>) -> Outcome {
    let src = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) => return Outcome::Fail(format!("cannot read test: {e}")),
    };
    let header = match parse_header(&src) {
        Ok(h) => h,
        Err(e) => return Outcome::Fail(e),
    };
    match skip_reason(&header.requires, engines) {
        Ok(None) => {}
        Ok(Some(why)) => return Outcome::Skip(why),
        Err(why) => return Outcome::Fail(why),
    }
    let dir = path.parent().expect("test has a folder");
    let name = path.file_name().expect("test has a name").to_string_lossy().into_owned();
    let expected_out = match std::fs::read(path.with_extension("out")) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Outcome::Fail(format!("cannot read the .out file: {e}")),
    };
    if expected_out.is_none() && header.stderr.is_empty() {
        return Outcome::Fail("has neither a .out file nor a `stderr:` header".into());
    }
    let input = path.with_extension("in");
    let stdin_data = std::fs::read(&input).unwrap_or_default();

    let home = TempHome::new();
    if let Some(runtime) = runtime {
        let copy = "cp -a --parents .v2/cache/build/rt-* \"$1\"";
        let _ = Command::new("sh").args(["-c", copy, "sh"]).arg(&home.0).current_dir(&runtime.0).stderr(Stdio::null()).status();
    }
    // `V2_TEST_BUILD=1` (23.4): the test built with `v2 build`, next to it so `script_dir()` is
    // its folder, and the built program run in its place; one that can't be built is skipped.
    let built = std::env::var_os("V2_TEST_BUILD").is_some().then(|| {
        static N: AtomicU64 = AtomicU64::new(0);
        dir.join(format!(".{name}.built-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)))
    });
    if let (Some(_), Some(why)) = (&built, &header.built) {
        return Outcome::Skip(format!("differs built: {why}"));
    }
    if let Some(out) = &built {
        let mut cmd = v2_command(&home.0);
        cmd.arg("build").arg(&name).env("V2_TEST_BUILD_OUT", out).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return Outcome::Fail(format!("cannot start v2 build: {e}")),
        };
        let output = match wait_with_timeout(child, Vec::new(), Duration::from_secs(300)) {
            Ok(o) => o,
            Err(e) => return Outcome::Fail(e),
        };
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if !output.status.success() {
            let _ = std::fs::remove_file(out);
            if stderr.contains("v2 build can't build") {
                return Outcome::Skip("holds what v2 build can't build".into());
            }
            // A block that doesn't compile stops `v2 build` (23.6): a test of the error a run
            // gets from one, which the test's expected output shows (its kind or its message),
            // has no program to run.
            let mut first = stderr.lines().next().unwrap_or("").splitn(3, ": ").skip(1);
            let (kind, message) = (first.next().unwrap_or(""), first.next().unwrap_or(""));
            let expected = format!("{}{}", String::from_utf8_lossy(expected_out.as_deref().unwrap_or_default()), header.stderr.join("\n"));
            let block_error = ["BuildError", "ImportError", "LibraryError", "LangNotFoundError"].contains(&kind);
            if block_error && (expected.contains(kind) || (!message.is_empty() && expected.contains(message))) {
                return Outcome::Skip("a block of it doesn't compile, which stops v2 build".into());
            }
            // V2's own problems with the program (a SyntaxError, a bad v2.toml) are the build's
            // to report, as a run reports them; the build's own failures fail the test.
            if stderr.contains("internal error") || stderr.contains("doesn't build") || stderr.contains("v2 build needs") {
                return Outcome::Fail(format!("v2 build failed ({:?}):\n{stderr}", output.status.code()));
            }
            return judge(&header, expected_out, output);
        }
    }
    let mut cmd = match &built {
        Some(out) => program_command(out, &home.0),
        None => {
            let mut cmd = v2_command(&home.0);
            cmd.arg(&name);
            cmd
        }
    };
    cmd.args(&header.args).current_dir(dir).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut outcome = Outcome::Pass;
    let ways: &[bool] = if header.stdin_file { &[true] } else if input.is_file() { &[false, true] } else { &[false] };
    for &as_file in ways {
        cmd.stdin(if as_file { std::fs::File::open(&input).expect("the .in file opens").into() } else { Stdio::piped() });
        let spawned = cmd.spawn();
        let output = spawned.map_err(|e| format!("cannot start v2: {e}")).and_then(|child| wait_with_timeout(child, stdin_data.clone(), Duration::from_secs(header.timeout)));
        outcome = output.map_or_else(Outcome::Fail, |o| judge(&header, expected_out.clone(), o));
        if let Outcome::Fail(why) = &mut outcome {
            if as_file {
                why.push_str("\n(its stdin the file itself)");
            }
            break;
        }
    }
    // The built program goes however its run ended, one that couldn't start too.
    if let Some(out) = &built {
        let _ = std::fs::remove_file(out);
    }
    outcome
}

/// A test's output against its expectations: without a `.out` file it prints nothing.
fn judge(header: &Header, expected_out: Option<Vec<u8>>, output: Output) -> Outcome {
    let stdout = output.stdout;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let mut problems = Vec::new();
    let code = output.status.code();
    if code != Some(header.exit) {
        problems.push(format!("exit code {code:?}, expected {}", header.exit));
    }
    let expected = expected_out.unwrap_or_default();
    if stdout != expected {
        problems.push(format!(
            "stdout differs\n--- expected\n{}--- got\n{}---",
            String::from_utf8_lossy(&expected),
            String::from_utf8_lossy(&stdout)
        ));
    }
    let mut at = 0;
    for needle in &header.stderr {
        match stderr[at..].find(needle.as_str()) {
            Some(i) => at += i + needle.len(),
            None => problems.push(format!("stderr lacks (in order): {needle}")),
        }
    }
    if problems.is_empty() {
        Outcome::Pass
    } else {
        Outcome::Fail(format!("{}\n--- stderr\n{stderr}---", problems.join("\n")))
    }
}

fn discover(dir: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "fixtures") {
                continue;
            }
            discover(&path, found);
        } else if path.extension().is_some_and(|e| e == "v2") {
            found.push(path);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// `requires:` (INTERNALS 22.2)

/// Which engines this machine has, and which ones `V2_TEST_REQUIRE` insists on.
struct Engines {
    available: Result<HashMap<String, bool>, String>,
    required: Vec<String>,
}

/// One generated probe for every tag named in a `requires:` header (INTERNALS 22.2).
fn engine_availability(tags: &[String]) -> Result<HashMap<String, bool>, String> {
    if tags.is_empty() {
        return Ok(HashMap::new());
    }
    if let Some(bad) = tags.iter().find(|t| t.is_empty() || !t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')) {
        return Err(format!("bad `requires:` tag {bad:?}"));
    }
    let src: String = tags.iter().map(|t| format!("print(has_lang(\"{t}\"))\n")).collect();
    let home = TempHome::new();
    std::fs::write(home.0.join("probe.v2"), src).map_err(|e| e.to_string())?;
    let child = v2_command(&home.0)
        .arg("probe.v2")
        .current_dir(&home.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot start v2: {e}"))?;
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(120))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if out.status.code() != Some(0) || lines.len() != tags.len() {
        return Err(format!("the has_lang probe failed: {}", String::from_utf8_lossy(&out.stderr)));
    }
    Ok(tags.iter().cloned().zip(lines.iter().map(|l| *l == "true")).collect())
}

/// `Ok(Some(why))`: skip; `Err(why)`: fail (a required engine is missing, or the probe failed).
fn skip_reason(requires: &[String], engines: &Engines) -> Result<Option<String>, String> {
    if requires.is_empty() {
        return Ok(None);
    }
    let available = engines.available.as_ref().map_err(|e| e.clone())?;
    let missing: Vec<&String> = requires.iter().filter(|t| !available.get(*t).copied().unwrap_or(false)).collect();
    // Any required tag that is missing fails the test, whatever the header's order.
    if let Some(tag) = missing.iter().find(|t| engines.required.contains(t)) {
        return Err(format!("language {tag} not available, and V2_TEST_REQUIRE requires it"));
    }
    Ok(missing.first().map(|tag| format!("language {tag} not available")))
}

#[test]
fn requires_skip_rules() {
    let engines = |avail: &[(&str, bool)], required: &[&str]| Engines {
        available: Ok(avail.iter().map(|(t, a)| (t.to_string(), *a)).collect()),
        required: required.iter().map(|t| t.to_string()).collect(),
    };
    let req = |tags: &[&str]| tags.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    let e = engines(&[("py", true), ("js", false)], &[]);
    assert_eq!(skip_reason(&req(&[]), &e), Ok(None));
    assert_eq!(skip_reason(&req(&["py"]), &e), Ok(None));
    assert_eq!(skip_reason(&req(&["py", "js"]), &e), Ok(Some("language js not available".into())));
    let e = engines(&[("py", true), ("js", false)], &["js"]);
    assert!(skip_reason(&req(&["js"]), &e).is_err(), "a required language that is missing fails");
    let e = engines(&[("py", false), ("js", false)], &["js"]);
    assert!(skip_reason(&req(&["py", "js"]), &e).is_err(), "also after a missing tag that is not required");
    let broken = Engines { available: Err("probe failed".into()), required: Vec::new() };
    assert_eq!(skip_reason(&req(&["py"]), &broken), Err("probe failed".into()));
    assert_eq!(skip_reason(&req(&[]), &broken), Ok(None), "only tests that need languages care");
}

#[test]
fn v2_files() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests");
    let mut tests = Vec::new();
    discover(&root, &mut tests);
    let mut tags: Vec<String> = Vec::new();
    for path in &tests {
        let header = std::fs::read_to_string(path).ok().and_then(|src| parse_header(&src).ok());
        for tag in header.map(|h| h.requires).unwrap_or_default() {
            if !tags.contains(&tag) {
                tags.push(tag);
            }
        }
    }
    let engines = Engines {
        available: engine_availability(&tags),
        required: std::env::var("V2_TEST_REQUIRE")
            .unwrap_or_default()
            .split(',')
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
    };
    // `V2_TEST_ONLY=text`: the tests whose path holds it (22.2).
    let only = std::env::var("V2_TEST_ONLY").unwrap_or_default();
    let shown = |path: &Path| path.strip_prefix(&root).unwrap_or(path).display().to_string();
    tests.retain(|path| shown(path).contains(&only));
    let built = ["V2_TEST_BUILD", "V2_TEST_BUILT_RUN"].iter().any(|v| std::env::var_os(v).is_some());
    let runtime = built.then(compiled_runtime);
    // As many at once as there are cores.
    let next = AtomicU64::new(0);
    let runner = || std::iter::from_fn(|| tests.get(next.fetch_add(1, Ordering::Relaxed) as usize)).map(|path| (path, run_test(path, &engines, runtime.as_ref()))).collect::<Vec<_>>();
    let mut outcomes = std::thread::scope(|s| {
        let runners: Vec<_> = (0..std::thread::available_parallelism().map_or(1, |n| n.get())).map(|_| s.spawn(runner)).collect();
        runners.into_iter().flat_map(|r| r.join().expect("a test's thread panicked")).collect::<Vec<_>>()
    });
    outcomes.sort_by_key(|(path, _)| *path);
    let (mut passed, mut failed, mut skipped, mut again) = (0, Vec::new(), Vec::new(), Vec::new());
    for (path, mut outcome) in outcomes {
        // Beside the others a test can meet its time limit: such a one runs once more by itself, and that counts.
        if let Outcome::Fail(why) = &outcome {
            if why.starts_with("timed out") {
                again.push(format!("AGAIN {}: {why}", shown(path)));
                outcome = run_test(path, &engines, runtime.as_ref());
            }
        }
        match outcome {
            Outcome::Pass => passed += 1,
            Outcome::Fail(why) => failed.push(format!("FAIL {}: {why}", shown(path))),
            Outcome::Skip(why) => skipped.push(format!("SKIP {} ({why})", shown(path))),
        }
    }
    // Written to the real stderr, not via eprintln!, so libtest doesn't hide the summary and the
    // skip list on passing runs (INTERNALS 22.2: a skip must never look like a pass).
    let mut err = std::io::stderr().lock();
    for line in skipped.iter().chain(&again).chain(&failed) {
        let _ = writeln!(err, "{line}");
    }
    let _ = writeln!(err, ".v2 tests: {passed} passed, {} failed, {} skipped", failed.len(), skipped.len());
    drop(err);
    assert!(failed.is_empty(), "{} .v2 test(s) failed", failed.len());
}

// ---------------------------------------------------------------------------------------------
// Command-line cases (INTERNALS 19.1)

#[test]
fn version_prints_crate_version_and_protocol() {
    let (code, out, _, _home) = run_with_files(&[], &["--version"]);
    assert_eq!((code, out), (Some(0), format!("v2 {} (VEP/1)\n", env!("CARGO_PKG_VERSION"))));
}

#[test]
fn help_lists_commands_and_exit_codes() {
    let (code, text, _, _home) = run_with_files(&[], &["--help"]);
    assert_eq!(code, Some(0));
    for needle in ["v2 FILE [ARGS...]", "v2 check FILE", "v2 doctor ", "v2 cache clean", "v2 --version", "130", "check found"] {
        assert!(text.contains(needle), "help lacks {needle:?}");
    }
    for gone in ["FLAGS", "--engine", "--no-cache", "v2 run", "TAG"] {
        assert!(!text.contains(gone), "help still has {gone:?}");
    }
}

#[test]
fn usage_errors_exit_2() {
    for (args, needle) in [
        (&[][..], "no script given"),
        (&["--frobnicate", "x.v2"][..], "unknown flag `--frobnicate`"),
        (&["--engine", "py=x", "x.v2"][..], "unknown flag `--engine`"),
        (&["--no-cache", "x.v2"][..], "unknown flag `--no-cache`"),
        (&["doctor", "py"][..], "unexpected argument `py` after `v2 doctor`"),
        (&["run"][..], "there is no 'run' command: to run a script, type: v2 FILE"),
        (&["check"][..], "needs a FILE"),
        (&["no_such_script.v2"][..], "cannot find 'no_such_script.v2' in "),
    ] {
        let (code, _, err, _home) = run_with_files(&[], args);
        assert_eq!(code, Some(2), "args {args:?}");
        assert!(err.contains(needle), "args {args:?}: stderr {err:?} lacks {needle:?}");
    }
}

#[test]
fn first_run_mistakes_say_what_to_do_next() {
    // INTERNALS 19.1: a FILE that is missing or is a folder ends with what to do next (exit 2),
    // and a JavaScript file given to V2 gets a note after its error.
    let files = [("hello.v2", "print(1)\n"), ("notes.v2.txt", "print(2)\n"), ("proj/main.v2", "print(3)\n"), ("app.js", "console.log(\"hi\")\n")];
    let cases: Vec<(Vec<&str>, i32, String)> = vec![
        (vec!["hello"], 2, "did you mean 'hello.v2'?".into()),
        (vec!["notes.v2"], 2, "there is a 'notes.v2.txt': your editor added '.txt', so rename it to 'notes.v2'".into()),
        (vec!["helo.v2"], 2, "did you mean 'hello.v2'?".into()),
        (vec!["nothing.v2"], 2, "the .v2 files there: hello.v2".into()),
        (vec!["run", "hello.v2"], 2, "there is no 'run' command: to run hello.v2, type: v2 hello.v2".into()),
        (vec!["help"], 2, "for help, type: v2 --help".into()),
        (vec!["check", "hello"], 2, "did you mean 'hello.v2'?".into()),
        (vec!["proj"], 2, "'proj' is a folder, not a script\nrun one of its .v2 files, for example: v2 proj/main.v2".into()),
        (vec!["check", "proj"], 2, "'proj' is a folder, not a script\ncheck one of its .v2 files, for example: v2 check proj/main.v2".into()),
        (vec!["build", "proj"], 2, "'proj' is a folder, not a script\nbuild one of its .v2 files, for example: v2 build proj/main.v2".into()),
        (
            vec!["app.js"],
            1,
            "NameError: 'console' is not declared".into(),
        ),
        (
            vec!["app.js"],
            1,
            "note: 'app.js' is a JavaScript file, and V2 runs .v2 scripts: put JavaScript code in a @js { } block in a .v2 file\n".into(),
        ),
    ];
    for (args, code, needle) in cases {
        let (got, stdout, stderr, _home) = run_with_files(&files, &args);
        assert_eq!(got, Some(code), "{args:?}: {stderr}");
        assert!(stdout.is_empty() && stderr.contains(&needle), "{args:?}: stderr {stderr:?} lacks {needle:?}");
    }
    // The first line names the folder it looked in.
    let (_, _, stderr, home) = run_with_files(&files, &["nothing.v2"]);
    let folder = real_path(&home.0);
    assert!(stderr.starts_with(&format!("v2: cannot find 'nothing.v2' in {folder}\n")), "{stderr}");
    // In a folder that is there: the file's own name in it, not the path given once more.
    std::fs::create_dir_all(home.0.join("sub")).unwrap();
    let (_, _, stderr) = run_in_home(&home.0, &["sub/x.v2"], &[]);
    let sub = real_path(&home.0.join("sub"));
    assert!(stderr.starts_with(&format!("v2: cannot find 'x.v2' in {sub}\n")), "{stderr}");
    // A symbolic link to a file that isn't there says so (19.1).
    std::os::unix::fs::symlink("/nonexistent/real.v2", home.0.join("dangling.v2")).unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["dangling.v2"], &[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("\n'dangling.v2' is a link to /nonexistent/real.v2, which isn't there: remove the link (rm dangling.v2), or make /nonexistent/real.v2\n"), "{stderr}");
    // A relative target is from the link's own folder, shown absolute (the second review).
    std::os::unix::fs::symlink("gone.v2", home.0.join("sub").join("rel.v2")).unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["sub/rel.v2"], &[]);
    assert_eq!(code, Some(2), "{stderr}");
    let gone = format!("{sub}/gone.v2");
    assert!(stderr.contains(&format!("\n'rel.v2' is a link to {gone}, which isn't there: remove the link (rm sub/rel.v2), or make {gone}\n")), "{stderr}");
}

#[test]
fn cross_language_mistakes_say_what_to_do() {
    // The hints of INTERNALS 2.4 that only an uncaught error prints, and the messages of 11.7 and
    // 13.3 for what a newcomer tries first.
    needs!("py", "js");
    let cases = [
        ("var.v2", "let n = 10\nlet h = @js { n * 2 }\n", "  hint: 'n' is a V2 variable, and blocks don't see V2 variables: pass it in, @js(n) { ... }\n"),
        ("loop.v2", "for i in 0..2 {\n    print(@py { i * 100 })\n}\n", "  hint: 'i' is a V2 variable, and blocks don't see V2 variables: pass it in, @py(i) { ... }\n"),
        // A block in a closure, its outer scope over: the closure keeps the names in reach (5.6).
        ("closure.v2", "func make() {\n    let n = 5\n    return () => {\n        @py { print(n) }\n    }\n}\nmake()()\n", "  hint: 'n' is a V2 variable, and blocks don't see V2 variables: pass it in, @py(n) { ... }\n"),
        // Round 16: a V2 func, and a name the file imported, each get the way in that fits.
        ("func.v2", "func helper() {\n    return 1\n}\nprint(@py { helper() })\n", "  hint: 'helper' is a V2 function, and blocks don't see V2's names: import it in the block, @import helper from v2, or pass it in, @py(helper) { ... }\n"),
        ("imported.v2", "import { mean } from py.statistics\nprint(@js { mean([1, 2]) })\n", "  hint: 'mean' is a name V2 imported, and blocks don't see V2's names: import it in the block, as its language does, or pass it in, @js(mean) { ... }\n"),
        (
            "nomod.v2",
            "import { thing } from py.no_such_module_xyz\nprint(thing())\n",
            "  hint: if 'no_such_module_xyz' isn't misspelled, install it with pip for the Python that v2 doctor shows; README.md, \"Python and npm packages\", has the steps; or, if it is your own, put no_such_module_xyz.py (or the folder no_such_module_xyz) next to nomod.v2\n",
        ),
        ("nonpm.v2", "import { chunk } from js.no_such_package_xyz\nprint(chunk([1], 1))\n", "  hint: if 'no_such_package_xyz' isn't misspelled, install it with npm install no_such_package_xyz in "),
        ("noexport.v2", "@py tools {\n    def a():\n        return 1\n}\nimport { a } from tools\nprint(a())\n", "ImportError: block 'tools' exports nothing: add @export a inside it\n"),
        ("big.v2", "let b = @js { 2n ** 100n }\nprint(b + 1)\n", "this integer needs more than 64 bits, which V2's int doesn't have: keep the arithmetic in the block\n"),
        // V2's builtin in a block gets the block's language's way; a name the script declared
        // over a builtin (`env`, 11.4) is the script's variable.
        ("builtin.v2", "print(@py { env(\"HOME\") })\n", "  hint: env is V2's function, which blocks don't see: in Python, write os.environ.get(name)\n"),
        ("shadowed.v2", "let env = {a: 1}\nprint(@py { env[\"a\"] })\n", "  hint: 'env' is a V2 variable, and blocks don't see V2 variables: pass it in, @py(env) { ... }\n"),
    ];
    for (name, src, needle) in cases {
        let (code, _, stderr, _home) = run_with_files(&[(name, src)], &[name]);
        assert_eq!(code, Some(1), "{name}: {stderr}");
        assert!(stderr.contains(needle), "{name}: stderr {stderr:?} lacks {needle:?}");
    }
    // A caught error has no hint in its message.
    let src = "let n = 10\ntry {\n    @py { n }\n} catch e {\n    print(e.message)\n}\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("caught.v2", src)], &["caught.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "name 'n' is not defined\n"), "{stderr}");
}

#[test]
fn a_blocks_own_import_of_a_missing_package_is_hinted_as_v2s_import() {
    // INTERNALS 13.5: here, a virtual environment beside the file, which V2 isn't told about.
    needs!("py");
    let home = home_with(&[
        (".venv/pyvenv.cfg", "home = /usr/bin\nversion = 3.14.0\n"),
        ("imports.v2", "import py.no_such_module_xyz as m\nprint(m)\n"),
        ("block.v2", "@py {\n    import no_such_module_xyz\n}\n"),
        ("expression.v2", "print(@py { __import__(\"no_such_module_xyz\").x })\n"),
    ]);
    let venv = real_path(&home.0.join(".venv"));
    for name in ["imports.v2", "block.v2", "expression.v2"] {
        let (code, _, stderr) = run_in_home(&home.0, &[name], &[]);
        let hint = format!(
            "\n  hint: there is a virtual environment in {venv}, which V2 isn't using: name it in a v2.toml next to it, [python] venv = \".venv\"; or if 'no_such_module_xyz' isn't misspelled, install it with pip for the Python that v2 doctor shows; README.md, \"Python and npm packages\", has the steps; or, if it is your own, put no_such_module_xyz.py (or the folder no_such_module_xyz) next to {name}\n"
        );
        assert!(code == Some(1) && stderr.contains("No module named 'no_such_module_xyz'\n") && stderr.contains(&hint), "{name}: {stderr}");
    }
}

#[test]
fn the_builtins_old_names_name_the_new_ones() {
    // 11.4: `v2 check` reports each old name with its new one, as a run does (old_names.v2).
    let src = "let a = json_parse(\"1\")\nlet b = json_stringify(1)\nlet c = to_v2(1)\nlet d = getenv(\"HOME\")\n";
    let (code, stdout, stderr, home) = run_with_files(&[("old.v2", src)], &["check", "old.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check old.v2: 1 file, 4 errors\n"), "{stderr}");
    for want in [
        "old.v2:1:9: NameError: 'json_parse' is not declared — V2 reads JSON with from_json(text) now\n",
        "old.v2:2:9: NameError: 'json_stringify' is not declared — V2 writes JSON with to_json(value) now\n",
        "old.v2:3:9: NameError: 'to_v2' is not declared — V2 makes plain data of a handle with to_data(h) now\n",
        "old.v2:4:9: NameError: 'getenv' is not declared — V2 reads an environment variable with env(name) now\n",
    ] {
        assert!(stderr.contains(want), "stderr {stderr:?} lacks {want:?}");
    }
    // A script that declares `env` itself checks clean.
    std::fs::write(home.0.join("own.v2"), "let env = (a, b, c) => a + b + c\nprint(env(1, 2, 3))\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["check", "own.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "check own.v2: 1 file, 0 errors\n"), "{stderr}");
}

#[test]
fn define_engine_and_engine_available_name_lang_and_has_lang() {
    // 11.6: the old builtins are NameErrors whose message names the new spelling, in `v2 check`
    // and a run; a `lang` statement's key mistakes are SyntaxErrors that `v2 check` reports.
    let src = "define_engine(\"r\", kind: \"run\", command: [\"Rscript\", \"{file}\"])\nprint(engine_available(\"py\"))\n";
    let (code, stdout, stderr, home) = run_with_files(&[("old.v2", src)], &["check", "old.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check old.v2: 1 file, 2 errors\n"), "{stderr}");
    for want in [
        "old.v2:1:1: NameError: 'define_engine' is not declared — V2 declares a language with a lang statement now: lang r { run: \"Rscript {file}\", ext: \"R\" }\n",
        "old.v2:2:7: NameError: 'engine_available' is not declared — V2 checks for a language with has_lang(name) now\n",
    ] {
        assert!(stderr.contains(want), "stderr {stderr:?} lacks {want:?}");
    }
    let (code, _, stderr) = run_in_home(&home.0, &["old.v2"], &[]);
    assert_eq!(code, Some(1));
    assert!(stderr.starts_with("old.v2:1:1: NameError: 'define_engine' is not declared — V2 declares a language with a lang statement now"), "{stderr}");
    std::fs::write(home.0.join("keys.v2"), "lang r {\n    kind: \"run\",\n    command: \"Rscript {file}\"\n}\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["check", "keys.v2"], &[]);
    assert_eq!(code, Some(1));
    assert!(stderr.starts_with("keys.v2:2:5: SyntaxError: unknown key 'kind' in lang r\n"), "{stderr}");
    // `lang` stays a name everywhere else.
    std::fs::write(home.0.join("name.v2"), "let lang = \"py\"\nfunc tag(lang) { return lang + \"!\" }\nlang = tag(lang)\nprint(lang, {lang: 1}.lang)\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["name.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "py! 1\n"), "{stderr}");
}

#[test]
fn a_closed_stdout_or_stderr_stops_the_run_quietly() {
    // INTERNALS 6.5, DOCS 19.1: when stdout's reader goes away (`v2 x.v2 | head`), or stderr's
    // (`v2 x.v2 2>&1 | head`; round 22, L8), the run stops at once with 141 and prints nothing more:
    // V2's own loop, and a block that prints forever, whose stderr text V2 relays.
    let mut programs = vec![
        ("loop.v2", "for i in 0..100000000 {\n    print(i)\n}\n"),
        ("errloop.v2", "for i in 0..100000000 {\n    print(i, stderr: true)\n}\n"),
        // A run engine's block writes V2's stdout itself, so it dies of SIGPIPE, and V2 stops as for
        // its own print (17.3), not with an ExitError (the review of Phase 3); V2 copies its stderr.
        ("shloop.v2", "lang sh { run: [\"sh\", \"{file}\"] }\n@sh {\n    i=0\n    while true; do echo $i; i=$((i+1)); done\n}\nprint(\"not reached\")\n"),
        ("sherrloop.v2", "lang sh { run: [\"sh\", \"{file}\"] }\n@sh {\n    i=0\n    while true; do echo $i >&2; i=$((i+1)); done\n}\nprint(\"not reached\")\n"),
    ];
    if needs("py") {
        programs.push(("pyloop.v2", "@py {\n    i = 0\n    while True:\n        print(i)\n        i += 1\n}\n"));
        programs.push(("pyerrloop.v2", "@py {\n    import sys\n    i = 0\n    while True:\n        print(i, file=sys.stderr)\n        i += 1\n}\n"));
    }
    for (name, src) in programs {
        let home = home_with(&[(name, src)]);
        let mut child = start(v2_command(&home.0).arg(name).current_dir(&home.0));
        let closed: Box<dyn Read> = if name.contains("err") { Box::new(child.stderr.take().unwrap()) } else { Box::new(child.stdout.take().unwrap()) };
        let mut first = String::new();
        std::io::BufRead::read_line(&mut std::io::BufReader::new(closed), &mut first).unwrap();
        assert_eq!(first, "0\n", "{name}");
        // The reader is dropped with the BufReader: the pipe is closed.
        let since = Instant::now();
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(20)).unwrap();
        assert!(out.status.code() == Some(141) && out.stdout.is_empty() && out.stderr.is_empty(), "{name}: {out:?}");
        assert!(since.elapsed() < Duration::from_secs(10), "{name} stopped only after {:?}", since.elapsed());
    }
}

#[test]
fn a_worker_that_gets_no_cpu_isnt_cut_off_after_a_second() {
    // INTERNALS 8.7: on a busy computer a worker that is about to leave may wait for a CPU longer
    // than that second (Node did on CachyOS, which runs it only when a CPU is idle). Here: one CPU, eight
    // busy processes on it, and a thread with 0.2 s of work, in pieces between short sleeps, that
    // Python's main thread waits for. Its name is one that Linux cuts in the middle of a letter.
    needs!("py");
    let home = home_with(&[("a.v2", "@py {\n    import threading, time\n    def work():\n        for i in range(1, 41):\n            while time.thread_time() < i * 0.005: pass\n            time.sleep(0.002)\n        print(\"left\")\n    threading.Thread(target=work, name=\"считалочка\").start()\n}\nprint(\"end\")\n")]);
    // On the first CPU this test may use, in a session of its own: a kernel that shares a CPU out
    // by session gives each one the same.
    let on_one_cpu = |cmd: &mut Command| {
        // SAFETY: only setsid, and the affinity calls on sets of its own, in the new process.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(cmd, || {
                let (mut all, mut one): (libc::cpu_set_t, libc::cpu_set_t) = (std::mem::zeroed(), std::mem::zeroed());
                let size = std::mem::size_of::<libc::cpu_set_t>();
                libc::sched_getaffinity(0, size, &mut all);
                libc::CPU_SET((0..libc::CPU_SETSIZE as usize).find(|&c| libc::CPU_ISSET(c, &all)).unwrap_or(0), &mut one);
                libc::sched_setaffinity(0, size, &one);
                libc::setsid();
                Ok(())
            });
        }
    };
    let busy = || {
        let mut sh = Command::new("sh");
        on_one_cpu(sh.args(["-c", "ulimit -t 20; while :; do :; done"]));
        sh.spawn().unwrap()
    };
    let mut busy: Vec<_> = (0..8).map(|_| busy()).collect();
    let mut cmd = v2_command(&home.0);
    on_one_cpu(cmd.arg("a.v2").current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()));
    let out = cmd.spawn().map(|child| wait_with_timeout(child, Vec::new(), Duration::from_secs(60)));
    for b in &mut busy {
        b.kill().unwrap();
        b.wait().unwrap();
    }
    let out = out.unwrap().unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref(), String::from_utf8_lossy(&out.stderr).as_ref()), (Some(0), "end\nleft\n", ""));
}

#[test]
fn a_worker_the_last_second_stops_gets_a_note() {
    // Round 23, DOCS 8.4, INTERNALS 8.7: what still runs a second after the script ends is
    // stopped, as documented, and a note on stderr says which language and what to do; the exit
    // code stays 0. What ends in time gets none, and nor does a run whose stdout reader went away.
    needs!("py");
    let thread = |secs: &str| format!("@py {{\n    import threading, time\n    threading.Thread(target=lambda: (time.sleep({secs}), print(\"thread done\"))).start()\n}}\nprint(\"body done\")\n");
    let (code, stdout, stderr, _home) = run_with_files(&[("late.v2", &thread("30"))], &["late.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "body done\n"), "{stderr}");
    let py_note = "v2: note: Python was still running 1 s after the script ended (a thread or an exit handler that hadn't ended), and was stopped: join it, or wait for it in an exported function\n";
    assert_eq!(stderr, py_note);
    let (code, stdout, stderr, _home) = run_with_files(&[("soon.v2", &thread("0.2"))], &["soon.v2"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "body done\nthread done\n", ""));
    // The note waits for the end, which a closed stdout makes 141 with nothing more said.
    let home = TempHome::new();
    std::fs::write(home.0.join("late.v2"), thread("30")).unwrap();
    assert_eq!(run_with_a_closed_stream(&home.0, &["late.v2"], true), (Some(141), String::new()));
    needs!("js");
    let timer = |ms: &str| format!("@js {{ setTimeout(() => {{ console.log(\"timer done\") }}, {ms}); 1 }}\nprint(\"body done\")\n");
    let (code, stdout, stderr, _home) = run_with_files(&[("late.v2", &timer("30000"))], &["late.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "body done\n"), "{stderr}");
    let js_note = "v2: note: JavaScript was still running 1 s after the script ended (a timer, a server or a child process), and was stopped: wait for it in an exported async function\n";
    assert_eq!(stderr, js_note);
    let (code, stdout, stderr, _home) = run_with_files(&[("soon.v2", &timer("200"))], &["soon.v2"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "body done\ntimer done\n", ""));
    // Both: in the order the languages started (the review).
    let both = thread("30").replace("print(\"body done\")\n", "") + &timer("30000");
    let (code, stdout, stderr, _home) = run_with_files(&[("both.v2", &both)], &["both.v2"]);
    assert_eq!((code, stdout.as_str(), stderr), (Some(0), "body done\n", format!("{py_note}{js_note}")));
}

#[test]
fn a_utf16_file_says_to_save_it_as_utf8() {
    // Windows PowerShell 5's `>` writes UTF-16 with a byte-order mark (INTERNALS 2.1).
    let home = TempHome::new();
    let mut bytes = vec![0xFF, 0xFE];
    bytes.extend("print(1)\n".encode_utf16().flat_map(u16::to_le_bytes));
    std::fs::write(home.0.join("u16.v2"), bytes).unwrap();
    let out = v2_command(&home.0).arg("u16.v2").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "u16.v2:1:1: SyntaxError: file is not valid UTF-8: it is UTF-16 (what Windows PowerShell's > and Out-File write); save it as UTF-8\n"
    );
    // Without the byte-order mark, and big-endian: the same (some editors save it so).
    for le in [true, false] {
        let bytes: Vec<u8> = "print(1)
".encode_utf16().flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }).collect();
        std::fs::write(home.0.join("u16.v2"), bytes).unwrap();
        let out = v2_command(&home.0).arg("u16.v2").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
        assert!(String::from_utf8_lossy(&out.stderr).starts_with("u16.v2:1:1: SyntaxError: file is not valid UTF-8: it is UTF-16"), "{le}: {}", String::from_utf8_lossy(&out.stderr));
    }
    // A program or an image given to V2 is named a binary file (a NUL byte in its start).
    std::fs::write(home.0.join("app.v2"), b"MZ\x90\x00\x03\x00\xff\xff").unwrap();
    let out = v2_command(&home.0).arg("app.v2").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    // At the first bad byte, after `MZ` (INTERNALS 3.1).
    assert_eq!(String::from_utf8_lossy(&out.stderr), "app.v2:1:3: SyntaxError: file is not valid UTF-8: it looks like a binary file, not a V2 script\n");
}

#[test]
fn a_utf32_file_is_named_utf32() {
    // Round 19: Out-File -Encoding utf32 writes UTF-32, whose little-endian byte-order mark
    // starts with UTF-16's: a script, v2 check, an import and a v2.toml say UTF-32 (INTERNALS
    // 2.1, 18.5).
    let utf32 = |text: &str, le: bool| -> Vec<u8> {
        let mut bytes = if le { vec![0xFF, 0xFE, 0, 0] } else { vec![0, 0, 0xFE, 0xFF] };
        bytes.extend(text.chars().flat_map(|c| if le { (c as u32).to_le_bytes() } else { (c as u32).to_be_bytes() }));
        bytes
    };
    let said = "SyntaxError: file is not valid UTF-8: it is UTF-32 (what Out-File -Encoding utf32 writes); save it as UTF-8\n";
    for le in [true, false] {
        let home = TempHome::new();
        std::fs::write(home.0.join("u32.v2"), utf32("print(\"héllo\")\n", le)).unwrap();
        for args in [&["u32.v2"][..], &["check", "u32.v2"]] {
            let (code, _, stderr) = run_in_home(&home.0, args, &[]);
            assert_eq!(code, Some(1), "{le} {args:?}: {stderr}");
            // At the first bad byte: the mark's 0xFF, or big-endian its 0xFE after two NULs.
            let at = if le { "u32.v2:1:1: " } else { "u32.v2:1:3: " };
            assert!(stderr.starts_with(&format!("{at}{said}")), "{le} {args:?}: {stderr}");
        }
        std::fs::write(home.0.join("main.v2"), "import \"./lib32.v2\" as l\n").unwrap();
        std::fs::write(home.0.join("lib32.v2"), utf32("let x = 1\n", le)).unwrap();
        let (code, _, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
        assert_eq!(code, Some(1), "{le}: {stderr}");
        assert!(stderr.contains(said), "{le}: {stderr}");
        std::fs::write(home.0.join("v2.toml"), utf32("[python]\n", le)).unwrap();
        std::fs::write(home.0.join("ok.v2"), "print(1)\n").unwrap();
        let (code, _, stderr) = run_in_home(&home.0, &["ok.v2"], &[]);
        assert_eq!(code, Some(2), "{le}: {stderr}");
        assert!(stderr.contains("v2.toml: config error: the file is not valid UTF-8: it is UTF-32 (what Out-File -Encoding utf32 writes); save it as UTF-8"), "{le}: {stderr}");
    }
}

#[test]
fn a_url_in_a_string_gets_no_comment_hint() {
    // The `//` hint is for a comment that hid a bracket's close, not for one inside a string.
    let (code, _, stderr, _home) = run_with_files(&[("u.v2", "let u = print(\"http://x.com\"
")], &["u.v2"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("is never closed") && !stderr.contains("starts a comment"), "{stderr}");
}

#[test]
fn an_npm_tool_not_on_path_says_to_run_it_with_npx() {
    // prettier installed for the project lives in node_modules/.bin, which PATH doesn't name.
    let tool = "node_modules/.bin/v2-test-tool";
    let (code, _, stderr, _home) = run_with_files(&[(tool, ""), ("t.v2", "exec([\"v2-test-tool\", \".\"])
")], &["t.v2"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("hint: v2-test-tool is in node_modules/.bin, where npm puts a package's programs: run it with npx, as in exec([\"npx\", \"v2-test-tool\", …])"), "{stderr}");
}

#[test]
fn a_script_named_like_a_command_runs_by_its_path() {
    // DOCS 15: only the exact first word is a command, and what follows the script is its own.
    let (code, stdout, stderr, _home) = run_with_files(&[("doctor", "print(args())
")], &["./doctor", "check", "--help"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "[\"check\", \"--help\"]
"), "{stderr}");
}

#[test]
fn invalid_utf8_is_a_syntax_error_at_its_line() {
    // LF, CRLF and lone-CR line endings all count lines the same way (INTERNALS 3.1).
    for bytes in [
        &b"print(1)\nprint(\"\xff\")\n"[..],
        &b"print(1)\r\nprint(\"\xff\")\r\n"[..],
        &b"print(1)\rprint(2)\r\xff\r"[..],
    ] {
        let home = TempHome::new();
        std::fs::write(home.0.join("bad.v2"), bytes).unwrap();
        let got = run_in_home(&home.0, &["bad.v2"], &[("LC_ALL", "C.UTF-8".as_ref())]);
        // The bad byte's line and column: `print("` holds 7 characters.
        let (line, col) = if bytes.contains(&b'\n') { (2, 8) } else { (3, 1) };
        assert_eq!(got, (Some(1), String::new(), format!("bad.v2:{line}:{col}: SyntaxError: {OLDER}\n")));
    }
}

#[test]
fn iconvs_line_takes_its_code_page_from_the_locale() {
    // INTERNALS 3.1 (round 20): from cp1252, iconv garbled a Turkish file without an error. The
    // line V2 gives, followed, makes a file that prints the text as it was written.
    let home = TempHome::new();
    // print("Iğdır şehri") in cp1254. LC_ALL empty counts as unset: LC_CTYPE comes next.
    std::fs::write(home.0.join("old.v2"), b"print(\"I\xf0d\xfdr \xfeehri\")\n").unwrap();
    let out = v2_command(&home.0).env("LC_ALL", "").env("LC_CTYPE", "tr_TR.UTF-8").env("LANG", "C").arg("old.v2").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "old.v2:1:9: SyntaxError: file is not valid UTF-8: it may be in an older encoding, such as Windows-1254: save it as UTF-8, as in iconv -f cp1254 -t utf-8 old.v2 > new.v2, then check the text\n"
    );
    let iconv = Command::new("iconv").args(["-f", "cp1254", "-t", "utf-8", "old.v2"]).current_dir(&home.0).output();
    let Some(iconv) = iconv.ok().filter(|o| o.status.success()) else {
        return; // no iconv with cp1254 here
    };
    std::fs::write(home.0.join("new.v2"), iconv.stdout).unwrap();
    let out = v2_command(&home.0).arg("new.v2").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "Iğdır şehri\n", "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_v2_tomls_iconv_line_names_the_file_it_is_about() {
    // INTERNALS 18.5 (round 20): v2.toml is found from the script's folder up (18.1), so from
    // another folder iconv's line names it by its path. Followed there, it converts that file
    // and leaves the folder's own v2.toml as it was.
    let home = TempHome::new();
    for d in ["proj/sub", "other"] {
        std::fs::create_dir_all(home.0.join(d)).unwrap();
    }
    // "# Çağrı" in cp1254; other/ has a v2.toml of its own, in UTF-8.
    std::fs::write(home.0.join("proj/v2.toml"), b"# \xc7a\xf0r\xfd\n").unwrap();
    std::fs::write(home.0.join("proj/a.v2"), "print(\"ok\")\n").unwrap();
    let mine = "# Çağrı'nın projesi\n";
    std::fs::write(home.0.join("other/v2.toml"), mine).unwrap();
    let run = |cwd: &str, file: &str| finish(v2_command(&home.0).env("LC_ALL", "tr_TR.UTF-8").arg(file).current_dir(home.0.join(cwd)));
    let proj = std::fs::canonicalize(home.0.join("proj")).unwrap();
    let (file, new) = (proj.join("v2.toml").display().to_string(), proj.join("new.toml").display().to_string());
    let says = |files: &str| (Some(2), String::new(), format!("{file}: config error: the file is not valid UTF-8: it may be in an older encoding, such as Windows-1254: save it as UTF-8, as in iconv -f cp1254 -t utf-8 {files}, then check the text\n"));
    assert_eq!(run("proj", "a.v2"), says("v2.toml > new.toml && mv new.toml v2.toml"));
    let line = format!("{file} > {new} && mv {new} {file}");
    assert_eq!(run("other", "../proj/a.v2"), says(&line));
    assert_eq!(run("proj/sub", "../a.v2"), says(&line));
    let iconv = Command::new("sh").arg("-c").arg(format!("iconv -f cp1254 -t utf-8 {line}")).current_dir(home.0.join("other")).output().unwrap();
    if !iconv.status.success() {
        return; // no iconv with cp1254 here
    }
    assert_eq!(std::fs::read_to_string(home.0.join("other/v2.toml")).unwrap(), mine);
    assert_eq!(std::fs::read_to_string(proj.join("v2.toml")).unwrap(), "# Çağrı\n");
    assert_eq!(run("other", "../proj/a.v2"), (Some(0), "ok\n".to_string(), String::new()));
}

#[test]
fn a_pasted_path_keeps_what_sh_expands_in_double_quotes() {
    // INTERNALS 19.1 (round 20): sh expands $, ` and \ in double quotes, so iconv's line for a
    // project in the folder a$b converted /…/a/v2.toml. In single quotes it converts that file.
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("other")).unwrap();
    let iconv = Command::new("iconv").args(["-f", "cp1254", "-t", "utf-8", "/dev/null"]).output();
    let has_iconv = iconv.is_ok_and(|o| o.status.success());
    for name in ["a$b", "x`y", "b\\c"] {
        std::fs::create_dir_all(home.0.join(name)).unwrap();
        let proj = std::fs::canonicalize(home.0.join(name)).unwrap();
        std::fs::write(proj.join("v2.toml"), b"# \xc7a\xf0r\xfd\n").unwrap();
        std::fs::write(proj.join("a.v2"), "print(\"ok\")\n").unwrap();
        let script = format!("../{name}/a.v2");
        let run = || v2_command(&home.0).env("LC_ALL", "tr_TR.UTF-8").arg(&script).current_dir(home.0.join("other")).stdin(Stdio::null()).output().unwrap();
        let quoted = |file: &str| format!("'{}'", proj.join(file).display());
        let (file, new) = (quoted("v2.toml"), quoted("new.toml"));
        let line = format!("iconv -f cp1254 -t utf-8 {file} > {new} && mv {new} {file}");
        let err = String::from_utf8_lossy(&run().stderr).into_owned();
        assert!(err.ends_with(&format!(": save it as UTF-8, as in {line}, then check the text\n")), "{name}: {err}");
        if !has_iconv {
            continue; // no iconv with cp1254 here
        }
        let followed = Command::new("sh").arg("-c").arg(&line).current_dir(home.0.join("other")).output().unwrap();
        assert!(followed.status.success(), "{name}: {}", String::from_utf8_lossy(&followed.stderr));
        assert_eq!(std::fs::read_to_string(proj.join("v2.toml")).unwrap(), "# Çağrı\n", "{name}");
        let out = run();
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), "ok\n".to_string()), "{name}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// Makes a file one the system runs.
fn executable(path: impl AsRef<Path>) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Where `needle` is in `hay`.
fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// A path as V2 shows a real one: its links followed.
fn real_path(p: &Path) -> String {
    std::fs::canonicalize(p).unwrap().to_string_lossy().into_owned()
}

/// Run generated source in a fresh temp home; returns (exit code, stdout, stderr).
fn run_generated(name: &str, src: &str) -> (Option<i32>, String, String) {
    let (code, stdout, stderr, _home) = run_with_files(&[(name, src)], &[name]);
    (code, stdout, stderr)
}

/// Write `files` (path, text) under a fresh temp home and run `v2 ARGS` in `cwd` (relative
/// to the home); returns (exit code, stdout, stderr).
fn run_in_project(files: &[(&str, &str)], cwd: &str, args: &[&str]) -> (Option<i32>, String, String) {
    let home = TempHome::new();
    write_files(&home.0, files);
    let dir = home.0.join(cwd);
    std::fs::create_dir_all(&dir).unwrap();
    finish(v2_command(&home.0).args(args).current_dir(&dir))
}

#[test]
fn check_reports_every_file_and_exits_1_on_errors() {
    // INTERNALS 19.3: the entry and every file it imports; diagnostics on stderr in file and
    // source order, import problems with their run-time text, the summary on stdout.
    let files = [
        ("v2.toml", "[lang.py]\ncall_timeout = 5\n"),
        ("app/main.v2", "import \"./lib/util.v2\" as util\nimport \"./lib/missing.v2\" as m\nlet a = 1\nlet a = 2\n"),
        ("app/lib/util.v2", "import \"../main.v2\" as main\nbreak\n"),
    ];
    let (code, stdout, stderr) = run_in_project(&files, ".", &["check", "app/main.v2"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert_eq!(stdout, "check app/main.v2: 2 files, 4 errors\n");
    let order = [
        "app/main.v2:2:1: ImportError: cannot find module './lib/missing.v2' (looked for app/lib/missing.v2)",
        "app/main.v2:4:5: SyntaxError: 'a' is already declared in this block",
        "app/lib/util.v2:1:1: ImportError: circular import: app/main.v2 -> app/lib/util.v2 -> app/main.v2",
        "app/lib/util.v2:2:1: SyntaxError: break outside a loop",
    ];
    in_order(&stderr, &order);
    // A clean file: exit 0; check runs nothing.
    let clean = [("main.v2", "print(\"must not print\")\nimport \"./util.v2\" as u\n"), ("util.v2", "func f() { }\n")];
    let (code, stdout, stderr) = run_in_project(&clean, ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "check main.v2: 2 files, 0 errors\n", ""));
    // A file whose parse stops at a syntax error: the summary says the rest wasn't checked.
    let broken = [("main.v2", "let x = (1\nlet y = ]\n")];
    let (code, stdout, stderr) = run_in_project(&broken, ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 1 file, 1 error (a file with a syntax error shows only that error: fix it, then check again)\n"), "{stderr}");
    // A bad v2.toml is a configuration error for check too (exit 2, nothing checked).
    let files = [("v2.toml", "[lang.py]\nprogam = \"x\"\n"), ("main.v2", "let x = 1\n")];
    let (code, stdout, stderr) = run_in_project(&files, ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
    assert!(stderr.contains("v2.toml: config error: unknown key [lang.py] progam (did you mean 'program'?)"), "{stderr}");
}

#[test]
fn a_project_in_a_folder_with_a_space_and_non_ascii_runs() {
    // INTERNALS 22.6: a path with a space and a non-ASCII character.
    let files = [
        ("v2 tést/v2.toml", "# project root\n"),
        ("v2 tést/main.v2", "import \"./lib.v2\" as lib\nprint(lib.greet())\n"),
        ("v2 tést/lib.v2", "func greet() { return \"hi\" }\n"),
    ];
    for (cwd, args, out) in [
        ("v2 tést", &["main.v2"][..], "hi\n"),
        ("", &["v2 tést/main.v2"][..], "hi\n"),
        ("", &["check", "v2 tést/main.v2"][..], "check v2 tést/main.v2: 2 files, 0 errors\n"),
    ] {
        let (code, stdout, stderr) = run_in_project(&files, cwd, args);
        assert_eq!((code, stdout.as_str()), (Some(0), out), "{cwd:?} {args:?}: {stderr}");
    }
}

#[test]
fn a_script_outside_the_project_uses_its_own_folders_config() {
    // INTERNALS 18.1: the root search starts at the script's folder, made absolute with `..`
    // applied, so `v2 ../other/main.v2` run inside a project never reads that project's v2.toml.
    let files = [
        ("proj/v2.toml", "[lang.py]\nstartup_timeout = \"x\"\n"),
        ("proj/sub/keep.txt", ""),
        ("other/main.v2", "print(\"ran\")\n"),
    ];
    for (cwd, args) in [
        ("proj", &["../other/main.v2"][..]),
        ("proj/sub", &["../../other/main.v2"][..]),
        ("proj", &["check", "../other/main.v2"][..]),
    ] {
        let (code, stdout, stderr) = run_in_project(&files, cwd, args);
        assert_eq!(code, Some(0), "{cwd} {args:?}: {stderr}");
        assert!(stdout == "ran\n" || stdout.starts_with("check "), "{cwd} {args:?}: {stdout}");
    }
}

#[test]
fn a_config_error_exits_2_before_anything_runs() {
    // INTERNALS 18.5 and R48: a syntax error and an unknown key name the file (every message:
    // src/config's tests); nothing of the script runs. The v2.toml is found from the script's
    // folder upward (18.1).
    for (toml, needle) in [
        ("[lang.py\n", "v2.toml:1:"),
        ("[lang.py]\nprogam = \"x\"\n", "v2.toml: config error: unknown key [lang.py] progam (did you mean 'program'?)"),
        ("[lang.py]\n\"a\\u001b[2Jb\" = 1\n", "v2.toml: config error: unknown key [lang.py] a\\u{1b}[2Jb\n"),
    ] {
        let files = [("v2.toml", toml), ("app/main.v2", "print(\"ran\")\n")];
        let (code, stdout, stderr) = run_in_project(&files, ".", &["app/main.v2"]);
        assert_eq!(code, Some(2), "{stderr}");
        assert!(stdout.is_empty(), "nothing runs: {stdout}");
        assert!(stderr.contains(needle), "{stderr}");
    }
    // V2_LANG_TS names the variable to use instead.
    let (code, stdout, stderr, _) = run_with_files_env(&[("main.v2", "print(1)\n")], &["main.v2"], &[("V2_LANG_TS", "x")]);
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
    assert_eq!(stderr, "config error: V2_LANG_TS: ts runs on the js language; set V2_LANG_JS\n");
    // A V2_ENGINE_<TAG> left set (its name before 11.6) names the new one, for a run and doctor.
    for args in [&["main.v2"][..], &["doctor"][..]] {
        let (code, stdout, stderr, _) = run_with_files_env(&[("main.v2", "print(1)\n")], args, &[("V2_ENGINE_PY", "/usr/bin/python3")]);
        assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(2), "", "config error: V2_ENGINE_PY is V2_LANG_PY now: rename the variable\n"), "{args:?}");
    }
    // A variable for a tag nobody declares is ignored.
    let (code, stdout, stderr, _) = run_with_files_env(&[("main.v2", "print(1)\n")], &["main.v2"], &[("V2_LANG_LUA", "x")]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "1\n", ""));
}

#[test]
fn a_long_import_chain_is_a_recursion_error_not_a_crash() {
    // An import is a call for the depth limit and the stack guard (INTERNALS 5.8, 5.9); the
    // startup parse and `v2 check` walk the chain without recursing on the host stack.
    let mut files: Vec<(String, String)> = (0..12_000).map(|i| (format!("m{i}.v2"), format!("import \"./m{}.v2\" as n\n", i + 1))).collect();
    files.push(("m12000.v2".into(), "let done = 1\n".into()));
    files.push(("main.v2".into(), "try { import \"./m0.v2\" as m } catch e { print(e.type, e.message) }\n".into()));
    let refs: Vec<(&str, &str)> = files.iter().map(|(a, b)| (a.as_str(), b.as_str())).collect();
    let (code, stdout, stderr) = run_in_project(&refs, ".", &["main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "RecursionError maximum call depth (10000) exceeded\n"), "{stderr}");
    let (code, stdout, stderr) = run_in_project(&refs, ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "check main.v2: 12002 files, 0 errors\n"), "{stderr}");
}

#[test]
fn import_messages_show_paths_per_2_1() {
    let main = "func show(f) { try { f() } catch e { print(e.message) } }\n\
                show(() => { import \"./lib/../lib/nope.v2\" as a })\n\
                show(() => { import \"./dir\" as b })\n";
    let stdout = ok(run_in_project(&[("main.v2", main), ("lib/x.v2", ""), ("dir/keep.v2", "")], ".", &["main.v2"])).0;
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "cannot find module './lib/../lib/nope.v2' (looked for lib/nope.v2)");
    // A folder: one of its .v2 files is what to write (6.4).
    assert_eq!(lines[1], "cannot import './dir': it is a folder, and import loads a .v2 file, as in import \"./dir/keep.v2\" as keep");
    // A missing file outside the cwd shows its absolute path.
    let (_, stdout, _) = run_in_project(&[("app/main.v2", "try { import \"../../gone.v2\" as g } catch e { print(e.message) }\n")], "app", &["main.v2"]);
    let shown = stdout.trim_end().rsplit("(looked for ").next().unwrap().trim_end_matches(')');
    assert!(std::path::Path::new(shown).is_absolute() && !shown.contains(".."), "{stdout}");
}

#[test]
fn a_file_name_in_another_unicode_form_says_so() {
    // INTERNALS 19.1, 6.4, 5.10 (round 20): a file named as macOS writes names (decomposed, `o`
    // plus U+0308 for `ö`), asked for as a keyboard types it. macOS's file system finds one by the
    // other, so there they simply work.
    let (typed, nfd, csv) = ("gr\u{f6}\u{df}e.v2", "gro\u{308}\u{df}e.v2", "daten_u\u{308}.csv");
    let note = |n: &str| format!("there is a '{n}' whose name looks the same but is written in decomposed Unicode (letters plus combining accents, as macOS writes names): rename it");
    let files = [(nfd, "print(\"ran\")\n"), (csv, "a,b\n"), ("imp.v2", "import \"./gr\u{f6}\u{df}e.v2\" as g\n"), ("read.v2", "print(read_file(\"daten_\u{fc}.csv\"))\n")];
    let (code, _, stderr, home) = run_with_files(&files, &[typed]);
    assert_eq!(code, Some(2));
    assert!(stderr.ends_with(&format!("\n{}\n", note(nfd))), "{stderr}");
    for args in [&["imp.v2"][..], &["check", "imp.v2"]] {
        let (code, _, stderr) = run_in_home(&home.0, args, &[]);
        assert_eq!(code, Some(1));
        assert!(stderr.contains(&format!("ImportError: cannot find module './{typed}'")) && stderr.contains(&format!("\n  hint: {}\n", note(nfd))), "{stderr}");
    }
    let (code, _, stderr) = run_in_home(&home.0, &["read.v2"], &[]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains(&format!("\n  hint: {}\n", note(csv))), "{stderr}");
    // Renamed, as the hint says, the names are found.
    std::fs::rename(home.0.join(nfd), home.0.join(typed)).unwrap();
    std::fs::rename(home.0.join(csv), home.0.join("daten_\u{fc}.csv")).unwrap();
    assert_eq!(run_in_home(&home.0, &[typed], &[]).1, "ran\n");
    assert_eq!(run_in_home(&home.0, &["imp.v2"], &[]).1, "ran\n");
    assert_eq!(run_in_home(&home.0, &["read.v2"], &[]).1, "a,b\n\n");
}

#[test]
fn a_missing_module_names_the_file_it_probably_meant() {
    // INTERNALS 6.4 (round 20): a .v2 file of the import's folder within 5.9's did-you-mean
    // distance (accents and case too), as the path written with its name.
    let main = "func show(f) { try { f() } catch e { print(e.message) } }\n\
                show(() => { import \"./lib/utl.v2\" as a })\n\
                show(() => { import \"./lib/buyut.v2\" as b })\n\
                import \"./lib/Util.v2\" as u\n\
                print(u.x)\n\
                func lower() {\n    import \"./lib/util.v2\" as c\n    print(c.x)\n}\n\
                show(lower)\n";
    let files = [("main.v2", main), ("lib/Util.v2", "let x = 1\n"), ("lib/b\u{fc}y\u{fc}t.v2", "")];
    let (code, stdout, stderr, home) = run_with_files(&files, &["main.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let case = "cannot find module './lib/util.v2' (looked for lib/util.v2) — did you mean './lib/Util.v2'? (Linux matches the case of file names)\n";
    assert_eq!(
        stdout,
        format!("cannot find module './lib/utl.v2' (looked for lib/utl.v2) — did you mean './lib/Util.v2'?\ncannot find module './lib/buyut.v2' (looked for lib/buyut.v2) — did you mean './lib/b\u{fc}y\u{fc}t.v2'?\n1\n{case}")
    );
    std::fs::write(home.0.join("typo.v2"), "import \"./lib/utl.v2\" as a\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["check", "typo.v2"], &[]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("ImportError: cannot find module './lib/utl.v2' (looked for lib/utl.v2) — did you mean './lib/Util.v2'?\n"), "{stderr}");
    // A separator at the path's end (round 20, fourth pass): the file, not './lib/Util/.v2' or
    // './lib/utl.v2/Util.v2'.
    let slash = "func show(f) { try { f() } catch e { print(e.message) } }\n\
                 show(() => { import \"./lib/Util/\" as a })\n\
                 show(() => { import \"./lib/utl.v2/\" as b })\n\
                 show(() => { import \"./lib/Util.v2/\" as c })\n";
    std::fs::write(home.0.join("slash.v2"), slash).unwrap();
    let stdout = ok(run_in_home(&home.0, &["slash.v2"], &[])).0;
    // The last is the right file with a separator after it, which the OS doesn't find (the fifth
    // look at round 20).
    assert_eq!(
        stdout,
        "cannot find module './lib/Util/' (looked for lib/Util) — did you mean './lib/Util.v2'?\n\
         cannot find module './lib/utl.v2/' (looked for lib/utl.v2) — did you mean './lib/Util.v2'?\n\
         cannot find module './lib/Util.v2/' (looked for lib/Util.v2) — did you mean './lib/Util.v2'?\n"
    );
}

#[test]
fn a_folder_in_another_unicode_form_says_so() {
    // INTERNALS 6.4, 5.10 (round 20's review): a folder on the way named as macOS writes names
    // (decomposed), and `import "./büyüt"` for a Mac's `büyüt.v2`, get the note: not nothing, nor
    // a make_dir hint that would make a second folder that looks the same. macOS finds them.
    let (folder, folder_nfd) = ("gr\u{f6}\u{df}e", "gro\u{308}\u{df}e");
    let (file, file_nfd) = ("b\u{fc}y\u{fc}t", "bu\u{308}yu\u{308}t");
    let (data, data_nfd) = ("\u{f6}rdner", "o\u{308}rdner");
    let note = |n: &str| format!("there is a '{n}' whose name looks the same but is written in decomposed Unicode (letters plus combining accents, as macOS writes names): rename it");
    let main = format!(
        "func show(f) {{ try {{ f()\n print(\"ok\") }} catch e {{ print(e.message, \"|\", e.hint) }} }}\n\
         show(() => {{ import \"./{folder}/u.v2\" as u }})\n\
         show(() => {{ import \"./{file}\" as b }})\n\
         show(() => read_file(\"{data}/a.txt\"))\n\
         show(() => write_file(\"{data}/new.txt\", \"x\"))\n"
    );
    let (u, b, a) = (format!("{folder_nfd}/u.v2"), format!("{file_nfd}.v2"), format!("{data_nfd}/a.txt"));
    let files = [("main.v2", main.as_str()), (u.as_str(), "let x = 1\n"), (b.as_str(), "let y = 2\n"), (a.as_str(), "a\n")];
    let (code, stdout, stderr, home) = run_with_files(&files, &["main.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    // Without its .v2, with the import that works once renamed (round 20, third pass).
    let with_v2 = format!("{}, and import './{file}.v2'", note(&b));
    assert_eq!(
        stdout,
        format!(
            "cannot find module './{folder}/u.v2' (looked for {folder}/u.v2) | {}\ncannot find module './{file}' (looked for {file}) | {with_v2}\ncannot read '{data}/a.txt': there is no folder '{data}' | {}\ncannot write '{data}/new.txt': there is no folder '{data}' | {}\n",
            note(folder_nfd),
            note(data_nfd),
            note(data_nfd)
        )
    );
    // With a separator at its end (fourth pass): the same import, not './büyüt/.v2'.
    let slash = format!("func show(f) {{ try {{ f() }} catch e {{ print(e.message, \"|\", e.hint) }} }}\nshow(() => {{ import \"./{file}/\" as b }})\n");
    std::fs::write(home.0.join("slash.v2"), slash).unwrap();
    let stdout = ok(run_in_home(&home.0, &["slash.v2"], &[])).0;
    assert_eq!(stdout, format!("cannot find module './{file}/' (looked for {file}) | {with_v2}\n"));
    // Renamed as the notes say: found, and `./büyüt` gets the .v2 it lacks (6.4); the import the
    // note names works (fixed.v2).
    std::fs::rename(home.0.join(folder_nfd), home.0.join(folder)).unwrap();
    std::fs::rename(home.0.join(&b), home.0.join(format!("{file}.v2"))).unwrap();
    std::fs::rename(home.0.join(data_nfd), home.0.join(data)).unwrap();
    let stdout = ok(run_in_home(&home.0, &["main.v2"], &[])).0;
    assert_eq!(stdout, format!("ok\ncannot find module './{file}' (looked for {file}) — did you mean './{file}.v2'? | null\nok\nok\n"));
    let stdout = ok(run_in_home(&home.0, &["slash.v2"], &[])).0;
    assert_eq!(stdout, format!("cannot find module './{file}/' (looked for {file}) — did you mean './{file}.v2'? | null\n"));
    std::fs::write(home.0.join("fixed.v2"), format!("import \"./{file}.v2\" as b\nprint(b.y)\n")).unwrap();
    assert_eq!(run_in_home(&home.0, &["fixed.v2"], &[]).1, "2\n");
    // Written decomposed for a composed `naïve.v2`: the import, with the name composed.
    std::fs::write(home.0.join("na\u{ef}ve.v2"), "let z = 3\n").unwrap();
    std::fs::write(home.0.join("typed.v2"), "import \"./nai\u{308}ve\" as n\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["typed.v2"], &[]);
    assert_eq!(code, Some(1));
    let hint = "there is a 'na\u{ef}ve.v2' whose name looks the same, but the name given is written in decomposed Unicode (letters plus combining accents, as macOS writes names): type it again, and import './na\u{ef}ve.v2'";
    assert!(stderr.contains(&format!("\n  hint: {hint}\n")), "{stderr}");
    std::fs::write(home.0.join("typed.v2"), "import \"./na\u{ef}ve.v2\" as n\nprint(n.z)\n").unwrap();
    assert_eq!(run_in_home(&home.0, &["typed.v2"], &[]).1, "3\n");
}

#[test]
fn a_module_whose_v2_differs_in_case_is_named() {
    // INTERNALS 6.4 (round 20's review): `./lib/Util.V2` for lib/Util.v2, whose names without
    // `.v2` are the same, so 5.9's did-you-mean, which leaves out the name itself, can't name it.
    let files = [("main.v2", "import \"./lib/Util.V2\" as u\nprint(u.x)\n"), ("lib/Util.v2", "let x = 1\n")];
    let (code, _, stderr, _home) = run_with_files(&files, &["main.v2"]);
    assert_eq!(code, Some(1));
    assert!(stderr.contains("ImportError: cannot find module './lib/Util.V2' (looked for lib/Util.V2) — did you mean './lib/Util.v2'? (Linux matches the case of file names)\n"), "{stderr}");
}

#[test]
fn exec_runs_a_program_without_a_shell() {
    // DOCS 3.11, INTERNALS 5.10: the arguments arrive exactly as given; the code, stdout and
    // stderr come back; `input` is piped and then closed; a non-zero code is not an error. The
    // program is v2 itself.
    let child = "print(to_json(args()))\nprint(\"to err\", stderr: true)\nlet line = input()\nwhile line != null {\n    print(\"got \" + line)\n    line = input()\n}\nexit(len(args()))\n";
    let main = r#"let v2 = args()[0]
let r = exec([v2, "child.v2", "a b", "", "c\"d", "%PATH%", "$HOME"])
print(r.code, to_json(r.stdout), to_json(r.stderr), r.keys())
r = exec([v2, "child.v2"], input: "one\r\ntwo")
print(r.code, to_json(r.stdout))
print(exec([v2, "child.v2"], input: b"three\n").stdout.trim())
print(exec([v2, "child.v2"], input: "").stdout.trim())
func show(f) {
    try {
        print(f())
    } catch e {
        print(e.type + ": " + e.message.split("': ")[0])
    }
}
show(() => exec([]))
show(() => exec("git  status --short"))
// A program's path stays one item, even with a space in it.
try { exec(v2) } catch e { print(e.message.ends_with("as in exec([" + to_json(v2) + "]): exec runs a program, without a shell")) }
show(() => exec([v2, 1]))
show(() => exec([v2], input: 5))
try { exec(["v2_no_such_program_here"]) } catch e { print(e.type + ": " + e.message) }
show(() => exec(["./no_such_dir/prog"]))
// A name with a separator is started as a path, so the reason is the OS's (7.5).
try { exec(["./no_such_dir/prog"]) } catch e { print(e.message.ends_with("not found on PATH"), len(e.message) > 45) }
"#;
    let (code, stdout, stderr, _home) = run_with_files(&[("child.v2", child), ("main.v2", main)], &["main.v2", BIN]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(
        stdout,
        concat!(
            r#"5 "[\"a b\",\"\",\"c\\\"d\",\"%PATH%\",\"$HOME\"]\n" "to err\n" ["code", "stdout", "stderr"]"#,
            "\n",
            r#"0 "[]\ngot one\ngot two\n""#,
            "\n",
            "[]\ngot three\n",
            "[]\n",
            "ValueError: exec() argument 'argv' must not be empty\n",
            "TypeError: exec() argument 'argv' must be a list, got str — as in exec([\"git\", \"status\", \"--short\"]): exec runs a program, without a shell\n",
            "true\n",
            "TypeError: exec() argument 'argv' must hold only str, got int at [1]\n",
            "TypeError: exec() argument 'input' must be a str, bytes or null, got int\n",
            "IOError: exec: cannot start 'v2_no_such_program_here': not found on PATH\n",
            "IOError: exec: cannot start './no_such_dir/prog\n",
            "false true\n",
        )
    );
}

/// Compiled code tells which of a function's parameters a call left out by their numbers: past 255 too.
#[test]
fn a_function_with_more_than_256_parameters_gets_their_defaults() {
    let more: Vec<String> = (1..300).map(|i| if i == 256 { "p256 = [7]".to_string() } else { format!("p{i} = {i}") }).collect();
    let src = format!("func f(a, {}) {{ return [a, p255, p256, p257, p299] }}\nfor i in 0..300 {{ f(i) }}\nprint(f(0), f(0, 2), f(0, p256: 1))\n", more.join(", "));
    let out = "[0, 255, [7], 257, 299] [0, 255, [7], 257, 299] [0, 255, 1, 257, 299]\n";
    assert_eq!(run_generated("many.v2", &src), (Some(0), out.to_string(), String::new()));
}

#[test]
fn exec_gives_the_program_its_name_as_written() {
    // INTERNALS 7.5 (round 20): it runs by its absolute path, but its argv[0] is the name as
    // written, as a shell passes it, so its messages start `ls:`, not `/usr/bin/ls:`.
    let src = "print(exec([\"sh\", \"-c\", \"echo $0\"]).stdout.trim())\nprint(exec([\"ls\", \"/no/such/v2-dir\"]).stderr.starts_with(\"ls: \"))\n";
    let stdout = ok(run_generated("argv0.v2", src)).0;
    assert_eq!(stdout, "sh\ntrue\n");
}

#[test]
fn file_functions_and_exec_use_the_working_directory() {
    // DOCS 3.11, INTERNALS 5.10: relative paths in the file functions and exec's argv[0] are
    // relative to the cwd, not to the script; the program runs in V2's cwd and environment, and
    // with no `input` its stdin is empty even when V2's own stdin has data, which stays V2's.
    let home = TempHome::new();
    let main = r#"print(exists("data.txt"), read_file("data.txt").trim())
print("data.txt" in list_dir("."), "main.v2" in list_dir("."))
make_dir("made/deep")
write_file("made/deep/f.txt", "a")
write_file("made/deep/f.txt", "b", append: true)
print(read_file("made/deep/f.txt"), exists(script_dir() + "/made"))
remove_file("made/deep/f.txt")
print(list_dir("made/deep"))
let r = exec(["./prog", "child.v2"])
print(r.code, r.stdout.trim())
print(input())
"#;
    let files = [
        ("proj/sub/main.v2", main),
        ("proj/sub/data.txt", "script copy\n"),
        ("work/data.txt", "cwd copy\n"),
        ("work/child.v2", "print(read_file(\"data.txt\").trim(), env(\"V2_TEST_MARK\"), input())\n"),
    ];
    write_files(&home.0, &files);
    let work = home.0.join("work");
    write_program(&work.join("prog"), &std::fs::read(BIN).unwrap());
    let mut cmd = v2_command(&home.0);
    cmd.arg(home.0.join("proj/sub/main.v2")).current_dir(&work).env("V2_TEST_MARK", "mark");
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = wait_with_timeout(cmd.spawn().expect("start v2"), b"secret\n".to_vec(), Duration::from_secs(60)).unwrap();
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(stdout, "true cwd copy\ntrue false\nab false\n[]\n0 cwd copy mark null\nsecret\n");
}

#[test]
fn print_to_stderr_flushes_stdout_first() {
    // INTERNALS 5.10: `print(stderr: true)` flushes `Out` and then writes stderr, so on one pipe
    // the lines keep program order; a failed write to stderr is an IOError at the print (ch. 21
    // Host), but for a closed pipe, which stops the run quietly with 141, as on stdout (6.5;
    // round 22, L8).
    let home = home_with(&[("order.v2", "print(\"a\")\nprint(\"b\", stderr: true)\nprint(\"c\")\nprint(\"d\", \"e\", sep: \"-\", end: \"!\\n\", stderr: true)\n")]);
    let (mut reader, writer) = std::io::pipe().expect("a pipe");
    let mut cmd = v2_command(&home.0);
    cmd.arg("order.v2").current_dir(&home.0).stdin(Stdio::null()).stdout(writer.try_clone().unwrap()).stderr(writer);
    let child = cmd.spawn().expect("start v2");
    drop(cmd);
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text, "a\nb\nc\nd-e!\n");
    std::fs::write(home.0.join("closed.v2"), "try {\n    print(\"x\", stderr: true)\n} catch e {\n    print(e.type, e.message.split(\":\")[0], e.line)\n}\n").unwrap();
    let (code, stdout) = run_with_a_closed_stream(&home.0, &["closed.v2"], false);
    assert_eq!((code, stdout.as_str()), (Some(141), ""));
    let stderr = failing_stdout();
    let child = v2_command(&home.0).arg("closed.v2").current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(stderr).spawn().expect("start v2");
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref()), (Some(0), "IOError cannot write to stderr 2\n"));
}

#[test]
fn writing_to_a_failing_stdout_is_an_io_error() {
    // INTERNALS 21 (Host) and 5.10: a failed write (a full disk) raises
    // IOError at the print, and the end of the run doesn't say it again (6.5).
    let home = home_with(&[("spam.v2", "while true { print(\"x\" * 1000) }\n")]);
    let (code, err) = on_a_full_disk(v2_command(&home.0).arg("spam.v2").current_dir(&home.0));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("IOError: cannot write to stdout"), "{err}");
    assert!(err.contains("spam.v2:1:14"), "the caret is at the print: {err}");
    assert_eq!(err.matches("cannot write to stdout").count(), 1, "{err}");
}

#[test]
fn sleep_flushes_what_was_printed() {
    // Through a pipe `print` is buffered, but a wait shows what came before it (INTERNALS 5.10).
    let home = home_with(&[("wait.v2", "print(\"first\")\nsleep(20)\n")]);
    let mut child = v2_command(&home.0)
        .arg("wait.v2")
        .current_dir(&home.0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("start v2");
    let start = Instant::now();
    let mut line = String::new();
    let got = std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut line);
    let took = start.elapsed();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(got.is_ok() && line == "first\n", "{line:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
}

#[test]
fn a_script_named_like_a_flag_is_shown_how_to_run() {
    // INTERNALS 19.1: `v2 -dash.v2`, or without its `.v2`.
    let home = home_with(&[("-dash.v2", "print(1)\n")]);
    for file in ["-dash.v2", "-dash"] {
        let (code, _, stderr) = run_in_home(&home.0, &[file], &[]);
        assert_eq!(code, Some(2), "{stderr}");
        assert!(stderr.contains("\nto run the file -dash.v2, write: v2 ./-dash.v2\nrun `v2 --help` for usage\n"), "{file}: {stderr}");
    }
    let (code, stdout, stderr) = run_in_home(&home.0, &["./-dash.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "1\n"), "{stderr}");
    let (code, _, stderr) = run_in_home(&home.0, &["check", "-dash.v2"], &[]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
}

#[test]
fn a_python_that_cant_start_names_pythonhome() {
    // INTERNALS 8.4, 19.2: --version runs, but Python can't start with a PYTHONHOME that isn't
    // there; the crash names the variable, and doctor, which sees `python -c pass` fail (round
    // 18), shows py broken with what Python said and the fix.
    needs!("py");
    let home = TempHome::new();
    // Short, so no 80-character cut; relative, so there is no such folder from the cwd.
    let nowhere = std::ffi::OsStr::new("no-python-home");
    std::fs::write(home.0.join("start.v2"), "@py { 1 }\n").unwrap();
    let env = [("PYTHONHOME", nowhere)];
    let (code, _, stderr) = run_in_home(&home.0, &["start.v2"], &env);
    assert_eq!(code, Some(1), "{stderr}");
    // Round 19: what to do, as doctor's fix line says.
    let named = "; PYTHONHOME is set (no-python-home), which it reads as it starts: unset it or fix it\n";
    assert!(stderr.contains("LangCrashError: language 'py' exited during startup") && stderr.contains(named), "{stderr}");
    let (code, stdout, _) = run_in_home(&home.0, &["doctor"], &env);
    assert_eq!((code, doctor_rows(&stdout)["py"][0].as_str()), (Some(0), "broken"), "{stdout}");
    assert!(stdout.contains(" can't import the standard modules V2's worker uses (exit code ") && stdout.contains("): Fatal Python error: "), "{stdout}");
    let fix = "\n  py: fix: python didn't start: PYTHONHOME is set (no-python-home), which it reads as it starts: unset it or fix it\n";
    assert!(stdout.contains(fix) && !stdout.contains("which Python reads as it starts"), "{stdout}");
    assert!(stdout.lines().any(|l| l.starts_with("not ready: py")) && !stdout.lines().any(|l| l.starts_with("ready:") && l.contains("py")), "{stdout}");
    // One Python starts with: ok, and the note.
    let (_, stdout, _) = run_in_home(&home.0, &["doctor"], &[("PYTHONPATH", std::ffi::OsStr::new("."))]);
    assert_eq!(doctor_rows(&stdout)["py"][0], "ok", "{stdout}");
    assert!(stdout.contains("\n  py: PYTHONPATH is set (.), which Python reads as it starts\n"), "{stdout}");
}

#[test]
fn a_stale_pythonpath_that_breaks_the_workers_imports_is_broken_in_doctor() {
    // Round 19, 19.2: a PYTHONPATH left from another Python passes `python -c pass` but breaks
    // `re`, which the worker's json imports as it starts: doctor imports what the worker imports,
    // so py is broken, with Python's own line (not a source line of its traceback) and the fix.
    needs!("py");
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("stale")).unwrap();
    std::fs::write(home.0.join("stale").join("re.py"), "raise ImportError('a re from another Python')\n").unwrap();
    std::fs::write(home.0.join("start.v2"), "@py { 1 }\n").unwrap();
    // Relative, as the run and doctor start Python in this folder: short, so no 80-character cut.
    let env = [("PYTHONPATH", std::ffi::OsStr::new("stale"))];
    let (code, stdout, _) = run_in_home(&home.0, &["doctor"], &env);
    assert_eq!((code, doctor_rows(&stdout)["py"][0].as_str()), (Some(0), "broken"), "{stdout}");
    assert!(stdout.contains(" can't import the standard modules V2's worker uses (exit code 1): ImportError: a re from another Python\n"), "{stdout}");
    assert!(stdout.contains("\n  py: fix: python didn't start: PYTHONPATH is set (stale), which it reads as it starts: unset it or fix it\n"), "{stdout}");
    let (code, _, stderr) = run_in_home(&home.0, &["start.v2"], &env);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("ImportError: a re from another Python"), "Python's own traceback comes first: {stderr}");
    assert!(stderr.contains("; PYTHONPATH is set (stale), which it reads as it starts: unset it or fix it\n"), "{stderr}");
}

#[test]
fn a_long_pythonpath_in_doctor_and_a_crash() {
    // INTERNALS 8.4, 19.2: doctor and a crash show PYTHONPATH whole (however long), its control
    // characters escaped; V2_LANG_PY over the project's venv is named. A fake Python that
    // answers --version and doctor's -c check, and exits 1 as a worker: no real Python needed.
    let home = TempHome::new();
    let full = home.0.join("full").join("python3");
    std::fs::create_dir_all(full.parent().unwrap()).unwrap();
    std::fs::write(&full, "#!/bin/sh\ncase \"$1\" in\n  --version) echo 'Python 3.13.9' ;;\n  -c) ;;\n  *) exit 1 ;;\nesac\n").unwrap();
    executable(&full);
    std::fs::write(home.0.join("start.v2"), "@py { 1 }\n").unwrap();
    std::fs::write(home.0.join("v2.toml"), "[python]\nvenv = \".venv\"\n").unwrap();
    // A venv this system could use (round 22 review, 3): its python and pyvenv.cfg.
    let venv_python = home.0.join(".venv").join("bin/python");
    std::fs::create_dir_all(venv_python.parent().unwrap()).unwrap();
    std::fs::write(&venv_python, "").unwrap();
    std::fs::write(home.0.join(".venv").join("pyvenv.cfg"), "home = x\nversion = 3.12.3\n").unwrap();
    let long = format!("{}\u{1b}{};end", "d".repeat(100), "e".repeat(20));
    let shown = format!("{}\\u{{1b}}{};end", "d".repeat(100), "e".repeat(20));
    let env = |python: &Path| vec![("V2_LANG_PY", python.as_os_str().to_owned()), ("PYTHONPATH", std::ffi::OsString::from(&long))];
    let run = |python: &Path, args: &[&str]| {
        let env = env(python);
        let pairs: Vec<(&str, &std::ffi::OsStr)> = env.iter().map(|(k, v)| (*k, v.as_os_str())).collect();
        run_in_home(&home.0, args, &pairs)
    };
    let unset = "unset V2_LANG_PY";
    let unused = format!(".venv' (v2.toml) isn't used: to use it, {unset}\n");
    let (code, stdout, _) = run(&full, &["doctor"]);
    assert_eq!((code, doctor_rows(&stdout)["py"][0].as_str()), (Some(0), "ok"), "{stdout}");
    assert!(stdout.contains(&format!("\n  py: PYTHONPATH is set ({shown}), which Python reads as it starts\n")), "{stdout}");
    assert!(stdout.contains("\n  py: V2_LANG_PY is set, so [python] venv '") && stdout.contains(&unused), "{stdout}");
    // Round 22 review (3): V2_LANG_PY naming that venv's own python leaves nothing unused.
    let stdout = ok(run(&venv_python, &["doctor"])).0;
    assert!(!stdout.contains("isn't used"), "{stdout}");
    let (code, _, stderr) = run(&full, &["start.v2"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains(&format!("exited during startup (exit code 1); see its error output above, if any; PYTHONPATH is set ({shown}), which it reads as it starts: unset it or fix it\n")), "{stderr}");
}

#[test]
fn a_node_options_that_stops_node_is_named() {
    // Round 18, INTERNALS 7.8, 19.2: a bad option in NODE_OPTIONS stops `node --version`, and a
    // preload that isn't there stops `node -e 0`: doctor and the run name the variable, not a
    // reinstall of Node.js.
    needs!("js");
    let home = home_with(&[("j.v2", "print(@js { 1 + 1 })\n")]);
    let fix = "fix: node didn't start: NODE_OPTIONS is set (--bogus-flag), which it reads as it starts: unset it or fix it";
    let bogus = [("NODE_OPTIONS", std::ffi::OsStr::new("--bogus-flag"))];
    let (code, stdout, _) = run_in_home(&home.0, &["doctor"], &bogus);
    let rows = doctor_rows(&stdout);
    assert_eq!((code, rows["js"][0].as_str(), rows["ts"][0].as_str()), (Some(0), "broken", "broken"), "{stdout}");
    assert!(stdout.contains(&format!("\n  js: {fix}\n")) && !stdout.contains("repair that Node.js"), "{stdout}");
    assert!(stdout.contains("\n  ts: @ts blocks run on the js language: see js above\n"), "{stdout}");
    // The run, with no probe cached: LangNotFoundError, the fix before the install line.
    let (code, _, stderr) = run_in_home(&home.0, &["j.v2"], &bogus);
    assert_eq!(code, Some(3), "{stderr}");
    let at = stderr.find(&format!("\n    {fix}\n")).unwrap_or_else(|| panic!("{stderr}"));
    assert!(stderr[at..].contains("\n    install: "), "{stderr}");
    // A preload that isn't there: --version answers, `node -e 0` doesn't.
    let preload = [("NODE_OPTIONS", std::ffi::OsStr::new("--require ./missing.js"))];
    let (_, stdout, _) = run_in_home(&home.0, &["doctor"], &preload);
    let rows = doctor_rows(&stdout);
    assert_eq!((rows["js"][0].as_str(), rows["ts"][0].as_str()), ("broken", "broken"), "{stdout}");
    assert!(stdout.contains(" -e 0 failed (exit code 1): Error: Cannot find module"), "{stdout}");
    let named = "\n  js: fix: node didn't start: NODE_OPTIONS is set (--require ./missing.js), which it reads as it starts: unset it or fix it\n";
    assert!(stdout.contains(named), "{stdout}");
    // One that does no harm: ok, with the note.
    let (_, stdout, _) = run_in_home(&home.0, &["doctor"], &[("NODE_OPTIONS", std::ffi::OsStr::new("--max-old-space-size=512"))]);
    assert_eq!(doctor_rows(&stdout)["js"][0], "ok", "{stdout}");
    assert!(stdout.contains("\n  js: NODE_OPTIONS is set (--max-old-space-size=512), which Node.js reads as it starts\n"), "{stdout}");
}

#[test]
fn zig_diagnostics_are_read_under_clicolor_force() {
    // 15.7: V2 reads zig's `unit.zig:L:C: error:` lines, which CLICOLOR_FORCE would color even
    // into a pipe; zig gets NO_COLOR (6.2's review).
    needs!("zig");
    let src = "@zig colored {\n    fn f() i64 {\n        return 1 + not_declared_here;\n    }\n    @export { f }\n}\nimport { f } from colored\nprint(f())\n";
    let (code, out, err, _home) = run_with_files_env(&[("c.v2", src)], &["c.v2"], &[("CLICOLOR_FORCE", "1")]);
    assert_eq!(code, Some(1), "{out}{err}");
    assert!(err.starts_with("c.v2:3:20: BuildError: block 'colored' failed to compile: use of undeclared identifier 'not_declared_here'\n"), "{err:?}");
    assert!(!err.contains('\x1b'), "{err:?}");
}

#[test]
fn an_old_or_missing_language_is_named() {
    // 5.8, 6.2, 6.3, INTERNALS 7.6, 7.8: a Zig, Go or Lua below V2's minimum is too old, in doctor
    // and at a block; with no Zig or Go, a block says where to get one.
    for (tag, name, said, found, least, src, site) in [
        ("zig", "Zig", "0.13.0", "0.13.0", "0.14+", "@zig z {\n    fn one() i64 {\n        return 1;\n    }\n    @export { one }\n}\nimport { one } from z\nprint(one())\n", "ziglang.org/download"),
        ("go", "Go", "go version go1.20.14 linux/amd64", "1.20.14", "1.21+", "@go g {\n    func one() int64 { return 1 }\n    @export { one }\n}\nimport { one } from g\nprint(one())\n", "go.dev/dl"),
        ("lua", "Lua", "Lua 5.3.6  Copyright (C) 1994-2020 Lua.org, PUC-Rio", "5.3.6", "5.4+", "print(@lua { 1 + 1 })\n", ""),
    ] {
        let fake = format!("fake bin/{tag}");
        let home = home_with(&[(&fake, &format!("#!/bin/sh\necho '{said}'\n")), ("x.v2", src)]);
        let old = home.0.join(&fake);
        executable(&old);
        let only_old = [("PATH", old.parent().unwrap().as_os_str())];
        let (code, stdout, stderr) = run_in_home(&home.0, &["doctor"], &only_old);
        assert_eq!(code, Some(0), "{tag}: {stderr}");
        let shown = old.display().to_string();
        assert_eq!(doctor_rows(&stdout)[tag], ["old", shown.as_str(), found, "PATH"], "{stdout}");
        assert!(stdout.contains(&format!("\n  {tag}: too old: found {found}, V2 needs {least}; install: ")), "{stdout}");
        let (code, _, stderr) = run_in_home(&home.0, &["x.v2"], &only_old);
        assert_eq!(code, Some(3), "{tag}: {stderr}");
        assert!(stderr.contains(&format!("LangNotFoundError: language '{tag}' ({name}) is too old: found {found}, V2 needs {least}")), "{stderr}");
        if !site.is_empty() {
            let (code, _, stderr) = run_in_home(&home.0, &["x.v2"], &[("PATH", home.0.as_os_str())]);
            assert_eq!(code, Some(3), "{tag}: {stderr}");
            assert!(stderr.contains(site), "{stderr}");
        }
    }
}

#[test]
fn a_go_write_to_a_closed_stdout_ends_the_run_as_v2s_own_does() {
    // 6.3, INTERNALS 15.4: Go's runtime ends the process with SIGPIPE when a Go write to stdout
    // finds its reader gone, past V2's exit steps (the run dir stayed behind); the library takes
    // SIGPIPE itself, so the write fails as V2's own does and the run stops with 141, cleaned up.
    needs!("go");
    let home = TempHome::new();
    // The shell block makes the run dir, and its line is what the reader waits for.
    let src = "lang sh { run: [\"sh\", \"{file}\"] }\n@sh {\n    echo 0\n}\n@go chatty {\n    import \"fmt\"\n    func lines(n int) {\n        for i := 1; i <= n; i++ {\n            fmt.Println(i)\n        }\n    }\n    @export { lines }\n}\nimport { lines } from chatty\nlines(1000000)\nprint(\"not reached\")\n";
    std::fs::write(home.0.join("chatty.v2"), src).unwrap();
    let tmp = home.0.join("tmp");
    let mut cmd = v2_command(&home.0);
    with_temp(&mut cmd, &tmp);
    let mut child = cmd.arg("chatty.v2").current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let mut first = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(child.stdout.take().unwrap()), &mut first).unwrap();
    assert_eq!(first, "0\n");
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(120)).unwrap();
    assert_eq!(out.status.code(), Some(141), "{}", String::from_utf8_lossy(&out.stderr));
    let left: Vec<_> = std::fs::read_dir(&tmp).unwrap().flatten().map(|e| e.file_name()).collect();
    assert!(left.is_empty(), "the run dir stayed: {left:?}");
}

#[test]
fn a_go_library_cut_short_is_built_again() {
    // INTERNALS 15.8: as every other cached block.
    needs!("go");
    let home = home_with(&[("one.v2", "@go first {\n    func one() int64 { return 1 }\n    @export { one }\n}\nimport { one } from first\nprint(one())\n")]);
    let run = || run_in_home(&home.0, &["one.v2"], &[]);
    assert_eq!(run(), (Some(0), "1\n".into(), String::new()));
    let built = files_under(&home.0.join(".v2/cache/build"));
    let lib = built.iter().map(|(p, _, _)| p).find(|p| p.extension().is_some_and(|e| e == "so")).unwrap();
    std::fs::write(lib, &std::fs::read(lib).unwrap()[..4000]).unwrap();
    assert_eq!(run(), (Some(0), "1\n".into(), String::new()));
}

#[test]
fn a_go_block_read_after_the_go_library_is_built_says_so() {
    // INTERNALS 15.4: the run's Go library holds the Go blocks of the files read by then; one in a
    // file made during the run can't join it (Go loads once per process).
    needs!("go");
    let src = "@go first {\n    func one() int64 { return 1 }\n    @export { one }\n}\nimport { one } from first\nprint(one())\nwrite_file(\"later.v2\", \"@go second {\\n    func two() int64 { return 2 }\\n    @export { two }\\n}\\nimport { two } from second\\n\")\ntry {\n    import \"./later.v2\" as later\n    print(later.two())\n} catch e {\n    print(e.type, e.message)\n}\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("late.v2", src)], &["late.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "1\nBuildError block 'second' was read after this program's Go library was built, and Go loads once per process: import its file before the first Go block runs\n");
}

#[test]
fn an_error_in_a_go_blocks_header() {
    // INTERNALS 15.7: at the preamble's `#include`, the header's own place in the message, by its whole path.
    needs!("go");
    let home = home_with(&[("bad.h", "int bad(void) {\n    return missing_name;\n}\n")]);
    let header = home.0.join("bad.h").display().to_string();
    std::fs::write(home.0.join("h.v2"), format!("@go {{\n    // #include <stdio.h>\n    // #include \"{header}\"\n    import \"C\"\n    func main() {{ println(\"x\") }}\n}}\n")).unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["h.v2"], &[]);
    let place = format!("h.v2:3:5: BuildError: @go block at h.v2:1 failed to compile: {header}:2:12: ");
    assert!(code == Some(1) && stderr.starts_with(&place), "{stderr}");
}

#[test]
fn lua_init_is_named() {
    // 5.8, INTERNALS 9.9, 19.2: LUA_INIT's output goes to stderr, never into the protocol, and one
    // that stops Lua is named, not a reinstall.
    needs!("lua");
    let home = home_with(&[("l.v2", "print(@lua { 1 + 1 })\n")]);
    let noise = [("LUA_INIT", std::ffi::OsStr::new("print('noise from LUA_INIT')"))];
    let (code, stdout, stderr) = run_in_home(&home.0, &["l.v2"], &noise);
    assert_eq!((code, stdout.as_str()), (Some(0), "2\n"), "{stderr}");
    assert!(stderr.contains("noise from LUA_INIT\n"), "{stderr}");
    let (_, stdout, _) = run_in_home(&home.0, &["doctor"], &noise);
    assert!(stdout.contains("\n  lua: LUA_INIT is set (print('noise from LUA_INIT')), which Lua reads as it starts\n"), "{stdout}");
    // One that stops Lua: the probe fails (nothing cached yet), or, with this Lua's probe cached,
    // the worker's start does (8.4).
    let bad = [("LUA_INIT", std::ffi::OsStr::new("error('bad init')"))];
    let fresh = TempHome::new();
    std::fs::write(fresh.0.join("l.v2"), "print(@lua { 1 + 1 })\n").unwrap();
    let (code, _, stderr) = run_in_home(&fresh.0, &["l.v2"], &bad);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("\n    fix: lua didn't start: LUA_INIT is set (error('bad init')), which it reads as it starts: unset it or fix it\n"), "{stderr}");
    let (code, _, stderr) = run_in_home(&home.0, &["l.v2"], &bad);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("LangCrashError: language 'lua' exited during startup (exit code 1); see its error output above, if any; LUA_INIT is set (error('bad init')), which it reads as it starts: unset it or fix it\n"), "{stderr}");
}

#[test]
fn a_js_crash_after_startup_names_node_options() {
    // Round 20, INTERNALS 8.6: NODE_OPTIONS can stop Node after startup too (a heap limit), so a
    // js session's crash during a block, or while idle, names it when it is set.
    needs!("js");
    let during = "print(@js { 1 })\ntry {\n    @js { process.kill(process.pid, \"SIGKILL\") }\n} catch e {\n    print(e.type, e.message)\n}\n";
    // The worker's event loop waits while it is idle: the run kills it.
    let kill = "[\"kill\", \"-9\", str(pid)]";
    let idle = format!("let pid = @js {{ process.pid }}\nlet r = exec({kill})\nsleep(1)\ntry {{\n    @js {{ 2 }}\n}} catch e {{\n    print(e.type, e.message)\n}}\n");
    let fix = "; NODE_OPTIONS is set (--max-old-space-size=4096), which it reads as it starts: unset it or fix it\n";
    let files = [("during.v2", during), ("idle.v2", idle.as_str())];
    let env = [("NODE_OPTIONS", "--max-old-space-size=4096")];
    let (code, stdout, stderr, _home) = run_with_files_env(&files, &["during.v2"], &env);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.starts_with("1\nLangCrashError language 'js' (pid ") && stdout.ends_with(&format!("; see its error output above, if any{fix}")), "{stdout}");
    let (code, stdout, stderr, _home) = run_with_files_env(&files, &["idle.v2"], &env);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.starts_with("LangCrashError language 'js' exited while idle (") && stdout.ends_with(fix), "{stdout}");
    // Not set: no such clause.
    if std::env::var_os("NODE_OPTIONS").is_none() {
        let (_, stdout, _, _home) = run_with_files_env(&files, &["during.v2"], &[]);
        assert!(stdout.ends_with("; see its error output above, if any\n"), "{stdout}");
    }
}

#[test]
fn a_v2_module_of_another_project_is_told_which_project_the_run_uses() {
    // Round 18, INTERNALS 13.5, 18.1: one project serves a run, so a .v2 file of another project
    // (its own v2.toml) doesn't find that project's own Python modules; the hint says so, rather
    // than asking for the v2.toml that is already there.
    needs!("py");
    let files = [
        ("mono/v2.toml", ""),
        ("mono/zzroot_helper.py", "def root_help():\n    return 'mono root helper'\n"),
        ("mono/scripts/sub/rootlib.v2", "import { root_help } from py.zzroot_helper\nfunc call_root() {\n    return root_help()\n}\n"),
        ("mono/scripts/rootuse.v2", "import \"./sub/rootlib.v2\" as r\nprint(r.call_root())\n"),
        ("glue/v2.toml", ""),
        ("glue/cross.v2", "import \"../mono/scripts/sub/rootlib.v2\" as r\nprint(r.call_root())\n"),
        // The review of round 18: a module that project lacks too, and a NAME.py above that no
        // project puts on Python's path.
        ("mono/lib/third.v2", "import { get } from py.zz_not_installed_anywhere\nfunc call() {\n    return get()\n}\n"),
        ("glue/third.v2", "import \"../mono/lib/third.v2\" as t\nprint(t.call())\n"),
        ("mono/scripts/zzabove.py", "def up():\n    return 1\n"),
        ("mono/scripts/sub/above.v2", "import { up } from py.zzabove\nfunc call() {\n    return up()\n}\n"),
        ("glue/above.v2", "import \"../mono/scripts/sub/above.v2\" as a\nprint(a.call())\n"),
    ];
    let (code, stdout, stderr, home) = run_with_files(&files, &["mono/scripts/rootuse.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "mono root helper\n"), "{stderr}");
    let (code, _, stderr) = run_in_home(&home.0, &["glue/cross.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    let hint = format!(
        "\n  hint: mono/scripts/sub/rootlib.v2 belongs to another project ({}, with its own v2.toml), but a run uses the entry script's project ({}): run it from that project, or put the module where this one finds it\n",
        real_path(&home.0.join("mono")),
        real_path(&home.0.join("glue"))
    );
    assert!(stderr.contains("ImportError: No module named 'zzroot_helper'") && stderr.contains(&hint), "{stderr}");
    // mono has no such module: the install line, as for any package.
    let (code, _, stderr) = run_in_home(&home.0, &["glue/third.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("\n  hint: if 'zz_not_installed_anywhere' isn't misspelled, install it") && !stderr.contains("another project"), "{stderr}");
    // mono/scripts isn't on Python's path in either project: the file is named, not pip-installed.
    let (code, _, stderr) = run_in_home(&home.0, &["glue/above.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    let above = format!(
        "\n  hint: there is a {} in a folder above, which isn't on Python's path: move it next to the .v2 file or into the project folder, or put its folder on sys.path in a @py block first\n",
        real_path(&home.0.join("mono").join("scripts").join("zzabove.py"))
    );
    assert!(stderr.contains(&above), "{stderr}");
}

#[test]
fn a_python_module_linked_into_another_folder_is_the_module_python_has() {
    // Round 18, INTERNALS 13.5: a helpers.py that links to the module Python loaded is that
    // module, not another of the same name, whichever folder loads it first.
    needs!("py");
    let home = TempHome::new();
    let files = [
        ("real/helpers.py", "def helper_name():\n    return 'real helper'\n"),
        ("real/once.v2", "import { helper_name } from py.helpers\nfunc who() {\n    return helper_name()\n}\n"),
        ("app/l.v2", "import \"../real/once.v2\" as a\nimport { helper_name } from py.helpers\nprint(a.who(), helper_name())\n"),
        ("app/r.v2", "import { helper_name } from py.helpers\nprint(helper_name())\nimport \"../real/once.v2\" as a\nprint(a.who())\n"),
    ];
    write_files(&home.0, &files);
    std::os::unix::fs::symlink(home.0.join("real/helpers.py"), home.0.join("app/helpers.py")).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["app/l.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "real helper real helper\n"), "{stderr}");
    let (code, stdout, stderr) = run_in_home(&home.0, &["app/r.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "real helper\nreal helper\n"), "{stderr}");
}

#[test]
fn a_python_program_run_with_exec_writes_utf8() {
    // INTERNALS 5.10: exec's children get PYTHONIOENCODING=utf-8 unless it is set, so a Python
    // program's text arrives whole whatever the locale; a value the user set is kept.
    needs!("py");
    let python = block_python();
    let home = TempHome::new();
    // Python's own escapes, so the program text is ASCII.
    let src = "let r = exec([args()[0], \"-c\", \"print('caf\\\\u00e9 \\\\u65e5\\\\u672c')\"])\nprint(r.code, r.stdout.trim())\n";
    std::fs::write(home.0.join("u.v2"), src).unwrap();
    let mut cmd = v2_command(&home.0);
    cmd.env_remove("PYTHONIOENCODING").env_remove("PYTHONUTF8");
    let out = cmd.args(["u.v2", &python]).current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "0 caf\u{e9} \u{65e5}\u{672c}\n", "{}", String::from_utf8_lossy(&out.stderr));
    let out = v2_command(&home.0).args(["u.v2", &python]).env("PYTHONIOENCODING", "ascii:replace").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "0 caf? ??\n", "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_reader_that_goes_away_stops_a_slow_printer() {
    // INTERNALS 5.10, 6.5: `v2 x.v2 | head -1` on a script that prints and sleeps stops at the
    // next flush that fails, not at the end, so the rest of the script never runs.
    let src = "for i in range(100) {\n    print(i)\n    sleep(0.05)\n}\nwrite_file(\"finished.txt\", \"x\")\n";
    let home = home_with(&[("slow.v2", src)]);
    let mut child = start(v2_command(&home.0).arg("slow.v2").current_dir(&home.0));
    let start = Instant::now();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
    drop(stdout); // the reader goes away, as `head -1` does
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!(line, "0\n");
    assert_eq!(out.status.code(), Some(141), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(start.elapsed() < Duration::from_secs(3), "it stopped after {:?}", start.elapsed());
    assert!(!home.0.join("finished.txt").exists(), "the rest of the script ran");
}

#[test]
fn a_blocks_output_reaches_a_pipe_as_it_comes() {
    // INTERNALS 9.9: what a block printed goes out before V2 waits for the worker again, so a
    // file or a pipe gets a long block's progress while it runs.
    needs!("py");
    let src = "@py {\n    import time\n    print(\"started\")\n    time.sleep(4)\n    print(\"done\")\n}\n";
    let home = home_with(&[("progress.v2", src)]);
    let mut child = start(v2_command(&home.0).arg("progress.v2").current_dir(&home.0));
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
    // Timed from the first line, not from the start: a cold CI runner may take seconds to start
    // Python, but held output would come with the last line.
    let first = Instant::now();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let gap = first.elapsed();
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!((line.as_str(), rest.as_str()), ("started\n", "done\n"));
    assert!(gap > Duration::from_secs(2), "the first line came only {gap:?} before the end; the block sleeps 4 s between them");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_tilde_in_v2_toml_with_no_home_folder_is_an_error() {
    // 18.1: `env -i`, a service without HOME: not a folder named ~ next to v2.toml.
    let home = home_with(&[("v2.toml", "[python]\nvenv = \"~/venv-home\"\n"), ("x.v2", "print(1)\n")]);
    let (code, _, stderr) = finish(v2_command(&home.0).arg("x.v2").env_remove("HOME").current_dir(&home.0));
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("config error: [python] venv: '~/venv-home' starts with ~, but HOME isn't set, so there is no home folder for it: write the full path"), "{stderr}");
}

#[test]
fn input_from_a_file_that_isnt_utf8_says_to_convert_the_file() {
    // 5.10: `v2 x.v2 < data.txt` with a file in another encoding: no shell setting helps, so the
    // hint is about the file; and bytes FF FE after the first line are not UTF-16's mark.
    let home = home_with(&[("r.v2", "while true {\n    let l = input()\n    if l == null {\n        break\n    }\n    print(l)\n}\n")]);
    std::fs::write(home.0.join("data.txt"), b"ok\n\xff\xfe bad\n").unwrap();
    let child = v2_command(&home.0)
        .arg("r.v2")
        .current_dir(&home.0)
        .stdin(std::fs::File::open(home.0.join("data.txt")).unwrap())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start v2");
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref()), (Some(1), "ok\n"), "{stderr}");
    assert!(stderr.contains("IOError: input line 2 is not valid UTF-8: it may be in an older encoding, such as Windows-1252: send UTF-8 text"), "{stderr}");
    assert!(stderr.contains("\n  hint: the file sent as input isn't UTF-8: save it as UTF-8, or read it in a @py block with the code page of the Windows that saved it"), "{stderr}");
    // The same bytes through a pipe (a shell sent them): not the file's hint.
    let child = v2_command(&home.0).arg("r.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("start v2");
    let out = wait_with_timeout(child, b"ok\n\xff\xfe bad\n".to_vec(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("IOError: input line 2 is not valid UTF-8") && !stderr.contains("the file sent as input"), "{stderr}");
}

#[test]
fn write_file_to_dev_stdout_keeps_a_redirected_files_output() {
    // 5.10: opening /dev/stdout again would start a redirected file over, or write at its start;
    // through V2's own stdout nothing printed before is lost, and the order holds.
    let home = home_with(&[("w.v2", "print(\"1\")\nwrite_file(\"/dev/stdout\", \"2\\n\")\nprint(\"3\")\n")]);
    let out_path = home.0.join("out.txt");
    let file = std::fs::File::create(&out_path).unwrap();
    let child = v2_command(&home.0).arg("w.v2").current_dir(&home.0).stdin(Stdio::null()).stdout(file).stderr(Stdio::piped()).spawn().expect("start v2");
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(std::fs::read_to_string(&out_path).unwrap(), "1\n2\n3\n");
}

#[test]
fn a_line_printed_before_a_long_computation_reaches_a_pipe() {
    // INTERNALS 5.10: what `Out` holds for a file or a pipe goes out 100 ms later even when the
    // program prints nothing more, so a CI log or `| tee` shows "started" while V2 computes.
    let src = "print(\"started\")\nlet t = time()\nwhile time() - t < 4 {\n}\nprint(\"done\")\n";
    let home = home_with(&[("busy.v2", src)]);
    let mut child = start(v2_command(&home.0).arg("busy.v2").current_dir(&home.0));
    let start = Instant::now();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
    let took = start.elapsed();
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!((line.as_str(), rest.as_str()), ("started\n", "done\n"));
    assert!(took < Duration::from_secs(3), "the first line came after {took:?}; the loop runs 4 s");
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn no_interpreter_thread_is_not_an_internal_error() {
    // Linux only: there RLIMIT_NPROC also counts threads, so `ulimit -u 1` stops the thread.
    // A process limit (a container's pids limit) is the system's, not a V2 bug (INTERNALS 21).
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        return; // root isn't held to RLIMIT_NPROC
    }
    let home = home_with(&[("hi.v2", "print(\"hi\")\n")]);
    let v2 = v2_command(&home.0).get_program().to_os_string();
    let (code, _, err) = finish(Command::new("bash").args(["-c", "ulimit -u 1; exec \"$0\" hi.v2"]).arg(&v2).current_dir(&home.0));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("v2: cannot start the interpreter thread:") && !err.contains("internal error"), "{err}");
}

#[test]
fn a_strict_umask_does_not_stop_a_worker() {
    // The run dir's insides have their modes set, not left to the umask (INTERNALS 20.3).
    needs!("py");
    let home = home_with(&[("mask.v2", "lang sh { run: \"sh {file}\" }\nprint(@py { 1 + 1 })\nprint(@sh { echo three })\n")]);
    for umask in ["0222", "0277", "0777"] {
        let v2 = v2_command(&home.0).get_program().to_os_string();
        let script = format!("umask {umask}; exec \"$0\" mask.v2");
        let out = Command::new("sh").args(["-c", &script]).arg(&v2).current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "2\nthree\n", "umask {umask}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn a_run_that_used_fetch_ends_quietly() {
    // A libuv assertion from Node's teardown would land on stderr (INTERNALS 9.10).
    needs!("js");
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/engines/js/fetch_exit.v2")).unwrap();
    let (code, stdout, stderr, _home) = run_with_files(&[("fetch.v2", &src)], &["fetch.v2"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "done\n", ""));
}

#[test]
fn a_js_error_with_no_call_to_attach_to_keeps_only_user_frames() {
    // INTERNALS 1.1, 12.6 and 14.4: printed with the frames an error reaching V2 keeps, by line,
    // and its causes; one from V2 says its type and where V2 raised it.
    needs!("js");
    let src = "\
func boom() {
    throw error(\"ValueError\", \"timer boom\")
}
@js J {
    @import { boom } from v2
    async function wait_on_timer() {
        return await new Promise(res => setTimeout(() => res(boom()), 5));
    }
    async function with_cause() {
        setTimeout(() => { throw new Error(\"outer\", { cause: new TypeError(\"inner\") }) }, 1);
        const g = new AggregateError([new RangeError(\"first\"), new SyntaxError(\"second\")], \"group\");
        g.errors.push(g);
        setTimeout(() => { throw g }, 2);
        const s = new Error(\"self\");
        s.cause = s;
        setTimeout(() => { throw s }, 3);
        const notGroup = new Error(\"not a group\");
        notGroup.errors = [\"member\"];
        setTimeout(() => { throw notGroup }, 4);
        const y = new Error(\"y\");
        const x = new Error(\"x\", { cause: y });
        setTimeout(() => { throw new AggregateError([x], \"agg\", { cause: x }) }, 5);
        class Odd extends Error {}
        Object.defineProperty(Odd.prototype, \"constructor\", { get() { throw new Error(\"no\") } });
        setTimeout(() => { throw new Odd(\"odd\", { cause: new Error(\"its cause\") }) }, 6);
        setTimeout(() => { new (require(\"events\"))().emit(\"error\", new RangeError(\"emitted\")) }, 7);
        return await new Promise(res => setTimeout(() => res(1), 50));
    }
    @export { wait_on_timer, with_cause }
}
import { wait_on_timer, with_cause } from J
try {
    wait_on_timer()
} catch e {
    print(\"caught\", e.type)
}
print(with_cause())
";
    let (code, stdout, stderr, _home) = run_with_files(&[("timer.v2", src)], &["timer.v2"]);
    // The errors it printed turn exit code 0 into 1 (INTERNALS 6.5, 9.9).
    assert_eq!((code, stdout.as_str()), (Some(1), "caught Error\n1\n"));
    // A block's own AggregateError (another realm) shows its members, and itself only once.
    assert!(stderr.contains("\n  RangeError: first\n") && stderr.contains("\n  SyntaxError: second\n"), "{stderr}");
    assert!(stderr.contains("\n  AggregateError: group (shown above)\n") && stderr.len() < 4000, "{stderr}");
    assert_eq!(stderr.matches("caused by: Error: self (shown above)").count(), 1, "{stderr}");
    assert!(stderr.contains("Error: not a group\n") && !stderr.contains("member"), "{stderr}");
    assert!(stderr.contains("caused by: Error: x (shown above)\ncaused by: Error: y\n"), "{stderr}");
    assert!(stderr.contains("caused by: Error: its cause\n"), "{stderr}");
    // An 'error' event nobody listens for: the error itself, not Node's text of its stack.
    assert!(stderr.contains("uncaught exception: RangeError: emitted\n    at ") && !stderr.contains("Unhandled"), "{stderr}");
    assert!(stderr.starts_with("uncaught exception: V2Error: ValueError: timer boom\n    at boom (timer.v2:2)\n"), "{stderr}");
    // By line: a frame's column is the body's, not the file's.
    assert!(stderr.contains("timer.v2:7)\n"), "{stderr}");
    assert!(stderr.contains("Error: outer\n") && stderr.contains("caused by: TypeError: inner\n"), "{stderr}");
    assert!(!stderr.contains("js.js") && !stderr.contains("node:"), "{stderr}");
}

#[test]
fn a_js_exit_handler_that_throws_is_the_users_own_error() {
    // INTERNALS 9.10: with its place and no line of the adapter's; it makes exit code 0 a 1, and no other.
    needs!("js");
    for (end, code) in [("", 1), ("exit(7)\n", 7)] {
        let src = format!("@js {{\n    process.on(\"exit\", () => {{ throw new Error(\"not saved\") }});\n}}\nprint(\"done\")\n{end}");
        let (got, stdout, stderr, home) = run_with_files(&[("exit.v2", &src)], &["exit.v2"]);
        assert_eq!((got, stdout.as_str()), (Some(code), "done\n"), "{stderr}");
        let lines: Vec<&str> = stderr.lines().collect();
        assert_eq!((lines.len(), lines[0]), (2, "uncaught error in a process 'exit' handler: Error: not saved"), "{stderr}");
        assert!(lines[1].starts_with("    at ") && lines[1].ends_with(&format!("{}:2)", real_path(&home.0.join("exit.v2")))), "{stderr}");
    }
}

#[test]
fn a_python_thread_error_keeps_only_user_frames() {
    // INTERNALS 1.1, 12.6 and 14.3: the refusal a thread gets is printed without the adapter's
    // frames and without carets (Python would put them under the dedented line); a V2 error that
    // a `__del__` lets out says its V2 type.
    needs!("py");
    let src = "\
func boom() {
    return 1
}
func bad() {
    throw error(\"ValueError\", \"from v2\")
}
@py P {
    import threading
    @import { boom, bad } from v2
    class D:
        def __del__(self):
            bad()
    def go():
        t = threading.Thread(target=lambda: boom())
        t.start()
        t.join()
        D()
        return 2
    @export { go }
}
import { go } from P
print(go())
";
    let (code, stdout, stderr, _home) = run_with_files(&[("thread.v2", src)], &["thread.v2"]);
    // The thread's errors, reported, turn exit code 0 into 1 (INTERNALS 6.5, 9.9).
    assert_eq!((code, stdout.as_str()), (Some(1), "2\n"));
    assert!(stderr.contains("line 14, in <lambda>"), "{stderr}");
    assert!(stderr.contains("V2Error: 'boom' called from another thread"), "{stderr}");
    assert!(stderr.contains("V2Error: ValueError: from v2"), "{stderr}");
    assert!(!stderr.contains("py.py") && !stderr.contains("boot.py"), "{stderr}");
    // No caret under a .v2 line (Python 3.13+ underlines library lines, which stay as Python shows them).
    let lines: Vec<&str> = stderr.lines().collect();
    for (i, l) in lines.iter().enumerate() {
        if l.contains("thread.v2\", line") {
            assert!(!lines.get(i + 2).is_some_and(|n| n.trim_start().starts_with(['^', '~'])), "{stderr}");
        }
    }
}

#[test]
fn to_v2_of_pandas_and_numpy_dates_names_a_block_that_converts_them() {
    // INTERNALS 11.5, round 17: a datetime Series, a DataFrame and a datetime64 array fail on an
    // item, and the block the message names converts the whole object. The real pandas and numpy
    // (engines/py/to_v2_items.v2 has stand-ins), so it skips where they aren't installed.
    let test = "to_v2_of_pandas_and_numpy_dates_names_a_block_that_converts_them";
    needs!("py");
    let src = r#"func show(f) {
    try {
        print(f())
    } catch e {
        print(e.type + ": " + e.message)
    }
}
let have = @py {
    import importlib.util
    all(importlib.util.find_spec(m) is not None for m in ("pandas", "numpy"))
}
if have {
    let dates = @py {
        import pandas as pd
        pd.to_datetime(pd.Series(["2026-01-01", "2026-01-02"]))
    }
    show(() => to_data(dates))
    show(() => @py(h: dates) { h.astype(str).tolist() })
    let frame = @py(dates) {
        import pandas as pd
        pd.DataFrame({"d": dates, "n": [1.5, 2]})
    }
    show(() => to_data(frame))
    show(() => @py(h: frame) { import json; json.loads(h.to_json(date_format="iso")) })
    let days = @py { __import__("numpy").array(["2026-01-01"], dtype="datetime64[D]") }
    show(() => to_data(days))
    show(() => @py(h: days) { h.astype(str).tolist() })
} else {
    print("no pandas")
}
"#;
    let (code, stdout, stderr, _home) = run_with_files(&[("dates.v2", src)], &["dates.v2"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    if stdout == "no pandas\n" {
        let _ = writeln!(std::io::stderr(), "SKIP {test} (pandas or numpy not installed)");
        return;
    }
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 6, "{stdout}");
    // pandas names its Timestamp pandas.Timestamp from 3.0, pandas._libs.tslibs.timestamps.Timestamp before.
    let series = ": make plain data of it in a block first, as in @py(h) { h.astype(str).tolist() }";
    assert!(lines[0].starts_with("ConvertError: to_data(): an item of h has the type pandas.") && lines[0].ends_with(&format!("Timestamp{series}")), "{stdout}");
    assert_eq!(lines[1], r#"["2026-01-01", "2026-01-02"]"#);
    let frame = r#"Timestamp: make plain data of it in a block first, as in @py(h) { import json; json.loads(h.to_json(date_format="iso")) }"#;
    assert!(lines[2].starts_with("ConvertError: to_data(): an item of h has the type pandas.") && lines[2].ends_with(frame), "{stdout}");
    assert!(lines[3].starts_with(r#"{"d": {"0": "2026-01-01T00:00:00"#) && lines[3].ends_with(r#""n": {"0": 1.5, "1": 2.0}}"#), "{stdout}");
    assert_eq!(lines[4], format!("ConvertError: to_data(): an item of h has the type datetime.date{series}"));
    assert_eq!(lines[5], r#"["2026-01-01"]"#);
}

#[test]
fn to_v2_of_pandas_indexed_by_dates_names_a_block_that_converts_them() {
    // INTERNALS 11.5, round 17 review: a Series or DataFrame indexed by dates (a time series) fails
    // on a key of what its to_dict() gave. The message names the object, not that dict, and a block
    // that converts it. The real pandas (engines/py/to_v2_items.v2 has stand-ins), so it skips
    // where pandas isn't installed.
    let test = "to_v2_of_pandas_indexed_by_dates_names_a_block_that_converts_them";
    needs!("py");
    let src = r#"func show(f) {
    try {
        print(f())
    } catch e {
        print(e.type + ": " + e.message)
    }
}
let have = @py { __import__("importlib.util").util.find_spec("pandas") is not None }
if have {
    let series = @py {
        import pandas as pd
        pd.Series([1, 2], index=pd.to_datetime(["2026-01-01", "2026-01-02"]))
    }
    show(() => to_data(series))
    show(() => @py(h: series) { __import__("json").loads(h.to_json(date_format="iso")) })
    let frame = @py(series) {
        import pandas as pd
        pd.DataFrame({"n": series})
    }
    show(() => to_data(frame))
    show(() => @py(h: frame) { __import__("json").loads(h.to_json(date_format="iso")) })
} else {
    print("no pandas")
}
"#;
    let (code, stdout, stderr, _home) = run_with_files(&[("keys.v2", src)], &["keys.v2"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    if stdout == "no pandas\n" {
        let _ = writeln!(std::io::stderr(), "SKIP {test} (pandas not installed)");
        return;
    }
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    // pandas names its Timestamp pandas.Timestamp from 3.0, pandas._libs.tslibs.timestamps.Timestamp before.
    let block = r#"Timestamp: make plain data of h in a block first, as in @py(h) { __import__("json").loads(h.to_json(date_format="iso")) }"#;
    assert!(lines[0].starts_with("ConvertError: to_data(): a key of h has the type pandas.") && lines[0].ends_with(block), "{stdout}");
    assert_eq!(lines[1], r#"{"2026-01-01T00:00:00.000": 1, "2026-01-02T00:00:00.000": 2}"#);
    // A DataFrame's to_dict() is {column: {index: value}}: the key sits inside it.
    assert!(lines[2].starts_with("ConvertError: to_data(): a key inside h has the type pandas.") && lines[2].ends_with(block), "{stdout}");
    assert_eq!(lines[3], r#"{"n": {"2026-01-01T00:00:00.000": 1, "2026-01-02T00:00:00.000": 2}}"#);
}

#[test]
fn a_preload_that_logs_leaves_console_log_on_stdout() {
    // INTERNALS 14.4: Node's console binds at its first use, which a NODE_OPTIONS preload may
    // make; blocks get a console on the adapter's streams.
    needs!("js");
    let files = [
        ("preload.js", "const { log } = console\nconsole.log(\"preload noise\")\nglobalThis.preloadLog = log\n"),
        ("pre.v2", "print(\"v2 before\")\n@js {\n    console.log(\"from js\")\n    require(\"console\").log(\"required\")\n    preloadLog(\"kept\")\n}\nprint(\"v2 after\")\n"),
    ];
    let (code, stdout, stderr, _home) = run_with_files_env(&files, &["pre.v2"], &[("NODE_OPTIONS", "--require=./preload.js")]);
    assert_eq!((code, stdout.as_str()), (Some(0), "v2 before\nfrom js\nrequired\nkept\nv2 after\n"), "{stderr}");
}

#[test]
fn a_blocks_console_is_nodes_with_the_users_frames() {
    // INTERNALS 14.4: the console blocks get keeps Node's members, and console.trace shows the
    // block's frames, not the adapter's (12.6).
    needs!("js");
    let src = "\
@js {
    console.log(typeof console.Console, typeof console.profile, typeof console.timeStamp)
    console.trace(\"here\", 1)
    console.group()
    console.trace(\"grouped\")
    console.groupEnd()
}
";
    let (code, stdout, stderr, _home) = run_with_files(&[("trace.v2", src)], &["trace.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "function function function\n"));
    assert!(stderr.starts_with("Trace: here 1\n    at ") && stderr.contains("trace.v2:3"), "{stderr}");
    // Through console.error, so inside a group it is indented like everything else.
    assert!(stderr.contains("\n  Trace: grouped\n      at "), "{stderr}");
    assert!(!stderr.contains("js.js") && !stderr.contains("node:"), "{stderr}");
}

#[test]
fn a_child_that_left_its_process_group_ends_with_the_run() {
    // INTERNALS 8.3: kill_tree also ends what is left in the worker's session; only `setsid`
    // detaches (DOCS 16).
    needs!("py");
    let src = "@py {\n    import subprocess, os\n    p = subprocess.Popen([\"sleep\", \"30\"], preexec_fn=os.setpgrp, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n    open(\"child.pid\", \"w\").write(str(p.pid))\n}\n";
    let start = Instant::now();
    let (code, _stdout, stderr, home) = run_with_files(&[("pgrp.v2", src)], &["pgrp.v2"]);
    assert!(start.elapsed() < Duration::from_secs(10), "the run waited for its child");
    assert_eq!(code, Some(0), "{stderr}");
    let pid: u32 = std::fs::read_to_string(home.0.join("child.pid")).unwrap().trim().parse().unwrap();
    let gone = Instant::now() + Duration::from_secs(2);
    while running(pid) {
        assert!(Instant::now() < gone, "the child {pid} outlived the run");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_blocks_failed_output_goes_with_its_io_error() {
    // INTERNALS 6.5, 9.9: what a block wrote after its first failed write goes too, so a caught
    // IOError ends well and an uncaught one is the only message.
    needs!("py");
    let block = "@py P {\n    def blk():\n        for i in range(1000):\n            print(\"p\" * 99)\n    @export { blk }\n}\nimport { blk } from P\n";
    for (end, want_code) in [("try {\n    blk()\n} catch e {\n    print(\"caught\", e.type, stderr: true)\n}\n", 0), ("blk()\n", 1)] {
        let home = home_with(&[("lines.v2", &format!("{block}{end}"))]);
        let (code, err) = on_a_full_disk(v2_command(&home.0).arg("lines.v2").current_dir(&home.0));
        assert_eq!(code, Some(want_code), "{err}");
        // Caught: nothing said; uncaught: the IOError alone.
        assert_eq!(err.matches("cannot write to stdout").count(), want_code as usize, "{err}");
    }
}

#[test]
fn a_loss_that_a_blocks_error_hid_is_reported_at_the_end() {
    // INTERNALS 6.5, 9.9: the block's own error wins over its failed write, so the program is
    // never told; the end of the run says it.
    needs!("py");
    let src = "let big = \"y\" * 100000\n@py(big) {\n    import sys\n    sys.stdout.write(big)\n    raise ValueError(\"block failed\")\n}\n";
    let home = home_with(&[("hidden.v2", src)]);
    let (code, err) = on_a_full_disk(v2_command(&home.0).arg("hidden.v2").current_dir(&home.0));
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("v2: cannot write to stdout") && err.contains("ValueError: block failed"), "{err}");
}

#[test]
fn js_blocks_cannot_reach_the_protocol_through_dev_stdout() {
    // INTERNALS 9.9: the js worker's protocol is on pipes of its own, so /dev/stdout is
    // the host's stderr and /dev/stdin its stdin, as for Python.
    needs!("js");
    let src = "\
print(\"start\")
@js {
    require(\"fs\").writeFileSync(\"/dev/stdout\", \"hello\\n\")
}
print(@js { require(\"fs\").readFileSync(\"/dev/stdin\", \"utf8\").length })
print(\"end\")
";
    let (code, stdout, stderr, _home) = run_with_files(&[("fds.v2", src)], &["fds.v2"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "start\n0\nend\n", "hello\n"));
}

#[test]
fn a_worker_writing_to_a_failing_stdout_is_an_io_error() {
    // INTERNALS 9.9: the write fails with no V2 expression waiting, so the IOError comes when the
    // block returns, catchable, and the worker is still there.
    needs!("py");
    let src = "\
func flood() {
    @py {
        for i in range(2000):
            print(\"x\" * 1000)
    }
}
try {
    flood()
    print(\"not reached: nothing failed\", stderr: true)
} catch e {
    print(\"caught\", e.type, e.message.index_of(\"cannot write to stdout\") >= 0, stderr: true)
}
print(@py { 1 + 1 }, stderr: true)
";
    let home = home_with(&[("flood.v2", src)]);
    let (_, err) = on_a_full_disk(v2_command(&home.0).arg("flood.v2").current_dir(&home.0));
    assert!(err.contains("caught IOError true\n2\n"), "{err}");
}

#[test]
fn a_failed_write_belongs_to_the_request_that_wrote_it() {
    // INTERNALS 9.9: not to a later request, and not to a nested one; an `err` wins over it.
    needs!("py", "js");
    let src = "\
func first() {
    @py {
        print(\"x\" * 100000)
        raise ValueError(\"boom\")
    }
}
try {
    first()
} catch e {
    print(\"A\", e.type, stderr: true)
}
print(\"B\", @py { 40 + 2 }, stderr: true)
@py {
    def go(f):
        print(\"x\" * 100000)
        return f()
    @export { go }
}
@js {
    function quiet() { return 5 }
    @export { quiet }
}
import { go } from @py
import { quiet } from @js
try {
    go(() => {
        print(\"C\", quiet(), stderr: true)
    })
    print(\"not reached\", stderr: true)
} catch e {
    print(\"D\", e.type, stderr: true)
}
";
    let home = home_with(&[("stale.v2", src)]);
    let (_, err) = on_a_full_disk(v2_command(&home.0).arg("stale.v2").current_dir(&home.0));
    assert!(err.contains("A ForeignError\nB 42\nC 5\nD IOError\n"), "{err}");
}

/// A .v2 file in an older encoding: what V2 says, which names iconv (2.1), with the code page of the
/// locale's language (`LC_ALL=C.UTF-8` here: cp1252).
const OLDER: &str = "file is not valid UTF-8: it may be in an older encoding, such as Windows-1252 or Latin-1: save it as UTF-8, as in iconv -f cp1252 -t utf-8 old.v2 > new.v2, then check the text";

/// An interrupted run (6.5): ended by the signal that came, so a shell stops a loop of v2 runs on
/// one Ctrl+C (shown as 128 + its number).
fn assert_interrupted(status: &std::process::ExitStatus, sig: i32, what: &str) {
    use std::os::unix::process::ExitStatusExt;
    assert_eq!((status.signal(), status.code()), (Some(sig), None), "{what}");
}

/// Interrupt `child` the way a terminal does: SIGINT.
fn interrupt(child: &Child) {
    signal(child.id(), libc::SIGINT);
}

/// Whether an engine that this test needs is here (`needs!`).
fn needs(tag: &str) -> bool {
    let available = engine_availability(&[tag.to_string()]).unwrap_or_else(|e| panic!("{e}"));
    if available[tag] {
        return true;
    }
    let required = std::env::var("V2_TEST_REQUIRE").unwrap_or_default();
    assert!(!required.split(',').any(|t| t.trim() == tag), "language {tag} not available, and V2_TEST_REQUIRE requires it");
    // Straight to stderr: libtest would swallow eprintln! output of a test that passes.
    let _ = writeln!(std::io::stderr(), "SKIP {} (language {tag} not available)", std::thread::current().name().unwrap_or_default());
    false
}

/// A fresh temp folder for one run: what `temp_dir()` gives v2 and its children (20.3).
fn with_temp(cmd: &mut Command, tmp: &Path) {
    std::fs::create_dir_all(tmp).unwrap();
    cmd.env("TMPDIR", tmp);
}

fn names_in(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
}

#[test]
fn the_adapters_folder_leaves_sys_path_under_a_symlinked_temp_folder() {
    // INTERNALS 9.3: Python resolves symlinks in sys.path[0], and the temp folder may be one; the
    // adapter's own folder still leaves sys.path, so a block's `import py` can't find the adapter.
    needs!("py");
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("real")).unwrap();
    std::os::unix::fs::symlink(home.0.join("real"), home.0.join("link")).unwrap();
    let src = "print(@py { import sys; any(p.rstrip('/').endswith('adapters') for p in sys.path) })\n";
    std::fs::write(home.0.join("main.v2"), src).unwrap();
    let link = home.0.join("link");
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[("TMPDIR", link.as_os_str())]);
    assert_eq!((code, stdout.as_str()), (Some(0), "false\n"), "{stderr}");
}

#[test]
fn python_finds_modules_next_to_the_script_then_in_the_project() {
    // DOCS 5 and 7, INTERNALS 9.3, 14.3: sys.path starts with the .v2 file's folder, then the
    // project root, also when PYTHONPATH lists the root after another folder; the adapter's own
    // folder is not on it; json.py and asyncio.py next to the script don't replace the adapter's
    // modules (an inherited PYTHONPATH is the user's own, 20.2); a function in a .py file next to
    // the script works with multiprocessing's spawn.
    needs!("py");
    let home = TempHome::new();
    let main = r#"@py {
    import os, sys, helper, rootmod
    here = os.path.dirname(__file__)
    root = os.path.dirname(here)
    print(helper.where(), rootmod.where())
    print(sys.path.index(here), sys.path.index(root), sys.path.index(os.environ["V2_OTHER"]) > 1)
    print(any(os.path.basename(p.rstrip("/\\")) == "adapters" for p in sys.path))
}
print(@py {
    async def f():
        return "awaited with the stdlib asyncio"
    f()
})
@py {
    import multiprocessing, helper
    with multiprocessing.get_context("spawn").Pool(2) as pool:
        print(pool.map(helper.square, [1, 2, 3]))
}
"#;
    let files = [
        ("proj/v2.toml", "# the project root
"),
        ("proj/rootmod.py", "def where():
    return 'root'
"),
        ("proj/sub/json.py", "raise ImportError('a project json.py replaced the adapter json')
"),
        ("proj/sub/asyncio.py", "raise ImportError('a project asyncio.py replaced the stdlib asyncio')
"),
        ("proj/sub/helper.py", "def where():
    return 'sub'

def square(x):
    return x * x
"),
        ("proj/sub/main.v2", main),
        ("other/placeholder.txt", ""),
    ];
    write_files(&home.0, &files);
    let (other, proj) = (real_path(&home.0.join("other")), real_path(&home.0.join("proj")));
    let stdout = ok(finish(v2_command(&home.0).arg(home.0.join("proj/sub/main.v2")).current_dir(&home.0).env("PYTHONPATH", format!("{other}:{proj}")).env("V2_OTHER", &other))).0;
    assert_eq!(stdout, "sub root
0 1 True
False
awaited with the stdlib asyncio
[1, 4, 9]
");
}

#[test]
fn every_exit_path_removes_the_run_dir() {
    // INTERNALS 20.3, ROADMAP 1.4: a run that started the py engine, whose adapter lives in the
    // run dir, removes it at a normal end, an uncaught error, exit() (also inside a callback
    // while Python waits), and after the worker crashed.
    needs!("py");
    let home = TempHome::new();
    let scripts = [
        ("end.v2", "@py { print(1) }\n", 0),
        ("throw.v2", "@py { print(1) }\nthrow \"boom\"\n", 1),
        ("exit.v2", "@py { print(1) }\nexit(4)\n", 4),
        ("foreign.v2", "@py { 1 / 0 }\n", 1),
        ("crash.v2", "@py { import os; os._exit(3) }\n", 1),
        ("callback_exit.v2", "@py(f: () => exit(5)) { f() }\nprint(\"not reached\")\n", 5),
    ];
    for (name, src, code) in scripts {
        std::fs::write(home.0.join(name), src).unwrap();
        let tmp = home.0.join(format!("tmp-{name}"));
        let mut cmd = v2_command(&home.0);
        with_temp(&mut cmd, &tmp);
        let (got, stdout, stderr) = finish(cmd.arg(name).current_dir(&home.0));
        assert_eq!(got, Some(code), "{name}: {stderr}");
        assert!(!stdout.contains("not reached"), "{name}");
        assert_eq!(names_in(&tmp), Vec::<String>::new(), "{name} left its run dir");
    }
}

#[test]
fn runs_started_together_keep_their_run_dirs() {
    // Round 20, INTERNALS 20.3: a run's sweep of leftovers removed the folder another run had just
    // made, which could look older than that run; runs started together with one temp folder all
    // succeed, and leave nothing behind.
    needs!("py");
    let home = home_with(&[("race.v2", "print(@py { \"ok\" })\n")]);
    let tmp = home.0.join("tmp");
    for round in 0..6 {
        let runs: Vec<Child> = (0..8)
            .map(|_| {
                let mut cmd = v2_command(&home.0);
                with_temp(&mut cmd, &tmp);
                start(cmd.arg("race.v2").current_dir(&home.0))
            })
            .collect();
        for child in runs {
            let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap();
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert_eq!((out.status.code(), stdout.as_ref()), (Some(0), "ok\n"), "round {round}: {}", String::from_utf8_lossy(&out.stderr));
        }
    }
    assert_eq!(names_in(&tmp), Vec::<String>::new(), "a run left its run dir");
}

/// Process `pid`'s state (`T`: stopped, `Z`: ended, not reaped yet) and its parent.
fn state(pid: u32) -> Option<(char, u32)> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut after = stat.rsplit(") ").next()?.split(' ');
    Some((after.next()?.parse().ok()?, after.next()?.parse().ok()?))
}

fn running(pid: u32) -> bool {
    state(pid).is_some_and(|s| s.0 != 'Z')
}

fn stopped(pid: u32) -> bool {
    state(pid).is_some_and(|s| s.0 == 'T')
}

/// Whether `v2` and its children do nothing but wait: every thread of theirs sleeps, ten looks in a row.
fn idle(v2: u32) -> bool {
    (0..10).all(|_| {
        std::thread::sleep(Duration::from_millis(10));
        let threads = std::iter::once(v2).chain(children(v2)).flat_map(|p| names_in(Path::new(&format!("/proc/{p}/task"))));
        threads.filter_map(|t| state(t.parse().unwrap())).all(|s| s.0 == 'S')
    })
}

fn children(pid: u32) -> Vec<u32> {
    names_in(Path::new("/proc")).iter().filter_map(|n| n.parse().ok()).filter(|&p| state(p).is_some_and(|s| s.1 == pid)).collect()
}

#[test]
fn ctrl_z_stops_the_workers_with_v2() {
    use std::os::unix::process::CommandExt;
    // INTERNALS 6.5: SIGTSTP (Ctrl+Z) stops v2 and its workers' process groups, as a shell's job
    // is stopped; SIGCONT (fg, bg) goes on with all of them.
    needs!("py");
    let src = "@py {\n    import os, time\n    open(\"worker.pid\", \"w\").write(str(os.getpid()))\n    with open(\"progress.txt\", \"w\") as f:\n        for i in range(40):\n            f.write(\"x\\n\")\n            f.flush()\n            time.sleep(0.05)\n}\nprint(\"done\")\n";
    let home = home_with(&[("busy.v2", src)]);
    let child = start(v2_command(&home.0).arg("busy.v2").current_dir(&home.0).process_group(0));
    let v2 = child.id();
    let worker = pid_in(&home.0.join("worker.pid"));
    signal(v2, libc::SIGTSTP);
    assert!(wait_until(5, || stopped(v2) && stopped(worker)), "v2 ({:?}) and its worker ({:?}) weren't both stopped", state(v2), state(worker));
    let lines = || std::fs::read_to_string(home.0.join("progress.txt")).map(|s| s.lines().count()).unwrap_or(0);
    let before = lines();
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(lines(), before, "the worker ran on while the job was stopped");
    signal(child.id(), libc::SIGCONT);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), "done\n".to_string()), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(lines(), 40);
}

/// 5.15 (9.8's untested paths): a panic in a copy of the program, whose memory native code may have written over, is an error
/// like any other end of a copy; the panic's own line (6.5) is there once.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_PANIC_COPY trigger exists in debug builds only")]
fn a_panic_in_a_parallel_copy_is_an_error_of_the_call() {
    let src = "print(\"before\")\ntry { print(parallel([1, 2, 3], x => { return x })) } catch e { print(e.type, e.message) }\nprint(\"after\")\n";
    let (code, out, err, _h) = run_with_files_env(&[("p.v2", src)], &["p.v2"], &[("V2_TEST_PANIC_COPY", "1")]);
    let want = "before\nError parallel(): the copy of the program running items[0] ended without its result (exit code 101)\nafter\n";
    assert_eq!((code, out.as_str()), (Some(0), want), "{err}");
    assert!(err.starts_with("v2: internal error: V2_TEST_PANIC_COPY is set (") && err.lines().count() == 1, "{err:?}");
}

/// 5.15: copies that get to a compiled block together build it once; the others wait for that build. So they do in the run
/// dir where there is no home folder for the cache, and nothing stays there (20.3).
#[test]
fn the_copies_of_parallel_build_a_block_once() {
    needs!("c");
    let home = home_with(&[
        ("cc.sh", "case \" $* \" in *' -shared '*) echo built >> \"${0%cc.sh}builds\"; sleep 0.5;; esac\nexec cc \"$@\"\n"),
        ("main.v2", "@c fast {\n    int twice(int n) { return n * 2; }\n    @export { twice }\n}\nimport { twice } from fast\nprint(parallel(range(6), n => twice(n), workers: 6))\n"),
    ]);
    write_files(&home.0, &[("v2.toml", &format!("[lang.c]\nprogram = [\"sh\", \"{}\"]\n", home.0.join("cc.sh").display()))]);
    let tmp = home.0.join("tmp");
    std::fs::create_dir(&tmp).unwrap();
    for env in [&[][..], &[("HOME", "/nonexistent".as_ref()), ("TMPDIR", tmp.as_os_str())]] {
        let (code, out, err) = run_in_home(&home.0, &["main.v2"], env);
        assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "[0, 2, 4, 6, 8, 10]\n", ""), "{env:?}");
        let builds = home.0.join("builds");
        assert_eq!(std::fs::read_to_string(&builds).unwrap(), "built\n", "{env:?}");
        std::fs::remove_file(&builds).unwrap();
    }
    assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 0);
}

/// 5.15: a copy waits for a build of its own program's, until that is over: not for another program's, not only until a
/// signal comes, and not for each other copy's when the block doesn't compile.
#[test]
fn a_copy_waits_for_the_build_of_its_own_program() {
    use std::os::unix::process::CommandExt;
    needs!("c");
    // `$GO`: a file that the compiler waits for, or `together`: all but the first wait for one more, 10 s at most.
    let cc = "case \" $* \" in *' -shared '*)
    echo built >> \"$BUILDS\"
    n=$(wc -l < \"$BUILDS\")
    if [ \"$GO\" = together ]; then
        i=0
        [ $n = 1 ] && sleep 0.5
        while [ $n -gt 1 ] && [ $(wc -l < \"$BUILDS\") -lt 3 ]; do
            i=$((i + 1)); [ $i = 500 ] && { echo alone >> \"$BUILDS\"; break; }
            sleep 0.02
        done
    else
        while [ ! -e \"$GO\" ]; do sleep 0.02; done
    fi;;
esac
exec cc \"$@\"
";
    let block = |name: &str, body: &str| format!("@c {name} {{\n    int {name}(int n) {{ return {body}; }}\n    @export {{ {name} }}\n}}\nimport {{ {name} }} from {name}\n");
    let home = home_with(&[
        ("cc.sh", cc),
        ("slow.v2", &(block("twice", "n * 2") + "print(parallel(range(6), n => twice(n), workers: 6))\n")),
        ("other.v2", &(block("thrice", "n * 3") + "print(parallel(range(3), n => thrice(n), workers: 3))\n")),
        ("bad.v2", &(block("wrong", "m * 4") + "print(parallel(range(6), n => { try { return wrong(n) } catch e { return e.type } }, workers: 6))\n")),
    ]);
    write_files(&home.0, &[("v2.toml", &format!("[lang.c]\nprogram = [\"sh\", \"{}\"]\n", home.0.join("cc.sh").display()))]);
    let run = |name: &str, go: &str| {
        let mut cmd = v2_command(&home.0);
        cmd.arg(format!("{name}.v2")).current_dir(&home.0).env("BUILDS", home.0.join(name)).env("GO", go).process_group(0);
        start(&mut cmd)
    };
    let builds = |name: &str| std::fs::read_to_string(home.0.join(name)).unwrap_or_default();
    let ends = |child: Child, want: &str| {
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap();
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref()), (Some(0), want), "{}", String::from_utf8_lossy(&out.stderr));
    };
    let (go, there) = (home.0.join("go"), home.0.join("cc.sh"));
    let slow = run("slow", go.to_str().unwrap());
    let v2 = slow.id();
    assert!(wait_until(60, || !builds("slow").is_empty()));
    ends(run("other", there.to_str().unwrap()), "[0, 3, 6]\n");
    let copies = children(v2);
    signal(v2, libc::SIGTSTP);
    assert!(wait_until(10, || stopped(v2) && copies.iter().all(|&c| stopped(c))), "not all stopped");
    signal(v2, libc::SIGCONT);
    assert!(wait_until(10, || !stopped(v2) && copies.iter().all(|&c| !stopped(c))), "not all go on");
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(&go, "").unwrap();
    ends(slow, "[0, 2, 4, 6, 8, 10]\n");
    assert_eq!(builds("slow"), "built\n");
    ends(run("bad", "together"), "[\"BuildError\", \"BuildError\", \"BuildError\", \"BuildError\", \"BuildError\", \"BuildError\"]\n");
    assert!(!builds("bad").contains("alone"), "{}", builds("bad"));
}

/// 5.15: what a thread of the native code's prints while a copy sends an item's result isn't lost: it comes with the next.
#[test]
fn what_a_thread_prints_in_a_copy_all_arrives() {
    needs!("c");
    let home = home_with(&[(
        "app.v2",
        "@c logger {
    #include <pthread.h>
    #include <stdio.h>
    #include <unistd.h>
    static volatile int n, on = 1;
    static pthread_t t;
    static void *logs(void *p) { while (on) { dprintf(1, \"line %d\\n\", n++); usleep(200); } return p; }
    int start(void) { return pthread_create(&t, 0, logs, 0); }
    int stop(void) { on = 0; pthread_join(t, 0); return n; }
    @export { start, stop }
}
import { start, stop } from logger
let results = parallel(range(30), i => {
    if i == 0 { start() }
    return i == 29 ? stop() : \"x\" * 1000000
}, workers: 1)
print(results[29], \"lines\")
",
    )]);
    let (code, stdout, stderr) = run_in_home(&home.0, &["app.v2"], &[]);
    let count = stdout.lines().count() - 1;
    let want: String = (0..count).map(|i| format!("line {i}\n")).chain([format!("{count} lines\n")]).collect();
    assert!(code == Some(0) && count > 10 && stdout == want, "{count} lines arrived, and at the end: {:?} {stderr}", stdout.lines().last());
}

/// 5.15, 6.5 (9.8's untested paths): Ctrl+Z (SIGTSTP) stops parallel's copies with v2, and
/// SIGCONT goes on with all of them: the results are a loop's.
#[test]
fn ctrl_z_stops_parallels_copies_with_v2() {
    use std::os::unix::process::CommandExt;
    let src = "func work(i) {\n    for k in 0..30 {\n        write_file(\"progress-${i}.txt\", \"x\\n\", append: true)\n        sleep(0.05)\n    }\n    return i * 2\n}\nprint(parallel([0, 1, 2, 3], work, workers: 4))\n";
    let home = home_with(&[("busy.v2", src)]);
    // The program `v2 build` makes of it (v2rt's own Ctrl+Z), then the run.
    for (_, mut cmd) in built_kinds(&home, "busy") {
        for i in 0..4 {
            let _ = std::fs::remove_file(home.0.join(format!("progress-{i}.txt")));
        }
        let child = start(cmd.current_dir(&home.0).process_group(0));
        let v2 = child.id();
        let lines = || (0..4).map(|i| std::fs::read_to_string(home.0.join(format!("progress-{i}.txt"))).map(|s| s.lines().count()).unwrap_or(0)).sum::<usize>();
        assert!(wait_until(30, || lines() >= 8), "the copies never started");
        signal(v2, libc::SIGTSTP);
        assert!(wait_until(5, || stopped(v2) && children(v2).into_iter().all(stopped)), "it and its copies weren't all stopped");
        let before = lines();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(lines(), before, "the copies ran on while the job was stopped");
        signal(child.id(), libc::SIGCONT);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap();
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), "[0, 2, 4, 6]\n".to_string()), "{}", String::from_utf8_lossy(&out.stderr));
        assert_eq!(lines(), 120);
    }
}

/// 6.5: Ctrl+Z also stops the programs that the copies run, and a copy that stops late, when V2
/// has gone on already, goes on too: each used to run on, or hang V2 after `fg`.
#[test]
fn ctrl_z_stops_what_parallels_copies_run() {
    use std::os::unix::process::CommandExt;
    let src = "func work(i) {\n    exec([\"sleep\", \"60\"])\n    return i * 2\n}\nprint(parallel([0, 1, 2], work, workers: 3))\n";
    let home = home_with(&[("busy.v2", src)]);
    for (kind, mut cmd) in built_kinds(&home, "busy") {
        let child = start(cmd.current_dir(&home.0).process_group(0));
        let v2 = child.id();
        let sleeps = || children(v2).into_iter().flat_map(children).collect::<Vec<_>>();
        // (Each a copy's own until its exec made it `sleep`.)
        let started = || sleeps().iter().filter(|p| std::fs::read_to_string(format!("/proc/{p}/comm")).is_ok_and(|c| c == "sleep\n")).count() == 3;
        assert!(wait_until(30, started), "{kind}: the copies never started");
        signal(v2, libc::SIGTSTP);
        let all = || [vec![v2], children(v2), sleeps()].concat().into_iter().map(|p| state(p).map_or('-', |s| s.0)).collect::<String>();
        assert!(wait_until(5, || all() == "TTTTTTT"), "{kind}: {}", all());
        signal(v2, libc::SIGCONT);
        assert!(wait_until(5, || !all().contains('T')), "{kind}: {}", all());
        signal(children(v2)[0], libc::SIGSTOP);
        sleeps().into_iter().for_each(|p| signal(p, libc::SIGKILL));
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap_or_else(|e| panic!("{kind}: {e}"));
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref()), (Some(0), "[0, 2, 4]\n"), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

/// 6.5: Ctrl+Z where no shell could go on with V2 (`ssh -t HOST v2 a.v2`) does nothing, as to any program there: it used
/// to stop V2 for good.
#[test]
fn ctrl_z_without_a_shell_doesnt_stop_v2() {
    let home = home_with(&[("a.v2", "print(\"start\")\nprint(exec([\"sleep\", \"1\"]).code)\nprint(\"end\")\n")]);
    for (kind, mut cmd) in built_kinds(&home, "a") {
        let mut pty = Pty::open(80, 24);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let (mut seen, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(20));
        assert!(pty.read_until(&mut seen, deadline, |s| find(s, b"start\r\n").is_some()), "{kind}: {}", String::from_utf8_lossy(&seen));
        pty.master.write_all(b"\x1a").unwrap();
        let status = pty.wait(&mut child, &mut seen, deadline);
        let seen = String::from_utf8_lossy(&seen);
        assert_eq!((status.and_then(|s| s.code()), seen.as_ref()), (Some(0), "start\r\n^Z0\r\nend\r\n"), "{kind}");
    }
    // Nor its workers: at SIGCONT Node's readline would forget its question.
    needs!("js");
    let ask = "print(\"got\", @js {\n    const rl = require(\"readline\").createInterface({ input: process.stdin, output: process.stdout })\n    new Promise((r) => rl.question(\"Name? \", (l) => { rl.close(); r(l) }))\n})\n";
    std::fs::write(home.0.join("ask.v2"), ask).unwrap();
    for (kind, mut cmd) in built_kinds(&home, "ask") {
        let mut pty = Pty::open(80, 24);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let (mut seen, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(20));
        assert!(pty.read_until(&mut seen, deadline, |s| find(s, b"Name? ").is_some()), "{kind}: {}", String::from_utf8_lossy(&seen));
        pty.master.write_all(b"\x1a").unwrap();
        // (It has gone out of raw mode, as for a stop.)
        assert!(wait_until(10, || pty.flags()[3] & libc::ICANON != 0), "{kind}");
        std::thread::sleep(Duration::from_millis(100));
        pty.master.write_all(b"ada\r").unwrap();
        let status = pty.wait(&mut child, &mut seen, deadline);
        assert!(status.is_some_and(|s| s.success()) && find(&seen, b"got ada").is_some(), "{kind}: {status:?}: {}", String::from_utf8_lossy(&seen).escape_debug());
    }
}

/// 8.7: the time that Ctrl+Z stops isn't the last second's: what a language still does goes on after `fg`.
#[test]
fn time_stopped_doesnt_count_toward_the_last_second() {
    use std::os::unix::process::CommandExt;
    needs!("js");
    let home = home_with(&[("a.v2", "@js { setTimeout(() => { console.log(\"timer done\") }, 600); 1 }\nwrite_file(\"ended\", \"\")\n")]);
    let child = start(v2_command(&home.0).arg("a.v2").current_dir(&home.0).process_group(0));
    let v2 = child.id();
    assert!(wait_until(30, || home.0.join("ended").exists()));
    std::thread::sleep(Duration::from_millis(100));
    signal(v2, libc::SIGTSTP);
    assert!(wait_until(5, || stopped(v2)), "{:?}", state(v2));
    std::thread::sleep(Duration::from_millis(1500));
    signal(v2, libc::SIGCONT);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref(), String::from_utf8_lossy(&out.stderr).as_ref()), (Some(0), "timer done\n", ""));
}

/// 5.15, 6.5: a copy that Ctrl+Z stopped late, when another one has failed, goes on to stop what it started.
#[test]
fn a_stopped_copy_still_ends_what_it_started() {
    let src = "func work(i) {\n    if i == 0 {\n        while !exists(\"fail\") { sleep(0.01) }\n        throw \"no\"\n    }\n    exec([\"sh\", \"-c\", \"sleep 60; true\"])\n}\ntry { parallel([0, 1], work, workers: 2) } catch e { print(e.message) }\n";
    let home = home_with(&[("a.v2", src)]);
    for (kind, mut cmd) in built_kinds(&home, "a") {
        let _ = std::fs::remove_file(home.0.join("fail"));
        let child = start(cmd.current_dir(&home.0));
        let v2 = child.id();
        // The copy that has a shell, which has a sleep.
        let sleep = || children(v2).into_iter().find_map(|c| children(c).into_iter().find_map(|sh| children(sh).first().map(|&s| (c, s))));
        assert!(wait_until(30, || sleep().is_some()), "{kind}: nothing started");
        let (copy, sleep) = sleep().unwrap();
        // (The other fails within 10 ms: V2 looks for a stopped one every 100 ms while it waits.)
        signal(copy, libc::SIGSTOP);
        std::fs::write(home.0.join("fail"), "").unwrap();
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap();
        let left = !wait_until(2, || !running(sleep));
        if left {
            signal(sleep, libc::SIGKILL);
        }
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref(), left), (Some(0), "no\n", false), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn time_stopped_doesnt_count_toward_call_timeout() {
    // INTERNALS 8.5: v2 stopped (SIGSTOP, which it can't see) for longer than call_timeout,
    // during calls that are quicker than it: the clock skips the time stopped, so no call times
    // out and the engine isn't killed.
    needs!("py");
    let home = home_with(&[("v2.toml", "[lang.py]\ncall_timeout = 1\n")]);
    let src = "@py t {\n    import time\n    def one():\n        time.sleep(0.4)\n        return \"ok\"\n    @export { one }\n}\nimport { one } from t\nfor i in 0..3 {\n    print(i, one())\n}\n";
    std::fs::write(home.0.join("tick.v2"), src).unwrap();
    let child = start(v2_command(&home.0).arg("tick.v2").current_dir(&home.0));
    std::thread::sleep(Duration::from_millis(600));
    signal(child.id(), libc::SIGSTOP);
    std::thread::sleep(Duration::from_millis(1500));
    signal(child.id(), libc::SIGCONT);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "0 ok\n1 ok\n2 ok\n", "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(out.status.code(), Some(0));
}

#[test]
fn an_interrupt_during_a_py_block_exits_130_and_cleans_up() {
    // R40 (INTERNALS 6.5, 8.3): SIGINT, and separately SIGTERM, while a @py block sleeps: exit 130
    // within 2 s, the worker is gone and the run dir is removed.
    needs!("py");
    let signals = [libc::SIGINT, libc::SIGTERM];
    for signal in signals {
        let src = "@py {\n    import os, time\n    open(\"worker.pid\", \"w\").write(str(os.getpid()))\n    time.sleep(30)\n}\nprint(\"not reached\")\n";
        let home = home_with(&[("sleepy.v2", src)]);
        let tmp = home.0.join("tmp");
        let mut cmd = v2_command(&home.0);
        cmd.arg("sleepy.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        with_temp(&mut cmd, &tmp);
        let child = cmd.spawn().expect("start v2");
        let pid = pid_in(&home.0.join("worker.pid"));
        let start = Instant::now();
        self::signal(child.id(), signal);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("v2 ended after the interrupt");
        assert_interrupted(&out.status, signal, &String::from_utf8_lossy(&out.stderr));
        assert!(start.elapsed() < Duration::from_secs(2), "signal {signal}: {:?}", start.elapsed());
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "signal {signal}: no output after an interrupt");
        assert!(wait_until(2, || !running(pid)), "signal {signal}: worker {pid} outlived the run");
        assert_eq!(names_in(&tmp), Vec::<String>::new(), "signal {signal}: the run dir was left");
    }
}

/// A pseudo-terminal: v2 gets the slave as its stdin, stdout, stderr and controlling
/// terminal; the test reads what it draws from the master and types into it.
struct Pty {
    master: std::fs::File,
    slave: std::fs::File,
}

impl Pty {
    /// A terminal of `columns` x `rows`.
    fn open(columns: u16, rows: u16) -> Pty {
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (-1, -1);
        let mut size = libc::winsize { ws_row: rows, ws_col: columns, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: openpty fills two descriptors; no name or settings are asked for.
        let r = unsafe { libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::addr_of_mut!(size)) };
        assert_eq!(r, 0, "openpty: {}", std::io::Error::last_os_error());
        for fd in [master, slave] {
            // SAFETY: a plain fcntl on a descriptor this function owns: other tests' children don't
            // inherit it.
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
        }
        // SAFETY: as above; reads of the master don't wait.
        unsafe { libc::fcntl(master, libc::F_SETFL, libc::fcntl(master, libc::F_GETFL) | libc::O_NONBLOCK) };
        // SAFETY: both descriptors are open, and the files own them from here on.
        unsafe { Pty { master: std::fs::File::from_raw_fd(master), slave: std::fs::File::from_raw_fd(slave) } }
    }

    /// `cmd` on the terminal, in a session of its own whose foreground job it is (as a shell starts
    /// a command), with SIGINT's default action, which a test runner may have set to ignored.
    fn attach(&self, cmd: &mut Command) {
        use std::os::unix::process::CommandExt;
        let end = || Stdio::from(self.slave.try_clone().expect("the terminal's slave"));
        cmd.stdin(end()).stdout(end()).stderr(end());
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                libc::signal(libc::SIGINT, libc::SIG_DFL);
                Ok(())
            });
        }
    }

    /// Read what is drawn into `seen` until `done` holds or `deadline` passes; whether it held.
    fn read_until(&mut self, seen: &mut Vec<u8>, deadline: Instant, done: impl Fn(&[u8]) -> bool) -> bool {
        let mut buf = [0u8; 4096];
        while !done(seen) {
            if Instant::now() > deadline {
                return false;
            }
            match self.master.read(&mut buf) {
                Ok(n) if n > 0 => seen.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(10)),
                _ => return done(seen),
            }
        }
        true
    }

    /// Whatever is drawn now, into `seen`, without waiting.
    fn drain(&mut self, seen: &mut Vec<u8>) {
        let mut buf = [0u8; 4096];
        while let Ok(n @ 1..) = self.master.read(&mut buf) {
            seen.extend_from_slice(&buf[..n]);
        }
    }

    /// Wait for `child` until `deadline`, reading what is drawn into `seen` meanwhile, so the child
    /// never waits for a full terminal. Past the deadline it is killed and reaped (`reap`): `None`.
    fn wait(&mut self, child: &mut Child, seen: &mut Vec<u8>, deadline: Instant) -> Option<std::process::ExitStatus> {
        loop {
            self.drain(seen);
            if let Some(status) = child.try_wait().unwrap() {
                return Some(status);
            }
            if Instant::now() > deadline {
                self.reap(child, seen);
                return None;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Kill `child` and reap it, reading what is drawn meanwhile (`wait`), for at most 10 s.
    fn reap(&mut self, child: &mut Child, seen: &mut Vec<u8>) {
        let _ = child.kill();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            self.drain(seen);
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The terminal's input, output, control and local flags, read through the master, which has the
    /// slave's settings.
    fn flags(&self) -> [libc::tcflag_t; 4] {
        use std::os::fd::AsRawFd;
        // SAFETY: tcgetattr fills a zeroed struct.
        let mut t: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::tcgetattr(self.master.as_raw_fd(), &mut t) }, 0, "tcgetattr: {}", std::io::Error::last_os_error());
        [t.c_iflag, t.c_oflag, t.c_cflag, t.c_lflag]
    }
}

#[test]
fn an_interrupt_gives_the_terminal_back() {
    // DOCS 19.1, INTERNALS 6.5 (round 22, L5): Ctrl+C while a block has turned the terminal's echo
    // off, or while a live display hides the cursor, stops the block before its own cleanup runs;
    // the terminal gets back the settings it had when v2 started, and the cursor is shown.
    let mut cases = vec![("v2", "print(\"\\x1b[?25l\", end: \"\")\nprint(\"ready\")\nwhile true {\n    sleep(0.05)\n}\n")];
    if needs("py") {
        let src = "@py {\n    import termios, time\n    a = termios.tcgetattr(2)\n    a[3] &= ~(termios.ECHO | termios.ICANON)\n    termios.tcsetattr(2, termios.TCSANOW, a)\n    print(\"\\x1b[?25l\", end=\"\")\n    print(\"ready\", flush=True)\n    time.sleep(30)\n}\n";
        cases.push(("py", src));
        // At a prompt of a block (9.9), which gave the terminal back itself if the program ended otherwise.
        cases.push(("py's getpass", "@py { import getpass; getpass.getpass(\"\\x1b[?25lready\") }\n"));
    }
    for (what, src) in cases {
        let home = home_with(&[("tty.v2", src)]);
        let mut pty = Pty::open(80, 24);
        let before = pty.flags();
        let mut cmd = v2_command(&home.0);
        cmd.arg("tty.v2").current_dir(&home.0);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().expect("start v2");
        let mut seen = Vec::new();
        let ready = pty.read_until(&mut seen, Instant::now() + Duration::from_secs(30), |s| find(s, b"ready").is_some());
        let changed = pty.flags();
        if !ready || (what != "v2" && changed[3] & libc::ECHO != 0) {
            pty.reap(&mut child, &mut seen);
            panic!("{what}: the program never got ready with echo off: {}", String::from_utf8_lossy(&seen).escape_debug());
        }
        // Ctrl+C, typed.
        pty.master.write_all(b"\x03").unwrap();
        let Some(status) = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(10)) else {
            panic!("{what}: v2 didn't stop on Ctrl+C");
        };
        let at = find(&seen, b"ready").unwrap();
        pty.read_until(&mut seen, Instant::now() + Duration::from_secs(2), |s| find(&s[at..], b"\x1b[?25h").is_some());
        let shown = String::from_utf8_lossy(&seen).escape_debug().to_string();
        assert_interrupted(&status, libc::SIGINT, &shown);
        assert!(find(&seen[at..], b"\x1b[?25h").is_some(), "{what}: the cursor wasn't shown again: {shown}");
        assert_eq!(pty.flags(), before, "{what}: the terminal's settings weren't put back: {shown}");
    }
}

#[test]
fn ctrl_c_leaves_a_pagers_terminal_mode_alone() {
    // DOCS 19.1, INTERNALS 6.5 (round 22, the review of L5): in `v2 x.v2 | less` Ctrl+C reaches the
    // whole pipeline, and the pager, still running, has the terminal in a mode of its own (no echo,
    // no line input): v2, whose stdout is the pipe, leaves it as it is and shows no cursor. The
    // pager here is a Python reader of v2's output that sets that mode once v2 has started, and a block has had raw mode (9.9).
    needs!("py", "js");
    let loops = |ends: &str| format!("let i = @js {{ process.stdin.setRawMode(true); process.stdin.{ends}; 0 }}\nwhile true {{\n    print(i)\n    i += 1\n    sleep(0.1)\n}}\n");
    let home = home_with(&[("off.v2", &loops("setRawMode(false)")), ("closed.v2", &loops("destroy()"))]);
    let pager = r#"import os, signal, subprocess, sys, termios
signal.signal(signal.SIGINT, lambda *a: None)  # as less, which handles Ctrl+C itself
v2 = subprocess.Popen(sys.argv[1:], stdout=subprocess.PIPE)
v2.stdout.readline()  # v2 has started and seen the terminal as it was
saved = termios.tcgetattr(0)
raw = termios.tcgetattr(0)
raw[3] &= ~(termios.ECHO | termios.ICANON)
termios.tcsetattr(0, termios.TCSANOW, raw)
os.write(1, b"ready\n")
v2.stdout.read()
rc = v2.wait()
a = termios.tcgetattr(0)
os.write(1, ("mode echo=%s icanon=%s v2=%s\n" % (bool(a[3] & termios.ECHO), bool(a[3] & termios.ICANON), rc)).encode())
termios.tcsetattr(0, termios.TCSANOW, saved)
"#;
    std::fs::write(home.0.join("pager.py"), pager).unwrap();
    for file in ["off.v2", "closed.v2"] {
        let mut pty = Pty::open(80, 24);
        let mut cmd = Command::new("python3");
        cmd.args(["pager.py", BIN, file]).current_dir(&home.0).env("HOME", &home.0).env_remove("VIRTUAL_ENV");
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().expect("start python3");
        drop(cmd);
        let mut seen = Vec::new();
        if !pty.read_until(&mut seen, Instant::now() + Duration::from_secs(30), |s| find(s, b"ready").is_some()) {
            pty.reap(&mut child, &mut seen);
            panic!("the pager never got ready: {}", String::from_utf8_lossy(&seen).escape_debug());
        }
        // Ctrl+C, typed: to the pager and v2 alike.
        pty.master.write_all(b"\x03").unwrap();
        if pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(10)).is_none() {
            panic!("the pager didn't end after v2 did: {}", String::from_utf8_lossy(&seen).escape_debug());
        }
        pty.read_until(&mut seen, Instant::now() + Duration::from_secs(2), |s| find(s, b"v2=").is_some_and(|i| s[i..].contains(&b'\n')));
        let shown = String::from_utf8_lossy(&seen).escape_debug().to_string();
        assert!(shown.contains("mode echo=False icanon=False v2=-2"), "{file}: {shown}");
        assert!(find(&seen, b"\x1b[?25h").is_none(), "v2 wrote to the pager's terminal: {file}: {shown}");
    }
}

/// 5.15: a copy that `parallel` stops as it starts, its stdout still the program's, doesn't put the terminal back.
#[test]
fn a_stopped_copy_leaves_the_terminal_alone() {
    needs!("c");
    const APP: &str = "for i in 0..40 {\n    try { parallel(range(8), x => { if x == 0 { throw \"one\" } }) } catch { }\n}\nprint(\"done\")\n";
    let home = home_with(&[("app.v2", APP)]);
    ok(run_in_home(&home.0, &["build", "app.v2"], &[]));
    for built in [false, true] {
        let mut cmd = if built { program_command(&home.0.join("app"), &home.0) } else { v2_command(&home.0) };
        if !built {
            cmd.arg("app.v2").current_dir(&home.0);
        }
        let mut pty = Pty::open(80, 24);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().expect("start the program");
        drop(cmd);
        let mut seen = Vec::new();
        let status = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(30));
        pty.drain(&mut seen);
        assert_eq!((status.and_then(|s| s.code()), String::from_utf8_lossy(&seen).as_ref()), (Some(0), "done\r\n"), "built: {built}");
    }
}

#[test]
fn ends_other_than_the_normal_one_show_the_cursor_again() {
    // DOCS 4.6, INTERNALS 6.5 (round 22, the second review, issue 3): a block that hid the cursor,
    // as a live display does, and never showed it again: after exit(n) from a callback, an uncaught
    // error, or a closed pipe on stderr, v2 (whose stdout is the terminal) shows it; after the
    // normal end it writes nothing of its own.
    needs!("py");
    let hide = "    print(\"\\x1b[?25l\", end=\"\", flush=True)\n";
    let cases = [
        ("exit(3)", format!("func stop() {{ exit(3) }}\n@py(stop) {{\n{hide}    stop()\n}}\nprint(\"not reached\")\n"), Some(3), false, true),
        ("an uncaught error", format!("@py {{\n{hide}    raise ValueError(\"boom\")\n}}\n"), Some(1), false, true),
        ("a closed stderr", format!("@py {{\n    import sys\n{hide}    while True:\n        print(\"x\", file=sys.stderr)\n}}\n"), Some(141), true, true),
        ("the normal end", format!("@py {{\n{hide}}}\nprint(\"end\")\n"), Some(0), false, false),
    ];
    for (what, src, code, closed_stderr, shown) in cases {
        let home = TempHome::new();
        std::fs::write(home.0.join("main.v2"), src).unwrap();
        let mut pty = Pty::open(80, 24);
        let mut cmd = v2_command(&home.0);
        cmd.arg("main.v2").current_dir(&home.0);
        pty.attach(&mut cmd);
        if closed_stderr {
            let (reader, writer) = std::io::pipe().expect("a pipe");
            drop(reader);
            cmd.stderr(writer);
        }
        let mut child = cmd.spawn().expect("start v2");
        drop(cmd);
        let mut seen = Vec::new();
        let Some(status) = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(60)) else {
            panic!("{what}: v2 didn't end");
        };
        let wait = Duration::from_millis(if shown { 2000 } else { 300 });
        pty.read_until(&mut seen, Instant::now() + wait, |s| find(s, b"\x1b[?25l").is_some_and(|i| find(&s[i..], b"\x1b[?25h").is_some()));
        let screen = String::from_utf8_lossy(&seen).escape_debug().to_string();
        assert_eq!(status.code(), code, "{what}: {screen}");
        let at = find(&seen, b"\x1b[?25l").unwrap_or_else(|| panic!("{what}: the block didn't hide the cursor: {screen}"));
        assert_eq!(find(&seen[at..], b"\x1b[?25h").is_some(), shown, "{what}: {screen}");
    }
}

#[test]
fn blocks_see_v2s_terminal() {
    // DOCS 4.6, INTERNALS 9.3 and 9.9 (round 22, L0-L2): a block's isatty answers, terminal sizes
    // and Node's tty methods are those of where V2 writes each stream: both on a 132 x 40 terminal;
    // both on one that gives no size (0 x 0, as in some containers: shutil has its 80 x 24 for it);
    // stdout to a file (`> out.txt`: no escape codes in it); stderr to a file (`2> e.log`: the
    // colors stay on the screen). tests/cross/terminal_answers.v2 is the program, and its .out the
    // answers with neither stream a terminal.
    needs!("py", "js");
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cross/terminal_answers.v2")).unwrap();
    let on_screen = |size: &str, py: &str, js: &str| format!("{py}\n{js}\n\x1b[2K\x1b[1Gbar {size} 8 true\n\x1b[32mok\x1b[39m\n{{ a: \x1b[33m1\x1b[39m }}\nend\n");
    let cases = [
        ("on the terminal", (132, 40), None, on_screen("132x40", "py True True True True (132, 40) (132, 40) (132, 40)", "js true true true true 132 40 132 function")),
        ("on one with no size", (0, 0), None, on_screen("0x0", "py True True True True (80, 24) (0, 0) (0, 0)", "js true true true true 0 0 0 function")),
        ("stdout to a file", (132, 40), Some("out.txt"), "py False True False True (80, 24) None (132, 40)\njs false true false true undefined undefined 132 undefined\nok\n{ a: 1 }\nend\n".to_string()),
        ("stderr to a file", (132, 40), Some("err.txt"), on_screen("132x40", "py True False True False (132, 40) (132, 40) None", "js true false true false 132 40 undefined function")),
    ];
    for (what, (columns, rows), file, want) in cases {
        let home = TempHome::new();
        std::fs::write(home.0.join("main.v2"), &src).unwrap();
        let mut pty = Pty::open(columns, rows);
        let mut cmd = v2_command(&home.0);
        cmd.arg("main.v2").current_dir(&home.0).env("TERM", "xterm-256color");
        // What else Node's color depth and shutil's size read.
        for var in ["COLUMNS", "LINES", "CI", "FORCE_COLOR", "NO_COLOR", "NODE_DISABLE_COLORS", "TMUX", "TERM_PROGRAM", "COLORTERM", "TEAMCITY_VERSION"] {
            cmd.env_remove(var);
        }
        pty.attach(&mut cmd);
        let redirected = file.map(|f| std::fs::File::create(home.0.join(f)).unwrap());
        match (file, &redirected) {
            (Some("out.txt"), Some(f)) => cmd.stdout(f.try_clone().unwrap()),
            (Some(_), Some(f)) => cmd.stderr(f.try_clone().unwrap()),
            _ => &mut cmd,
        };
        let mut child = cmd.spawn().expect("start v2");
        drop(cmd);
        let mut seen = Vec::new();
        let Some(status) = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(60)) else {
            panic!("{what}: v2 didn't end");
        };
        let wait = Duration::from_millis(if file == Some("out.txt") { 200 } else { 2000 });
        pty.read_until(&mut seen, Instant::now() + wait, |s| s.ends_with(b"end\r\n"));
        let screen = String::from_utf8_lossy(&seen).replace("\r\n", "\n");
        let read = |f: &str| std::fs::read_to_string(home.0.join(f)).unwrap();
        let (got, other) = match file {
            Some("out.txt") => (read("out.txt"), screen.clone()),
            Some(f) => (screen.clone(), read(f)),
            None => (screen.clone(), String::new()),
        };
        assert_eq!(status.code(), Some(0), "{what}: {}", other.escape_debug());
        assert_eq!(got, want, "{what}: {}", got.escape_debug());
        assert!(!other.contains("Error"), "{what}: {}", other.escape_debug());
    }
}

#[test]
fn a_projects_shutil_py_on_a_terminal() {
    // INTERNALS 9.9: stdout answers with a descriptor to Python's own get_terminal_size alone, not to
    // whatever module is named shutil: what a project's own wrote there would go to V2's stderr.
    needs!("py");
    let home = TempHome::new();
    write_files(&home.0, &[
        ("shutil.py", "import os, sys\ndef say(text):\n    os.write(sys.stdout.fileno(), text)\n"),
        ("main.v2", "@py {\n    import shutil\n    try:\n        shutil.say(b\"under V2\")\n    except OSError as e:\n        print(e)\n}\n"),
    ]);
    let mut pty = Pty::open(132, 40);
    let mut cmd = v2_command(&home.0);
    cmd.arg("main.v2").current_dir(&home.0);
    pty.attach(&mut cmd);
    let mut child = cmd.spawn().expect("start v2");
    drop(cmd);
    let mut seen = Vec::new();
    let status = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(60)).expect("v2 didn't end");
    pty.read_until(&mut seen, Instant::now() + Duration::from_secs(2), |s| s.ends_with(b"in a block\r\n"));
    assert_eq!(String::from_utf8_lossy(&seen), "fileno: a block has no terminal of its own: full-screen libraries such as curses can't run in a block\r\n");
    assert_eq!(status.code(), Some(0));
}

#[test]
fn input_without_echo_hides_what_is_typed() {
    // DOCS 3.11, INTERNALS 5.10 (round 22, L3): input(prompt, echo: false) on a terminal turns echo
    // off before the prompt and keeps line input; the line comes back as typed, and a line break
    // goes after it where the prompt went; the terminal's settings are back after Enter (the next
    // input() shows what is typed) and after Ctrl+C.
    let home = home_with(&[("ask.v2", "let pw = input(\"Password: \", echo: false)\nprint(\"got [${pw}]\")\nprint(\"name [${input(\"Name: \")}]\")\n"), ("stop.v2", "input(\"Password: \", echo: false)\nprint(\"not reached\")\n")]);
    for (file, typed) in [("ask.v2", "s3cret\n"), ("stop.v2", "\x03")] {
        let mut pty = Pty::open(80, 24);
        let before = pty.flags();
        let mut cmd = v2_command(&home.0);
        cmd.arg(file).current_dir(&home.0);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().expect("start v2");
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let stop = |pty: &mut Pty, child: &mut Child, why: &str, seen: &mut Vec<u8>| {
            pty.reap(child, seen);
            panic!("{file}: {why}: {}", String::from_utf8_lossy(seen).escape_debug());
        };
        if !pty.read_until(&mut seen, deadline, |s| find(s, b"Password: ").is_some()) {
            stop(&mut pty, &mut child, "no prompt", &mut seen);
        }
        let asking = pty.flags();
        if asking != [before[0], before[1], before[2], before[3] & !libc::ECHO] || asking[3] & libc::ICANON == 0 {
            stop(&mut pty, &mut child, &format!("echo isn't off alone while it waits ({before:?} became {asking:?})"), &mut seen);
        }
        pty.master.write_all(typed.as_bytes()).unwrap();
        let mut after = None;
        if file == "ask.v2" {
            if !pty.read_until(&mut seen, deadline, |s| find(s, b"Name: ").is_some()) {
                stop(&mut pty, &mut child, "no second prompt", &mut seen);
            }
            after = Some(pty.flags());
            pty.master.write_all(b"ada\n").unwrap();
        }
        let Some(status) = pty.wait(&mut child, &mut seen, deadline) else {
            panic!("{file}: v2 didn't end: {}", String::from_utf8_lossy(&seen).escape_debug());
        };
        // The last line, or after Ctrl+C the cursor shown again (6.5).
        let end: &[u8] = if file == "ask.v2" { b"name [ada]\r\n" } else { b"\x1b[?25h" };
        pty.read_until(&mut seen, Instant::now() + Duration::from_secs(2), |s| find(s, end).is_some());
        let shown = String::from_utf8_lossy(&seen).escape_debug().to_string();
        if file == "ask.v2" {
            assert!(status.success(), "{shown}");
            assert_eq!(after, Some(before), "the settings weren't back after Enter: {shown}");
            // Nothing typed shows but the second answer; v2's "\n" reaches the screen as "\r\n".
            assert_eq!(shown, "Password: \\r\\ngot [s3cret]\\r\\nName: ada\\r\\nname [ada]\\r\\n");
        } else {
            assert_interrupted(&status, libc::SIGINT, &shown);
            assert!(find(&seen, b"not reached").is_none(), "{shown}");
        }
        assert_eq!(pty.flags(), before, "{file}: the terminal's settings weren't put back: {shown}");
    }
}

#[test]
fn input_without_echo_gives_the_terminal_back_when_stdout_isnt_one() {
    // INTERNALS 5.10 and 6.5 (round 22, the review of L3): with stdin a terminal and stdout a file,
    // Ctrl+C at the password prompt puts the terminal's settings back, though v2's stdout isn't the
    // terminal (`TERMINAL_CHANGED`); with stdout a closed pipe the prompt can't be written: exit 141,
    // the settings put back first. The same for built programs, without blocks and with them (23.6,
    // 12.1.4's review: the closed pipe ended them with echo off; with blocks, input() turns echo
    // off through the runtime the program carries). The same for a block that waits for input with
    // settings of its own (9.9): Python's getpass, and a JavaScript one that prints meanwhile.
    needs!("py", "js");
    let stop = "input(\"Password: \", echo: false)\nprint(\"not reached\")\n";
    let getpass = "@py {\n    import getpass\n    print(\"Password: \", end=\"\")\n    getpass.getpass(\"\")\n}\nprint(\"not reached\")\n";
    let keys = "@js {\n    process.stdin.setRawMode(true).on(\"data\", () => {})\n    setTimeout(() => console.log(\"late\"), 300)\n    new Promise(() => {})\n}\nprint(\"not reached\")\n";
    let home = home_with(&[("stop.v2", stop), ("carried.v2", &format!("if false {{\n    @py {{\n        pass\n    }}\n}}\n{stop}")), ("getpass.v2", getpass), ("keys.v2", keys)]);
    for name in ["stop.v2", "carried.v2", "getpass.v2", "keys.v2"] {
        ok(build_in(&home.0, &home.0, &[name]));
    }
    let out = home.0.join("out.txt");
    let (to_file, closed) = ("stdout to a file", "stdout a closed pipe");
    let asks = ["stop", "carried", "getpass"].map(|p| (p, to_file));
    let ends = ["stop", "carried", "keys"].map(|p| (p, closed));
    for ((program, case), built) in asks.into_iter().chain(ends).flat_map(|r| [(r, false), (r, true)]) {
        let case = format!("{program}{}, {case}", if built { " built" } else { "" });
        let case = case.as_str();
        let mut pty = Pty::open(80, 24);
        let before = pty.flags();
        let mut cmd = if built { program_command(&home.0.join(program), &home.0) } else { v2_command(&home.0) };
        cmd.args((!built).then(|| format!("{program}.v2"))).current_dir(&home.0);
        pty.attach(&mut cmd);
        if case.ends_with("stdout to a file") {
            cmd.stdout(std::fs::File::create(&out).unwrap());
        } else {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            cmd.stdout(writer);
        }
        let mut child = cmd.spawn().expect("start v2");
        drop(cmd);
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut seen = Vec::new();
        let stop = |pty: &mut Pty, child: &mut Child, why: &str, seen: &mut Vec<u8>| {
            pty.reap(child, seen);
            panic!("{case}: {why}");
        };
        if case.ends_with("stdout to a file") {
            // The prompt is in the file and echo is off: v2 reads. (With getpass once Python has asked for a line, which is a
            // moment later: only then does V2 know that a block has changed the terminal.)
            while pty.flags()[3] & libc::ECHO != 0 || std::fs::read_to_string(&out).unwrap_or_default() != "Password: " {
                if Instant::now() > deadline {
                    stop(&mut pty, &mut child, "no prompt with echo off", &mut seen);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(wait_until(20, || idle(child.id())), "{case}: v2 doesn't wait");
            pty.master.write_all(b"\x03").unwrap();
        }
        let Some(status) = pty.wait(&mut child, &mut seen, deadline) else {
            panic!("{case}: v2 didn't end");
        };
        if case.ends_with("stdout to a file") {
            assert_interrupted(&status, libc::SIGINT, case);
        } else {
            assert_eq!(status.code(), Some(141), "{case}");
        }
        assert_eq!(pty.flags(), before, "{case}: the terminal's settings weren't put back");
    }
}

/// What a terminal got, without the escape sequences with which Node's readline draws its line (`ESC [ … letter`).
fn text_shown(seen: &[u8]) -> String {
    let after = |part: &str| part.trim_start_matches(|c: char| !c.is_ascii_alphabetic()).get(1..).unwrap_or("").to_string();
    let text = String::from_utf8_lossy(seen).split("\x1b[").enumerate().map(|(i, part)| if i == 0 { part.to_string() } else { after(part) }).collect::<String>();
    text.replace('\r', "")
}

#[test]
fn blocks_ask_on_a_terminal() {
    // DOCS 4.6, INTERNALS 9.9: each language's own way to ask, Python's password prompt among them, and Ctrl+D, which ends the
    // input of the one that asks and of nobody after it; lines typed before they are asked for; and single keys, of which one
    // block after the other takes one. A wait leaves nothing open in Node, which opens a terminal once more for each stream
    // over it.
    needs!("py", "js", "lua");
    let src = r#"
lang sh { run: "sh {file}" }
print("v2", input("V2? "))
print("py", @py { input("Python? ") })
print("js", @js {
    const rl = require("readline").createInterface({ input: process.stdin, output: process.stdout })
    const open = () => require("fs").readdirSync("/proc/self/fd").length
    const before = open()
    new Promise((r) => rl.question("JavaScript? ", (l) => { rl.close(); r([l, open() - before]) }))
})
@js {
    const ask = (q, then) => {
        const rl = require("readline").createInterface({ input: process.stdin, output: process.stdout })
        rl.question(q, (l) => { rl.close(); then(l) })
    }
    ask("First? ", (a) => ask("Then? ", (b) => console.log("both " + a + b)))
}
print("lua", @lua { io.write("Lua? "); return io.read() })
print("sh", @sh { printf "sh? " >&2; read a; echo "$a" })
print("secret", @py { import getpass; getpass.getpass("Password? ") })
print(@py {
    lines = []
    try:
        while True:
            lines.append(input("More? "))
    except EOFError:
        print()
    lines
})
print("v2", input("V2 again? "))
print(@py { input("Two? ") }, input())
print(@js {
    const rl = require("readline").createInterface({ input: process.stdin, output: process.stdout })
    new Promise((r) => rl.question("Three? ", (l) => { rl.close(); r(l) }))
}, input(), input())
let key = () => @js {
    require("readline").emitKeypressEvents(process.stdin)
    process.stdin.setRawMode(true)
    process.stdout.write("Key? ")
    new Promise((r) => process.stdin.once("keypress", (s, k) => { process.stdin.setRawMode(false); r(k.name) }))
}
print("keys", key(), key(), input("Last? "))
"#;
    let typed = [
        ("V2? ", "a\n"), ("Python? ", "b\n"), ("JavaScript? ", "c\n"), ("First? ", "p\n"), ("Then? ", "q\n"), ("Lua? ", "d\n"), ("sh? ", "e\n"), ("Password? ", "s3cret\n"),
        ("More? ", "one\n"), ("More? ", "\x04"), ("V2 again? ", "z\n"), ("Two? ", "x\ny\n"),
        ("Three? ", "k\rl\rm\r"), ("Key? ", "f"), ("Key? ", "\x1b[A"), ("Last? ", "g\n"),
    ];
    let want = "V2? a\nv2 a\nPython? b\npy b\nJavaScript? c\njs [\"c\", 0]\nFirst? p\nThen? q\nboth pq\nLua? d\nlua d\nsh? e\nsh e\nPassword? \nsecret s3cret\n\
                More? one\nMore? \n[\"one\"]\nV2 again? z\nv2 z\nTwo? x\ny\nx y\nThree? k\nk l m\nKey? Key? Last? g\nkeys f up g\n";
    let home = home_with(&[("ask.v2", src)]);
    ok(build_in(&home.0, &home.0, &["ask.v2"]));
    for built in [false, true] {
        let mut pty = Pty::open(80, 24);
        let before = pty.flags();
        let mut cmd = if built { program_command(&home.0.join("ask"), &home.0) } else { v2_command(&home.0) };
        cmd.args((!built).then_some("ask.v2")).current_dir(&home.0);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let (mut seen, mut from) = (Vec::new(), 0);
        let deadline = Instant::now() + Duration::from_secs(60);
        for (prompt, line) in typed {
            if !pty.read_until(&mut seen, deadline, |s| find(&s[from..], prompt.as_bytes()).is_some()) {
                pty.reap(&mut child, &mut seen);
                panic!("built: {built}: no prompt {prompt:?}: {}", String::from_utf8_lossy(&seen).escape_debug());
            }
            from += find(&seen[from..], prompt.as_bytes()).unwrap() + prompt.len();
            pty.master.write_all(line.as_bytes()).unwrap();
        }
        let status = pty.wait(&mut child, &mut seen, deadline);
        assert_eq!(text_shown(&seen), want, "built: {built}");
        assert!(status.is_some_and(|s| s.success()) && pty.flags() == before, "built: {built}: {status:?}");
    }
}

#[test]
fn pythons_debugger_asks_in_a_block() {
    // DOCS 4.6: `breakpoint()` stops at the line of the .v2 file, and takes its commands from standard input. (Python 3.13
    // stops at the call itself, older ones at the line after it.)
    needs!("py");
    let home = home_with(&[("debug.v2", "@py {\n    total = 1\n    breakpoint()\n    total += 1\n    print(\"total\", total)\n}\nprint(\"v2\", input())\n")]);
    let mut cmd = v2_command(&home.0);
    cmd.arg("debug.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = wait_with_timeout(cmd.spawn().unwrap(), b"total = 5\nc\nrest\n".to_vec(), Duration::from_secs(60)).unwrap();
    let (shown, err) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success() && shown.starts_with("> ") && ["debug.v2(3)", "debug.v2(4)"].iter().any(|at| shown.contains(at)), "{shown}{err}");
    assert!(shown.ends_with("(Pdb) (Pdb) total 6\nv2 rest\n"), "{shown}{err}");
}

#[test]
fn ctrl_c_at_readlines_prompt_stops_v2() {
    // INTERNALS 9.9: Ctrl+C is a key there, for which readline closes the prompt, and a script of Node's ends then. Without a
    // stop V2 would go on after a question with a callback, and would say of a Promise that it never settles. A library that
    // reads the keys itself (ora) makes a SIGINT of it, and Python's (click) a KeyboardInterrupt, also in a loop that catches
    // errors. A block's own ways to take it stay: `rl.on("SIGINT")`, a key, and a library's menu that closes its readline and
    // goes on (prompts, clack). It is none, but the signal, while an open readline asks for nothing. A process.exit() that
    // follows it in the block stops V2 too, and an error of the listener is the block's.
    needs!("js", "py");
    let rl = "const rl = require(\"readline\").createInterface({ input: process.stdin, output: process.stdout })";
    let callback = format!("@js {{\n    {rl}\n    rl.question(\"Name? \", () => rl.close())\n}}\nprint(\"goes on\")\n");
    let promise = format!("@js {{\n    {rl}\n    new Promise((r) => rl.question(\"Name? \", r))\n}}\nprint(\"goes on\")\n");
    let own = format!("@js {{\n    {rl}\n    rl.on(\"SIGINT\", () => console.log(\"not yet\")).question(\"Name? \", () => rl.close())\n}}\nprint(\"goes on\")\n");
    let key = "@js {\n    process.stdin.setRawMode(true).once(\"data\", (b) => { process.stdin.setRawMode(false); console.log(\"key \" + b[0]) })\n    process.stdout.write(\"Name? \")\n}\ntry {\n    @js { process.exit(7) }\n} catch e {\n    print(\"goes on\", e.data.exit_code)\n}\n";
    let cancel = format!("@js {{\n    {rl}\n    new Promise((r) => rl.on(\"SIGINT\", () => {{ rl.close(); r() }}).question(\"Name? \", r))\n}}\nprint(\"goes on\")\n");
    let busy = format!("@js {{\n    {rl}\n    rl.question(\"Name? \", () => console.log(\"busy\"))\n    new Promise((r) => setTimeout(r, 30000))\n}}\nprint(\"goes on\")\n");
    let library = "@js {\n    process.stdin.setRawMode(true).on(\"data\", (b) => { if (b[0] === 3) process.emit(\"SIGINT\") })\n    new Promise((r) => { console.log(\"Name? \"); setTimeout(r, 30000) })\n}\nprint(\"goes on\")\n";
    let given_up = format!("@js {{\n    {}\n    rl.question(\"Name? \", {{ signal: AbortSignal.timeout(100) }}).catch(() => console.log(\"busy\")).then(() => new Promise((r) => setTimeout(r, 30000)))\n}}\nprint(\"goes on\")\n", rl.replace("readline", "readline/promises"));
    // Node's own example of a small command line, "Tiny CLI".
    let tiny = "for i in 0..2 {\n    try {\n        @js {\n            const rl = require(\"readline\").createInterface({ input: process.stdin, output: process.stdout, prompt: \"Name? \" })\n            rl.prompt()\n            rl.on(\"line\", () => rl.prompt()).on(\"close\", () => process.exit(0))\n        }\n    } catch e {\n        print(\"goes on\")\n    }\n}\n";
    let click = "while true {\n    try {\n        @py {\n            import os, termios, tty\n            print(\"Name? \", end=\"\", flush=True)\n            before = termios.tcgetattr(0)\n            tty.setraw(0)\n            key = os.read(0, 1)\n            termios.tcsetattr(0, termios.TCSADRAIN, before)\n            if key == b\"\\x03\": raise KeyboardInterrupt\n        }\n    } catch e {\n        print(\"goes on\")\n    }\n}\n";
    let menu = |readline: &str, takes: &str| format!(
        "@js {{\n    const readline = require(\"readline\"), rl = readline.createInterface({{ input: process.stdin, {readline} }})\n\
         \x20   readline.emitKeypressEvents(process.stdin, rl)\n    process.stdin.setRawMode(true)\n    process.stdout.write(\"Name? \")\n\
         \x20   new Promise((r) => process.stdin.on(\"keypress\", function key(s, k) {{ {takes} }}))\n}}\nprint(\"goes on\")\n"
    );
    let exits = |takes: &str| format!(
        "@js ui {{\n    const pick = () => new Promise((r) => {{\n        require(\"readline\").emitKeypressEvents(process.stdin)\n\
         \x20       process.stdin.setRawMode(true).on(\"keypress\", (s, k) => {{ if (k.ctrl && k.name === \"c\") {takes}; r(k.name) }})\n\
         \x20       process.stdout.write(\"Name? \")\n    }})\n    @export pick\n}}\nimport pick from ui\npick()\nprint(\"goes on\")\n"
    );
    let bye = format!("@js {{\n    {rl}\n    new Promise((r) => rl.on(\"SIGINT\", () => process.exit(0)).question(\"Name? \", r))\n}}\nprint(\"goes on\")\n");
    // clack's spinner, and its way to end after a question that was cancelled.
    let spinner = |does: &str| format!("@js {{\n    {rl}\n    process.stdin.once(\"keypress\", () => {does})\n    new Promise((r) => {{ console.log(\"Name? \"); setTimeout(r, 3000) }})\n}}\nprint(\"goes on\")\n");
    let cancelled = "@js {\n    const ask = () => new Promise((r) => {\n        process.stdin.setRawMode(true).once(\"data\", (b) => { process.stdin.setRawMode(false).pause(); r(b[0]) })\n        process.stdout.write(\"Name? \")\n    });\n    (async () => { if (await ask() === 3) setTimeout(() => process.exit(0), 20) })().then(() => new Promise((r) => setTimeout(r, 3000)))\n}\nprint(\"goes on\")\n";
    let taken = "process.stdin.off(\"keypress\", key).setRawMode(false); rl.close(); console.log(\"key \" + k.sequence.charCodeAt()); r()";
    let home = home_with(&[
        ("callback.v2", &callback), ("promise.v2", &promise), ("busy.v2", &busy), ("library.v2", library), ("own.v2", &own), ("cancel.v2", &cancel), ("key.v2", key),
        ("given_up.v2", &given_up), ("tiny.v2", tiny), ("click.v2", click), ("menu.v2", &menu("", taken)), ("key_menu.v2", &menu("terminal: true", taken)), ("left_menu.v2", &menu("terminal: true", "")),
        ("exits.v2", &exits("process.exit()")), ("slip.v2", &exits("cleanUp()")), ("bye.v2", &bye), ("spinner.v2", &spinner("process.exit(0)")), ("spinner_slip.v2", &spinner("cleanUp()")), ("cancelled.v2", cancelled),
    ]);
    let names = ["callback", "promise", "busy", "library", "own", "cancel", "key", "given_up", "tiny", "click", "menu", "key_menu", "left_menu", "exits", "slip", "bye", "spinner", "spinner_slip", "cancelled"];
    for name in names {
        ok(build_in(&home.0, &home.0, &[&format!("{name}.v2")]));
        for built in [false, true] {
            let mut pty = Pty::open(80, 24);
            let before = pty.flags();
            let mut cmd = if built { program_command(&home.0.join(name), &home.0) } else { v2_command(&home.0) };
            cmd.args((!built).then(|| format!("{name}.v2"))).current_dir(&home.0);
            pty.attach(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            drop(cmd);
            let (mut seen, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(60));
            let mut typed = |pty: &mut Pty, prompt: &str, keys: &[u8]| {
                if !pty.read_until(&mut seen, deadline, |s| find(s, prompt.as_bytes()).is_some()) {
                    pty.reap(&mut child, &mut seen);
                    panic!("{name}, built: {built}: no {prompt:?}: {}", String::from_utf8_lossy(&seen).escape_debug());
                }
                pty.master.write_all(keys).unwrap();
            };
            let busy = ["busy", "given_up"].contains(&name);
            if busy {
                typed(&mut pty, if name == "busy" { "Name? " } else { "busy" }, if name == "busy" { b"Ada\r" } else { b"" });
                assert!(wait_until(20, || pty.flags()[3] & libc::ICANON != 0), "{name}, built: {built}: raw mode after the question");
            }
            typed(&mut pty, if busy { "busy" } else { "Name? " }, b"\x03");
            if name == "own" {
                typed(&mut pty, "not yet", b"Ada\n");
            }
            let status = pty.wait(&mut child, &mut seen, deadline);
            let shown = String::from_utf8_lossy(&seen);
            let status = status.unwrap_or_else(|| panic!("{name}, built: {built}: v2 didn't end: {}", shown.escape_debug()));
            if ["own", "cancel", "key", "menu", "key_menu"].contains(&name) {
                let a_key = shown.contains("key 3") == ["key", "menu", "key_menu"].contains(&name);
                assert!(status.success() && shown.contains("goes on") && a_key, "{name}, built: {built}: {status:?}: {}", shown.escape_debug());
            } else if ["slip", "spinner_slip"].contains(&name) {
                let told = shown.matches("ForeignError: ReferenceError: cleanUp is not defined").count();
                assert!(status.code() == Some(1) && told == 1 && !shown.contains("goes on"), "{name}, built: {built}: {status:?}: {}", shown.escape_debug());
            } else {
                assert_interrupted(&status, libc::SIGINT, name);
                assert!(!shown.contains("goes on") && !shown.contains("rror"), "{name}, built: {built}: {}", shown.escape_debug());
            }
            assert_eq!(pty.flags(), before, "{name}, built: {built}: the terminal's settings weren't put back");
        }
    }
}

#[test]
fn readlines_raw_mode_is_only_javascripts() {
    // INTERNALS 9.9: while an rl is open the terminal is in raw mode, in which Enter gives a \r, that ends no line, and Ctrl+C a
    // key. Whatever else runs has it as it was: V2's input(), also in a function that JavaScript calls, and Ctrl+C there.
    // It is in raw mode before a question shows: what a program types at once would show twice.
    needs!("js");
    let src = r#"
@js asker {
    const rl = require("readline/promises").createInterface({ input: process.stdin, output: process.stdout })
    const ask = (q) => {
        if (/[02468]\?/.test(q)) rl.pause()
        if (!/[147]\?/.test(q)) return rl.question(q)
        rl.setPrompt(q)
        rl.prompt()
        return new Promise((r) => rl.once("line", r))
    }
    const between = async (f) => [await rl.question("Three? "), f(), await rl.question("Five? ")]
    @export { ask, between }
}
import { ask, between } from asker
print([ask("One? "), input("Two? ")])
print(between(() => input("Four? ")))
for i in 0..100 { ask("More " + str(i) + "? ") }
input("Stop? ")
print("goes on")
"#;
    let home = home_with(&[("open.v2", src)]);
    ok(build_in(&home.0, &home.0, &["open.v2"]));
    for built in [false, true] {
        let mut pty = Pty::open(80, 24);
        let before = pty.flags();
        let mut cmd = if built { program_command(&home.0.join("open"), &home.0) } else { v2_command(&home.0) };
        cmd.args((!built).then_some("open.v2")).current_dir(&home.0);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let mut seen = String::new();
        let more: Vec<_> = (0..100).map(|i| format!("More {i}? ")).collect();
        let steps = [("One? ", "a\r"), ("Two? ", "b\r"), ("Three? ", "c\r"), ("Four? ", "d\r"), ("Five? ", "e\r")];
        for (prompt, keys) in steps.into_iter().chain(more.iter().map(|q| (q.as_str(), "x\r"))).chain([("Stop? ", "\x03")]) {
            read_to(&mut pty.master, &mut seen, prompt); // (which sees it at once; read_until sleeps between two looks)
            assert_eq!(pty.flags()[3] & libc::ICANON == 0, !["Two? ", "Four? ", "Stop? "].contains(&prompt), "built: {built}: raw at {prompt:?}");
            pty.master.write_all(keys.as_bytes()).unwrap();
        }
        let mut seen = seen.into_bytes();
        let status = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(60)).unwrap_or_else(|| panic!("built: {built}: v2 didn't end"));
        let shown = String::from_utf8_lossy(&seen);
        assert_interrupted(&status, libc::SIGINT, "at V2's prompt");
        for line in ["Two? b\r\n[\"a\", \"b\"]", "Four? d\r\n", "[\"c\", \"d\", \"e\"]"] {
            assert!(shown.contains(line), "built: {built}: no {line:?}: {}", shown.escape_debug());
        }
        assert!(!shown.contains("goes on") && !shown.contains("xx") && pty.flags() == before, "built: {built}: {}", shown.escape_debug());
    }
}

#[test]
fn what_is_typed_as_raw_mode_ends_is_a_line() {
    // INTERNALS 9.9: Enter gives a \r in raw mode, and one that comes before the terminal is back in its own mode ends no line
    // there: V2 would wait for another. A paste longer than the terminal's 4 KB, whose lines are V2's and readline's in turn;
    // and a line that is typed while raw mode ends, which a busy machine makes slow, as this program does.
    needs!("js");
    let ask = "() => new Promise((r) => {\n        const rl = require(\"readline\").createInterface({ input: process.stdin, output: process.stdout })\n        rl.question(\"One? \", (l) => { rl.close(); r(l) })\n    })";
    let paste = format!("@js asker {{\n    const ask = {ask}\n    @export ask\n}}\nimport ask from asker\nlet odd = 0\nfor i in 1..151 {{\n    if ask() != \"line ${{i}}, with some words\" {{ odd += 1 }}\n    if input() != \"line ${{i}} for V2, with more\" {{ odd += 1 }}\n}}\nprint(\"odd: ${{odd}}\")\n");
    let slow = format!(
        r#"
@js {{
    const tty = require("tty"), fs = require("fs")
    const own = new tty.ReadStream(fs.openSync("/proc/self/fd/0"))
    const its = Object.getPrototypeOf(own._handle), {{ setRawMode }} = its
    own.destroy()
    its.setRawMode = function (on) {{
        if (!on) {{
            fs.writeSync(2, "ends ")
            Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 300)
        }}
        return setRawMode.call(this, on)
    }}
}}
@js asker {{
    const ask = {ask}
    @export ask
}}
import ask from asker
print([ask(), input("Two? ")])
"#
    );
    let lines: String = (1..=150).map(|i| format!("line {i}, with some words\rline {i} for V2, with more\r")).collect();
    let home = home_with(&[("paste.v2", &paste), ("slow.v2", &slow)]);
    for (name, typed, want) in [("paste", vec![("One? ", lines.as_str())], "odd: 0\r\n"), ("slow", vec![("One? ", "ada\r"), ("ends ", "bob\r")], "[\"ada\", \"bob\"]\r\n")] {
        for (kind, mut cmd) in built_kinds(&home, name) {
            let mut pty = Pty::open(80, 24);
            let before = pty.flags();
            pty.attach(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            drop(cmd);
            let (mut seen, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(60));
            for (prompt, keys) in &typed {
                pty.read_until(&mut seen, deadline, |s| find(s, prompt.as_bytes()).is_some());
                let mut left = keys.as_bytes();
                while !left.is_empty() && Instant::now() < deadline {
                    match pty.master.write(left) {
                        Ok(n) => left = &left[n..],
                        Err(_) => std::thread::sleep(Duration::from_millis(1)), // (it is full)
                    }
                    pty.drain(&mut seen);
                }
            }
            let status = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(20));
            assert!(seen.ends_with(want.as_bytes()), "{name}, {kind}: {status:?}: {}", String::from_utf8_lossy(&seen[seen.len().saturating_sub(300)..]).escape_debug());
            assert!(status.is_some_and(|s| s.success()) && pty.flags() == before, "{name}, {kind}: {status:?}");
        }
    }
}

#[test]
fn a_block_that_asks_in_the_background_waits_for_the_foreground() {
    // INTERNALS 9.9: after Ctrl+Z and `bg`, or started with `&`, the terminal is the shell's, whose line editor has set it.
    // JavaScript that has an rl open sets no raw mode there, and when a block asks V2 stops until it is in front again, as at its
    // own prompt: a process in a session of its own isn't stopped for either, and would take what is typed for the shell. In the
    // end the terminal is as it was, whatever Node found there.
    needs!("js", "py");
    let readline = r#"
@js asker {
    const rl = require("readline").createInterface({ input: process.stdin, output: process.stdout })
    const busy = (ms) => { for (const end = Date.now() + ms; Date.now() < end;); }
    const ask = () => new Promise((r) => rl.question("Name? ", r))
    @export { ask, busy }
}
import { ask, busy } from asker
busy(0) // (Its worker is there.)
write_file("runs", "")
while !exists("bg") { busy(20) }
for i in 1..5 { busy(50) }
print("got", ask())
"#;
    let ends = readline.replace("print(\"got\", ask())\n", "");
    // One that starts in the background has the null device as fd 0, for what a block starts, and asks at V2's terminal.
    let late = readline.replace("busy(0) // (Its worker is there.)\n", "").replace("busy(20)", "sleep(0.02)").replace("for i in 1..5 { busy(50) }\n", "");
    let dies = late.replace("rl.question(\"Name? \", r)", "rl.question(\"Name? \", () => process.kill(process.pid, \"SIGKILL\"))");
    let dies = dies.replace("print(\"got\", ask())", "try { ask() } catch e { print(e.type) }");
    // And one that Ctrl+Z stops in raw mode can't leave that in the background, so it sets it anew afterwards.
    let raw = late.replace("    const busy", "    require(\"fs\").writeFileSync(\"runs\", \"\")\n    while (!require(\"fs\").existsSync(\"bg\"));\n    const busy");
    let raw = raw.replace("write_file(\"runs\", \"\")\nwhile !exists(\"bg\") { sleep(0.02) }\n", "");
    let python = "@py asker {\n    ask = lambda: input(\"Name? \")\n    @export { ask }\n}\nimport { ask } from asker\nwrite_file(\"runs\", \"\")\nwhile !exists(\"bg\") { sleep(0.02) }\nprint(\"got\", ask())\n";
    let shell = r#"import os, select, signal, sys, termios, time
signal.signal(signal.SIGTTOU, signal.SIG_IGN)
own = termios.tcgetattr(0)
pid = os.fork()
if pid == 0:
    os.setpgid(0, 0)
    if sys.argv[1] != "&":
        os.tcsetpgrp(0, os.getpid())
    signal.signal(signal.SIGTTOU, signal.SIG_DFL)
    os.execv(sys.argv[2], sys.argv[2:])
while not os.path.exists("runs") and os.waitpid(pid, os.WNOHANG)[0] == 0:
    time.sleep(0.001)
os.killpg(pid, signal.SIGTSTP)
_, status = os.waitpid(pid, os.WUNTRACED)
os.tcsetpgrp(0, os.getpgrp())
editor = termios.tcgetattr(0)
editor[3] = editor[3] & ~(termios.ECHO | termios.ICANON) | termios.ISIG
termios.tcsetattr(0, termios.TCSANOW, editor)
editor = termios.tcgetattr(0)
print("stopped:", os.WIFSTOPPED(status), flush=True)
select.select([0], [], [])
open("bg", "w").close()
os.killpg(pid, signal.SIGCONT)
same, ended = True, 0
while not ended:
    ended, status = os.waitpid(pid, os.WNOHANG | os.WUNTRACED)
    same &= termios.tcgetattr(0) == editor
    time.sleep(0.001)
print("as the line editor set it:", same, "asks:", os.WIFSTOPPED(status) and signal.Signals(os.WSTOPSIG(status)).name, flush=True)
print("the shell got", os.read(0, 100), flush=True)
termios.tcsetattr(0, termios.TCSANOW, own)
if os.WIFSTOPPED(status):
    print("fg", flush=True)
    os.tcsetpgrp(0, pid)
    os.killpg(pid, signal.SIGCONT)
    _, status = os.waitpid(pid, 0)
    os.tcsetpgrp(0, os.getpgrp())
print("ended", os.waitstatus_to_exitcode(status))
"#;
    let home = home_with(&[("readline.v2", readline), ("ends.v2", &ends), ("late.v2", &late), ("dies.v2", &dies), ("raw.v2", &raw), ("python.v2", python), ("shell.py", shell)]);
    let mut programs = Vec::new();
    for name in ["readline", "ends", "late", "dies", "raw", "python"] {
        ok(build_in(&home.0, &home.0, &[&format!("{name}.v2")]));
        programs.extend([(name, vec![BIN.to_string(), format!("{name}.v2")]), (name, vec![home.0.join(name).to_string_lossy().into_owned()])]);
    }
    for (name, program) in programs {
        let mut pty = Pty::open(80, 24);
        let before = pty.flags();
        let mut cmd = Command::new("python3");
        cmd.args(["shell.py", if ["late", "dies"].contains(&name) { "&" } else { "" }]).args(&program).current_dir(&home.0).env("HOME", &home.0).env_remove("VIRTUAL_ENV");
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let (mut seen, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(60));
        pty.read_until(&mut seen, deadline, |s| find(s, b"stopped: True\r\n").is_some());
        pty.master.write_all(b"typed\n").unwrap();
        if name != "ends" {
            pty.read_until(&mut seen, deadline, |s| find(s, b"fg\r\n").is_some());
            if name != "python" {
                assert!(wait_until(20, || pty.flags()[3] & libc::ICANON == 0), "{program:?}: readline has no raw mode: {}", text_shown(&seen));
            }
            pty.master.write_all(b"ada\r").unwrap();
        }
        let status = pty.wait(&mut child, &mut seen, deadline);
        pty.drain(&mut seen);
        for file in ["runs", "bg"] {
            std::fs::remove_file(home.0.join(file)).ok();
        }
        let (prompt, asks, then) = match name {
            "ends" => ("", "False", ""),
            "dies" => ("Name? ", "SIGTTOU", "fg\nada\nLangCrashError\n"),
            _ => ("Name? ", "SIGTTOU", "fg\nada\ngot ada\n"),
        };
        let want = format!("stopped: True\n{prompt}as the line editor set it: True asks: {asks}\nthe shell got b'typed\\n'\n{then}ended 0\n");
        assert_eq!(text_shown(&seen), want, "{program:?}: {status:?}");
        assert_eq!(pty.flags(), before, "{program:?}");
    }
}

#[test]
fn raw_mode_leaves_the_terminal_as_the_shell_has_set_it() {
    // INTERNALS 6.5, 9.9: however a program with raw mode ends, wherever its output goes, and whatever the shell does with it
    // meanwhile. The shell here is a script that puts nothing back, as ash; it has its line editor's settings while a job is
    // in the background.
    needs!("js");
    let begun = "@js { 1 }\nwrite_file(\"runs\", \"\")\nwhile !exists(\"fg\") { sleep(0.02) }\n";
    let rl = r#"const rl = require("readline").createInterface({ input: process.stdin, output: process.stderr, terminal: true })"#;
    // The worker begins in the background, and nothing has asked before `fg`.
    let asks = format!(
        r#"{begun}print("got", @js {{
    {rl}
    new Promise((r) => rl.question("Name? ", r))
}})
"#
    );
    // It is killed before it has asked; the output is a file's.
    let limit = format!(
        r#"{begun}try {{
    @js {{
        {rl}
        while (true);
    }}
}} catch e {{
    write_file("/dev/stderr", "Name? ")
    print(e.type, input())
}}
"#
    );
    // Its input is a file's, and `fg` comes while Node starts.
    let reads = "print(@js { require(\"fs\").readFileSync(0, \"utf8\").trim() })\n";
    // Nothing can stop it in the background, and what is typed there is the shell's.
    let behind = format!(
        r#"{begun}print("got", @js {{
    process.stderr.write("Name? ")
    new Promise((r) => process.stdin.once("data", (d) => r(String(d))).once("error", (e) => r(e.message)))
}})
"#
    );
    // Ctrl+Z comes once raw mode is on and before the question.
    let stopped = format!(
        r#"@js {{ 1 }}
print("got", @js {{
    {rl}
    const fs = require("fs")
    fs.writeFileSync("runs", "")
    while (!fs.existsSync("fg"));
    new Promise((r) => rl.question("Name? ", (l) => {{ rl.close(); r(l) }}))
}})
"#
    );
    // A block that has set it ends in the background: there is none after `fg`, nor after another Ctrl+Z, while nothing reads,
    // and there is when the next block sets it.
    let left = r#"@js {
    process.stdin.setRawMode(true)
    const fs = require("fs")
    fs.writeFileSync("runs", "")
    while (!fs.existsSync("bg"));
    1
}
write_file("ended", "")
while !exists("fg") { sleep(0.02) }
print(@js {
    const set = () => {
        process.stdin.setRawMode(true)
        return require("child_process").execSync("stty -a", { stdio: ["inherit", "pipe", "inherit"] }).includes("-icanon")
    }
    new Promise((r) => setTimeout(() => { process.stderr.write("Name? "); setTimeout(() => r(set()), 300) }, 20))
})
print("got", input())
"#;
    // It is set between two blocks, when V2 reads.
    let between = "@js { setImmediate(() => process.stdin.setRawMode(true)); 1 }\nsleep(0.2)\nprint(\"got\", input(\"Name? \"))\n";
    // The key Ctrl+C at a menu, as in `x=$(v2 menu.v2)`; and output whose reader has gone.
    let key = |then: &str| format!("@js {{\n    process.stdin.setRawMode(true)\n    process.stderr.write(\"Name? \")\n    new Promise((r) => process.stdin.once(\"data\", () => {{ {then} }}))\n}}\n");
    let (menu, gone) = (key("process.exit(130)"), key("console.log(\"x\"); setTimeout(r, 5000)"));
    // `shell.py HOW PROGRAM...`: `PROGRAM &` and `fg`, with a HOW of "&"; else in front.
    let shell = r#"import os, signal, sys, termios, time
signal.signal(signal.SIGTTOU, signal.SIG_IGN)
own = termios.tcgetattr(0)
editor = termios.tcgetattr(0)
editor[3] &= ~(termios.ECHO | termios.ICANON)
how, program = sys.argv[1].split(), sys.argv[2:]
def terminal(settings, group):
    termios.tcsetattr(0, termios.TCSANOW, settings)
    os.tcsetpgrp(0, group)
if "&" in how:
    terminal(editor, os.getpgrp())
pid = os.fork()
if pid == 0:
    os.setpgid(0, 0)
    if "&" not in how:
        os.tcsetpgrp(0, os.getpid())
    for s in (signal.SIGTTOU, signal.SIGTTIN):
        signal.signal(s, signal.SIG_IGN if "unstoppable" in how else signal.SIG_DFL)
    if "<" in how:
        os.dup2(os.open("in.txt", os.O_RDONLY), 0)
    if ">" in how:
        os.dup2(os.open("out.txt", os.O_WRONLY | os.O_CREAT | os.O_TRUNC), 1)
    if "|" in how:
        os.dup2(os.pipe()[1], 1)
    os.execv(program[0], program)
def comes(file):
    while not os.path.exists(file) and os.waitpid(pid, os.WNOHANG)[0] == 0:
        time.sleep(0.001)
def stop():
    os.killpg(pid, signal.SIGTSTP)
    os.waitpid(pid, os.WUNTRACED)
    terminal(editor, os.getpgrp())
def fg():
    terminal(own, pid)
    os.killpg(pid, signal.SIGCONT)
if "&" in how or "stop" in how:
    comes("runs")
if "stop" in how:
    stop()
if "bg" in how:
    os.killpg(pid, signal.SIGCONT)
    open("bg", "w").close()
    comes("ended")
    fg()
    stop()
if "stop" in how or "&" in how and "unstoppable" not in how:
    fg()
open("fg", "w").close()
_, status = os.waitpid(pid, 0)
os.tcsetpgrp(0, os.getpgrp())
if "unstoppable" in how:
    print("typed", os.read(0, 99))
    terminal(own, os.getpgrp())
if ">" in how:
    print(open("out.txt").read(), end="")
print("ended", os.waitstatus_to_exitcode(status))
"#;
    let home = home_with(&[
        ("asks.v2", &asks), ("limit.v2", &limit), ("reads.v2", reads), ("behind.v2", &behind), ("stopped.v2", &stopped), ("left.v2", left),
        ("between.v2", between), ("menu.v2", &menu), ("gone.v2", &gone), ("in.txt", "a file\n"), ("shell.py", shell),
        ("starts.js", "const fs = require(\"fs\")\nfs.writeFileSync(\"runs\", \"\")\nwhile (!fs.existsSync(\"fg\"));\n"),
    ]);
    // Whether raw mode is on at the prompt, and what is typed there.
    for (name, how, raw, typed, want) in [
        ("asks", "&", Some(true), "\x03", "Name? ended -2\n"),
        ("limit", "& >", Some(false), "ada\n", "Name? ada\nTimeoutError ada\nended 0\n"),
        ("reads", "& <", None, "", "a file\nended 0\n"),
        ("behind", "& unstoppable", None, "ada\n", "Name? got cannot read from stdin: Input/output error\ntyped b'ada\\n'\nended 0\n"),
        ("stopped", "stop", Some(true), "ada\r", "Name? ada\ngot ada\nended 0\n"),
        ("left", "stop bg", Some(false), "ada\r", "Name? ada\ntrue\ngot ada\nended 0\n"),
        ("between", "", Some(false), "ada\r", "Name? ada\ngot ada\nended 0\n"),
        ("menu", ">", Some(true), "\x03", "Name? ended -2\n"),
        ("gone", "|", Some(true), "a", "Name? ended 141\n"),
    ] {
        std::fs::write(home.0.join("v2.toml"), if name == "limit" { "[lang.js]\ncall_timeout = 2\n" } else { "" }).unwrap();
        ok(build_in(&home.0, &home.0, &[&format!("{name}.v2")]));
        for program in [vec![BIN.to_string(), format!("{name}.v2")], vec![home.0.join(name).to_string_lossy().into_owned()]] {
            let mut pty = Pty::open(80, 24);
            let before = pty.flags();
            let mut cmd = Command::new("python3");
            cmd.args(["shell.py", how]).args(&program).current_dir(&home.0).env("HOME", &home.0).env_remove("VIRTUAL_ENV");
            if name == "reads" {
                cmd.env("NODE_OPTIONS", "--require ./starts.js"); // (once Node has looked at the terminal, before js.js)
            }
            pty.attach(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            drop(cmd);
            let (mut seen, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(30));
            if !typed.is_empty() {
                pty.read_until(&mut seen, deadline, |s| find(s, b"Name? ").is_some());
                let is_raw = || pty.flags()[3] & libc::ICANON == 0;
                let right = raw.is_none_or(|raw| if raw { wait_until(5, is_raw) } else { !is_raw() });
                assert!(right, "{program:?}: raw mode isn't {raw:?}: {}", text_shown(&seen));
                pty.master.write_all(typed.as_bytes()).unwrap();
            }
            let status = pty.wait(&mut child, &mut seen, deadline);
            pty.drain(&mut seen);
            for file in ["runs", "bg", "ended", "fg"] {
                std::fs::remove_file(home.0.join(file)).ok();
            }
            assert_eq!(text_shown(&seen), want, "{program:?}: {status:?}");
            assert_eq!(pty.flags(), before, "{program:?}");
        }
    }
}

#[test]
fn a_prompt_that_is_stopped_gives_the_terminal_back() {
    // INTERNALS 9.9, 17.3: what is killed while it asks, by a time limit or otherwise, can't put back the settings that it, or a
    // program that it has started, changed (a password's echo, readline's raw mode). V2 does, for its own next prompt and for
    // the shell.
    needs!("py", "js");
    let asks = [
        ("program", "TimeoutError", "@sh { stty -echo; printf 'Secret? ' >&2; read a; stty echo }"),
        ("started", "TimeoutError", "@py { import subprocess; subprocess.run([\"sh\", \"-c\", \"stty -echo; printf 'Secret? ' >&2; read a; stty echo\"]) }"),
        ("getpass", "LangCrashError", "@py { import getpass, signal; signal.setitimer(signal.ITIMER_REAL, 0.5); getpass.getpass(\"Secret? \") }"),
        ("readline", "LangCrashError", "@js {\n        const rl = require(\"readline\").createInterface({ input: process.stdin, output: process.stdout })\n        setTimeout(() => process.kill(process.pid, \"SIGKILL\"), 500)\n        new Promise((r) => rl.question(\"Secret? \", r))\n    }"),
    ];
    let home = home_with(&[("v2.toml", "[lang.sh]\nrun = \"sh {file}\"\ncall_timeout = 0.5\n[lang.py]\ncall_timeout = 0.5\n")]);
    for (name, error, ask) in asks {
        std::fs::write(home.0.join(format!("{name}.v2")), format!("try {{\n    {ask}\n}} catch e {{\n    print(e.type)\n}}\nprint(\"v2\", input(\"Name? \"))\n")).unwrap();
        for (kind, mut cmd) in built_kinds(&home, name) {
            let mut pty = Pty::open(80, 24);
            let before = pty.flags();
            pty.attach(&mut cmd);
            let mut child = cmd.spawn().unwrap();
            drop(cmd);
            let (mut seen, deadline) = (Vec::new(), Instant::now() + Duration::from_secs(60));
            let mut hidden = false;
            while find(&seen, b"Name? ").is_none() && Instant::now() < deadline {
                pty.drain(&mut seen);
                hidden |= pty.flags()[3] & libc::ECHO == 0;
                std::thread::sleep(Duration::from_millis(5));
            }
            let asking = pty.flags();
            pty.master.write_all(b"ada\n").unwrap();
            let status = pty.wait(&mut child, &mut seen, deadline);
            assert_eq!(text_shown(&seen), format!("Secret? {error}\nName? ada\nv2 ada\n"), "{name}, {kind}: {status:?}");
            assert!(hidden && asking == before && pty.flags() == before, "{name}, {kind}: {hidden}, {before:?}, {asking:?}");
        }
    }
}

#[test]
fn what_a_background_job_starts_leaves_the_terminal_to_the_shell() {
    // INTERNALS 9.9, 17.3: in the background (`v2 x.v2 &`) a program, and what a block starts, would take what is typed for the
    // shell without being stopped, as each is in a session of its own: they read nothing.
    needs!("py");
    let src = r#"
lang sh { run: "sh {file}" }
print([@sh { cat }])
print(@py { import subprocess; subprocess.run(["cat"], stdout=subprocess.PIPE).stdout })
"#;
    let shell = r#"import os, signal, sys
pid = os.fork()
if pid == 0:
    os.setpgid(0, 0)
    os.execv(sys.argv[1], sys.argv[1:])
_, status = os.waitpid(pid, 0)
os.write(1, b"ended %d\n" % os.waitstatus_to_exitcode(status))
os.write(1, b"the shell got " + os.read(0, 100))
"#;
    let home = home_with(&[("back.v2", src), ("shell.py", shell)]);
    ok(build_in(&home.0, &home.0, &["back.v2"]));
    let built = home.0.join("back").to_string_lossy().into_owned();
    for program in [&[BIN, "back.v2"][..], &[&built]] {
        let mut pty = Pty::open(80, 24);
        let mut cmd = Command::new("python3");
        cmd.arg("shell.py").args(program).current_dir(&home.0).env("HOME", &home.0).env_remove("VIRTUAL_ENV");
        pty.attach(&mut cmd);
        pty.master.write_all(b"typed\n").unwrap();
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let mut seen = Vec::new();
        let status = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(60));
        pty.drain(&mut seen);
        let shown = String::from_utf8_lossy(&seen).replace("\r\n", "\n");
        assert_eq!(shown, "typed\n[\"\"]\nb\"\"\nended 0\nthe shell got typed\n", "{program:?}: {status:?}");
    }
}

#[test]
fn input_without_echo_and_job_control() {
    // DOCS 3.11, INTERNALS 5.10 and 6.5 (round 22, the review of L3): a Python stand-in for a shell
    // with job control runs v2 as a job. Ctrl+Z at the password prompt: echo is on while v2 is
    // stopped (dash leaves the terminal as it finds it), and off again once fg goes on with it (bash
    // puts its own settings back meanwhile), also after a bg in between. A prompt reached in the
    // background: v2 waits, stopped by SIGTTOU, before it reads the terminal's settings (it would
    // take the line editor's raw mode, and put it back at the end), and asks once in the foreground.
    // The same for a built program with blocks (23.6, 12.1.4's review: its input() turns echo off
    // through the runtime it carries, whose Ctrl+Z path knows about it). And for a block that asks
    // (9.9: getpass turns echo off itself, in a session of its own, where Ctrl+Z doesn't reach it).
    needs!("py");
    let ask = "let pw = input(\"Password: \", echo: false)\nprint(\"got [${pw}]\")\nprint(\"name [${input(\"Name: \")}]\")\n";
    let home = home_with(&[("ask.v2", ask)]);
    let mut programs = vec![vec![BIN.to_string(), "ask.v2".to_string()]];
    std::fs::write(home.0.join("carried.v2"), format!("if false {{\n    @py {{\n        pass\n    }}\n}}\n{ask}")).unwrap();
    ok(build_in(&home.0, &home.0, &["carried.v2"]));
    programs.push(vec![home.0.join("carried").to_string_lossy().into_owned()]);
    let ask = ask.replace("input(\"Password: \", echo: false)", "@py { import getpass; getpass.getpass(\"Password: \") }");
    std::fs::write(home.0.join("getpass.v2"), &ask).unwrap();
    ok(build_in(&home.0, &home.0, &["getpass.v2"]));
    programs.push(vec![BIN.to_string(), "getpass.v2".to_string()]);
    programs.push(vec![home.0.join("getpass").to_string_lossy().into_owned()]);
    // A program that turns echo off (17.3).
    let ask = ask.replace("@py { import getpass; getpass.getpass(\"Password: \") }", "@sh { stty -echo; printf 'Password: ' >&2; read a; stty echo; echo >&2; echo $a }");
    std::fs::write(home.0.join("sh-getpass.v2"), format!("lang sh {{ run: \"sh {{file}}\" }}\n{ask}")).unwrap();
    programs.push(vec![BIN.to_string(), "sh-getpass.v2".to_string()]);
    let shell = r#"import os, signal, sys, termios
case, argv = sys.argv[1], sys.argv[2:]
shell = termios.tcgetattr(0)
raw = termios.tcgetattr(0)
raw[3] &= ~(termios.ECHO | termios.ICANON)
signal.signal(signal.SIGTTOU, signal.SIG_IGN)  # a shell takes the terminal back without stopping

def say(text):
    os.write(1, (text + "\n").encode())

def flags():
    a = termios.tcgetattr(0)
    return "echo=%s icanon=%s" % (bool(a[3] & termios.ECHO), bool(a[3] & termios.ICANON))

def stopped():
    _, status = os.waitpid(pid, os.WUNTRACED)
    os.tcsetpgrp(0, os.getpgrp())
    if not os.WIFSTOPPED(status):
        say("not stopped: %s" % status)
        sys.exit(1)
    return signal.Signals(os.WSTOPSIG(status)).name

if case == "background":
    termios.tcsetattr(0, termios.TCSANOW, raw)  # the line editor's mode while a job runs in the background
pid = os.fork()
if pid == 0:
    os.setpgid(0, 0)
    if case != "background":
        os.tcsetpgrp(0, os.getpid())
    for s in (signal.SIGTTOU, signal.SIGTTIN, signal.SIGTSTP):
        signal.signal(s, signal.SIG_DFL)
    os.execv(argv[0], argv)
try:
    os.setpgid(pid, pid)
except OSError:
    pass
if case != "background":
    os.tcsetpgrp(0, pid)
say("stopped by %s, %s" % (stopped(), flags()))
if case == "ctrl_z then bg":
    termios.tcsetattr(0, termios.TCSANOW, raw)
    os.killpg(pid, signal.SIGCONT)  # bg: it goes on without the terminal
    stopped()
    say("stopped again")
termios.tcsetattr(0, termios.TCSANOW, shell)  # the settings bash gives a job it goes on with
say("fg")
os.tcsetpgrp(0, pid)
os.killpg(pid, signal.SIGCONT)
_, status = os.waitpid(pid, 0)
os.tcsetpgrp(0, os.getpgrp())
say("v2 ended %s, %s" % (os.waitstatus_to_exitcode(status), flags()))
"#;
    std::fs::write(home.0.join("shell.py"), shell).unwrap();
    let rest = "\r\ngot [s3cret]\r\nName: ada\r\nname [ada]\r\nv2 ended 0, echo=True icanon=True\r\n";
    let cases = [
        ("ctrl_z", format!("Password: stopped by SIGTSTP, echo=True icanon=True\r\nfg\r\n{rest}")),
        ("ctrl_z then bg", format!("Password: stopped by SIGTSTP, echo=True icanon=True\r\nstopped again\r\nfg\r\n{rest}")),
        ("background", format!("stopped by SIGTTOU, echo=False icanon=False\r\nfg\r\nPassword: {rest}")),
    ];
    for (program, (case, want)) in programs.iter().flat_map(|p| cases.iter().map(move |c| (p, c))) {
        let (case, want) = (*case, want.as_str());
        if case == "background" && program.iter().any(|p| p.contains("getpass")) {
            continue; // What a block starts there has no terminal: Python's getpass says so, and reads a line.
        }
        let mut pty = Pty::open(80, 24);
        let before = pty.flags();
        let mut cmd = Command::new("python3");
        cmd.args(["shell.py", case]).args(program).current_dir(&home.0).env("HOME", &home.0).env_remove("VIRTUAL_ENV");
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().expect("start python3");
        drop(cmd);
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        let stop = |pty: &mut Pty, child: &mut Child, why: &str, seen: &mut Vec<u8>| {
            pty.reap(child, seen);
            panic!("{program:?}, {case}: {why}: {}", String::from_utf8_lossy(seen).escape_debug());
        };
        if case != "background" {
            if !pty.read_until(&mut seen, deadline, |s| find(s, b"Password: ").is_some()) {
                stop(&mut pty, &mut child, "no prompt", &mut seen);
            }
            // Ctrl+Z, typed once V2 and what it runs only wait. (The prompt can show a moment before V2 knows that a block has
            // changed the terminal.)
            let v2 = children(child.id())[0];
            assert!(wait_until(20, || idle(v2)), "{program:?}, {case}: v2 doesn't wait");
            pty.master.write_all(b"\x1a").unwrap();
        }
        if !pty.read_until(&mut seen, deadline, |s| find(s, b"fg\r\n").is_some()) {
            stop(&mut pty, &mut child, "v2 never stopped", &mut seen);
        }
        let fg = find(&seen, b"fg\r\n").unwrap() + 4;
        // After fg echo goes off again (Ctrl+Z), or off at last (the background).
        while pty.flags()[3] & libc::ECHO != 0 {
            if Instant::now() > deadline {
                stop(&mut pty, &mut child, "echo didn't go off after fg", &mut seen);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let asking = pty.flags();
        if asking != [before[0], before[1], before[2], before[3] & !libc::ECHO] {
            stop(&mut pty, &mut child, &format!("echo isn't off alone after fg ({before:?} became {asking:?})"), &mut seen);
        }
        if case == "background" && !pty.read_until(&mut seen, deadline, |s| find(&s[fg..], b"Password: ").is_some()) {
            stop(&mut pty, &mut child, "no prompt after fg", &mut seen);
        }
        pty.master.write_all(b"s3cret\n").unwrap();
        if !pty.read_until(&mut seen, deadline, |s| find(&s[fg..], b"Name: ").is_some()) {
            stop(&mut pty, &mut child, "no second prompt", &mut seen);
        }
        pty.master.write_all(b"ada\n").unwrap();
        let Some(status) = pty.wait(&mut child, &mut seen, deadline) else {
            panic!("{case}: the shell didn't end: {}", String::from_utf8_lossy(&seen).escape_debug());
        };
        pty.read_until(&mut seen, Instant::now() + Duration::from_secs(2), |s| s.ends_with(b"icanon=True\r\n"));
        let shown = String::from_utf8_lossy(&seen).escape_debug().to_string();
        assert!(status.success(), "{case}: {shown}");
        assert_eq!(shown, want.escape_debug().to_string(), "{case}");
        assert_eq!(pty.flags(), before, "{case}: the terminal's settings weren't put back: {shown}");
    }
    // At readline's prompt Ctrl+Z is a key, for which Node stops its own process: that is V2, with its workers. And what dies in
    // raw mode, or ends by Ctrl+C, in a V2 that began in the background leaves the terminal as it was when V2 got it, not as the
    // line editor's.
    needs!("js");
    let ask = r#"
print("got", @js {
    const rl = require("readline").createInterface({ input: process.stdin, output: process.stdout })
    rl.on("SIGCONT", () => rl.prompt())
    new Promise((r) => rl.question("Name: ", (l) => { rl.close(); r(l) }))
})
"#;
    std::fs::write(home.0.join("readline.v2"), ask).unwrap();
    let dies = r#"
print("go", input())
try {
    @js {
        const rl = require("readline").createInterface({ input: process.stdin, output: process.stdout })
        rl.on("line", () => process.kill(process.pid, "SIGKILL"))
        new Promise((r) => rl.question("Name: ", () => process.kill(process.pid, "SIGKILL")))
    }
} catch e {
    print(e.type)
}
print("v2", input("Again: "))
"#;
    std::fs::write(home.0.join("dies.v2"), dies).unwrap();
    let ends = "lang sh { run: \"sh {file}\" }\nprint(\"go\", input())\n@sh { stty -echo; printf 'Name: ' >&2; sleep 10 }\n";
    std::fs::write(home.0.join("ends.v2"), ends).unwrap();
    let ctrl_z = [("Name: ", "\x1a"), ("stopped by SIGTSTP, echo=True icanon=True\r\nfg\r\n\x1b[1G\x1b[0JName: ", "ada\r"), ("got ada\r\nv2 ended 0, echo=True icanon=True\r\n", "")];
    let background = [("stopped by SIGTTIN, echo=False icanon=False\r\nfg\r\n", "1\r"), ("Name: ", "ada\r"), ("LangCrashError\r\nAgain: ", "bob\r"), ("bob\r\nv2 bob\r\nv2 ended 0, echo=True icanon=True\r\n", "")];
    let ctrl_c = [background[0], ("Name: ", "\x03"), ("v2 ended -2, echo=True icanon=True\r\n", "")];
    for (case, program, steps) in [("ctrl_z", "readline.v2", &ctrl_z[..]), ("background", "dies.v2", &background), ("background", "ends.v2", &ctrl_c)] {
        let mut pty = Pty::open(80, 24);
        let mut cmd = Command::new("python3");
        cmd.args(["shell.py", case, BIN, program]).current_dir(&home.0).env("HOME", &home.0);
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().expect("start python3");
        drop(cmd);
        let mut seen = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        for (text, typed) in steps {
            if !pty.read_until(&mut seen, deadline, |s| find(s, text.as_bytes()).is_some()) {
                pty.reap(&mut child, &mut seen);
                panic!("{case}: no {text:?}: {}", String::from_utf8_lossy(&seen).escape_debug());
            }
            pty.master.write_all(typed.as_bytes()).unwrap();
        }
        pty.wait(&mut child, &mut seen, deadline);
    }
}

#[test]
fn getpass_asks_only_where_standard_input_is_the_terminal() {
    // DOCS 4.6, INTERNALS 9.9: a worker has no terminal but V2's standard input. With data piped in, Python's getpass would
    // take the next line of that for the password, which it would show as it is typed: an error says what to do. In a V2
    // without a terminal, as in CI, it takes the next line with a warning, as in Python.
    needs!("py");
    let src = "for i in 0..2 {\n    try {\n        print(\"got\", @py(i) { import getpass, warnings; warnings.simplefilter([\"ignore\", \"default\"][i]); getpass.getpass() })\n    } catch e {\n        print(e.message)\n    }\n}\nprint(\"v2\", input())\n";
    let home = home_with(&[("ask.v2", src)]);
    ok(build_in(&home.0, &home.0, &["ask.v2"]));
    let built = home.0.join("ask").to_string_lossy().into_owned();
    for program in [&[BIN, "ask.v2"][..], &[&built]] {
        let piped = || {
            let mut cmd = program_command(Path::new("sh"), &home.0);
            cmd.args(["-c", "printf 'one\\ntwo\\n' | \"$0\" \"$@\""]).args(program).current_dir(&home.0);
            cmd
        };
        let (mut pty, mut cmd, mut seen) = (Pty::open(80, 24), piped(), Vec::new());
        pty.attach(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let status = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(60));
        let says = "getpass can't ask in a block when standard input isn't the terminal, or V2 began in the background: give the data in a file, or the password in an environment variable\n";
        assert_eq!(text_shown(&seen), format!("{says}{says}v2 one\n"), "{program:?}: {status:?}");
        let mut cmd = piped();
        // SAFETY: setsid is async-signal-safe, and touches only the child.
        unsafe { std::os::unix::process::CommandExt::pre_exec(&mut cmd, || if libc::setsid() < 0 { Err(std::io::Error::last_os_error()) } else { Ok(()) }) };
        let (out, err) = ok(finish(&mut cmd));
        assert_eq!(out, "got one\ngot two\nv2 null\n", "{program:?}");
        assert!(err.contains("Password input may be echoed"), "{program:?}: {err}");
    }
}

#[test]
fn a_script_marked_executable_runs_through_its_shebang_line() {
    // DOCS 3.1: `#!/usr/bin/env v2` first, `chmod +x`, then `./hello.v2 a b`. The kernel runs
    // env, env finds v2 on PATH and gives it the script's path, then the arguments.
    let home = TempHome::new();
    let script = home.0.join("hello.v2");
    std::fs::write(&script, "#!/usr/bin/env v2\nprint(\"hello\", args())\nprint(1 / 0)\n").unwrap();
    executable(&script);
    let bin_dir = Path::new(BIN).parent().unwrap();
    let out = Command::new("./hello.v2")
        .args(["a", "b"])
        .current_dir(&home.0)
        .env("HOME", &home.0)
        .env("PATH", format!("{}:/usr/bin:/bin", bin_dir.display()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(stdout, "hello [\"a\", \"b\"]\n", "stderr: {stderr}");
    // Line numbers stay the file's: the division is on line 3.
    assert!(stderr.starts_with("hello.v2:3:") && stderr.contains("division by zero"), "stderr: {stderr}");
    assert_eq!(out.status.code(), Some(1));
}

#[test]
fn the_docs_way_to_leave_a_job_running_returns_at_once() {
    // DOCS 2 (README until 2026-12-04; round 22, L4 and its review): its line for a job that outlives V2, run as written with
    // `job` a script that writes job.log 2 s later: exec returns at once (dash, Ubuntu's sh, held
    // exec's pipes while it waited for the job in the first line), and the job outlives V2 (under
    // load, `setsid -f` in a shell lost it: the shell ended, and exec's tree with it, before the
    // forked setsid had left that session; `setsid -w` waits until it has).
    let docs = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("DOCS.md")).unwrap();
    let flat = docs.split_whitespace().collect::<Vec<_>>().join(" ");
    let line = flat.split_once("to leave a job running, `").and_then(|(_, rest)| rest.split_once('`')).expect("DOCS 2's line for a job that outlives V2").0;
    let path = std::env::var_os("PATH").unwrap_or_default();
    if !std::env::split_paths(&path).any(|d| d.join("setsid").is_file()) {
        let _ = writeln!(std::io::stderr(), "SKIP the_docs_way_to_leave_a_job_running_returns_at_once (no setsid on PATH)");
        return;
    }
    let home = TempHome::new();
    let bin = home.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("job"), "#!/bin/sh\nsleep 2\necho alive\n").unwrap();
    executable(bin.join("job"));
    std::fs::write(home.0.join("main.v2"), format!("let t0 = time()\n{line}\nprint(time() - t0 < 1.5)\n")).unwrap();
    let mut dirs = vec![bin];
    dirs.extend(std::env::split_paths(&path));
    let (code, stdout, stderr) = finish(v2_command(&home.0).arg("main.v2").current_dir(&home.0).env("PATH", std::env::join_paths(dirs).unwrap()));
    assert_eq!((code, stdout.as_str()), (Some(0), "true\n"), "{line}: {stderr}");
    assert!(wait_until(10, || std::fs::read_to_string(home.0.join("job.log")).is_ok_and(|s| s == "alive\n")), "{line}: the job didn't outlive V2");
}

#[test]
fn an_interrupt_still_writes_what_was_printed() {
    // INTERNALS 6.5: output into a pipe or a file waits in `Out`; an interrupt writes it out
    // before the run ends, the program's own and a block's.
    let cases = [
        ("print(\"before\")\nlet n = 0\nwhile true { n += 1 }\n", "before\n", None),
        (
            "print(\"before\")\n@py {\n    import time\n    print(\"from py\", flush=True)\n    open(\"ready\", \"w\").write(\"1\")\n    time.sleep(30)\n}\n",
            "before\nfrom py\n",
            Some("py"),
        ),
        // JavaScript has no flush: a line that doesn't end goes out at once (9.9).
        (
            "@js {\n    process.stdout.write(\"partial \")\n    require(\"fs\").writeFileSync(\"ready\", \"1\")\n    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 30000)\n}\n",
            "partial ",
            Some("js"),
        ),
    ];
    for (src, want, engine) in cases {
        if engine.is_some_and(|tag| !needs(tag)) {
            continue;
        }
        let home = TempHome::new();
        std::fs::write(home.0.join("printed.v2"), src).unwrap();
        let mut cmd = v2_command(&home.0);
        cmd.arg("printed.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = cmd.spawn().expect("start v2");
        assert!(wait_until(30, || engine.is_none() || home.0.join("ready").exists()), "the block never started");
        std::thread::sleep(Duration::from_millis(500));
        interrupt(&child);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("v2 ended after the interrupt");
        assert_interrupted(&out.status, libc::SIGINT, "");
        assert_eq!(String::from_utf8_lossy(&out.stdout), want);
    }
}

#[test]
fn an_interrupt_as_the_run_ends_still_exits_130() {
    // INTERNALS 6.5: once INTERRUPTED is set the interpreter runs no catch or finally and prints
    // no diagnostic, and a run that ends before the watchdog's next wake (up to 100 ms)
    // still exits 130. The watchdog wakes on a 100 ms grid from startup, so the signal goes
    // half a tick after v2 shows its prompt, and end of input follows 10 ms later: the run
    // ends long before the watchdog's next wake.
    let home = TempHome::new();
    let scripts = [
        // reaches catch and finally (exec_try)
        ("late_try.v2", "try {\n    let x = input(\"> \")\n    print(x.trim())\n} catch e {\n    print(\"catch ran\")\n} finally {\n    print(\"finally ran\")\n}\n"),
        // ends normally (main's check after the interpreter thread returns)
        ("late_end.v2", "let x = input(\"> \")\n"),
        // ends with an uncaught error (no diagnostic)
        ("late_diag.v2", "print(input(\"> \").trim())\n"),
    ];
    for (name, src) in scripts {
        std::fs::write(home.0.join(name), src).unwrap();
        for _ in 0..5 {
            let mut child = v2_command(&home.0)
                .arg(name)
                .current_dir(&home.0)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("start v2");
            let stdin = child.stdin.take();
            let mut out = child.stdout.take().unwrap();
            let mut prompt = [0u8; 2];
            out.read_exact(&mut prompt).expect("the prompt");
            child.stdout = Some(out);
            std::thread::sleep(Duration::from_millis(50));
            interrupt(&child);
            std::thread::sleep(Duration::from_millis(10));
            drop(stdin); // end of input: input() returns null and the run ends at once
            let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("v2 ended");
            let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert_interrupted(&out.status, libc::SIGINT, &format!("{name}: stdout {stdout:?} stderr {stderr:?}"));
            assert!(stdout.is_empty() && stderr.is_empty(), "{name}: stdout {stdout:?} stderr {stderr:?}");
        }
    }
}

/// A stdout that fails every write with an error other than a closed pipe, which stops the run
/// quietly instead (6.5): the IOError rules of 6.5 and 9.9 for every other failure. A full device.
fn failing_stdout() -> Stdio {
    Stdio::from(std::fs::OpenOptions::new().write(true).open("/dev/full").expect("/dev/full"))
}

/// `v2 ARGS` in `dir` with stdout (or stderr) on a pipe whose reader is already gone; returns
/// the exit code and the other stream.
fn run_with_a_closed_stream(home: &Path, args: &[&str], close_stdout: bool) -> (Option<i32>, String) {
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let mut cmd = v2_command(home);
    cmd.args(args).current_dir(home).stdin(Stdio::null());
    if close_stdout {
        cmd.stdout(writer).stderr(Stdio::piped());
    } else {
        cmd.stdout(Stdio::piped()).stderr(writer);
    }
    let child = cmd.spawn().expect("start v2");
    drop(cmd);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    let other = if close_stdout { out.stderr } else { out.stdout };
    (out.status.code(), String::from_utf8_lossy(&other).into_owned())
}

#[test]
fn a_closed_stdout_or_stderr_never_panics() {
    // INTERNALS 6.5 and 19.1: 101 is a V2 bug and an abort is a crash. A diagnostic or summary
    // that can't be written is dropped; the exit code is the one the run would have had.
    let home = TempHome::new();
    let d = &home.0;
    std::fs::write(d.join("quiet.v2"), "let x = 1\n").unwrap();
    std::fs::write(d.join("bad.v2"), "break\n").unwrap();
    std::fs::write(d.join("throw.v2"), "throw \"boom\"\n").unwrap();
    std::fs::write(d.join("rec.v2"), "func f(n) { return f(n + 1) }\nf(0)\n").unwrap();
    std::fs::write(d.join("small.v2"), "print(\"hello\")\n").unwrap();
    std::fs::write(d.join("exit3.v2"), "print(\"hello\")\nexit(3)\n").unwrap();
    std::fs::create_dir_all(d.join("cfg")).unwrap();
    std::fs::write(d.join("cfg/v2.toml"), "[lang.py\n").unwrap();
    std::fs::write(d.join("cfg/main.v2"), "let x = 1\n").unwrap();
    for (args, code) in [
        (&["check", "quiet.v2"][..], 0),
        (&["check", "bad.v2"][..], 1),
        (&["--version"][..], 0),
        (&["--help"][..], 0),
    ] {
        let (got, stderr) = run_with_a_closed_stream(d, args, true);
        assert_eq!(got, Some(code), "stdout closed, args {args:?}: {stderr}");
        assert!(!stderr.contains("internal error") && !stderr.contains("panicked"), "args {args:?}: {stderr}");
    }
    // Program output whose reader went away by the end of the run: nothing said, and exit 0
    // becomes 141; another code is kept (6.5).
    let (got, stderr) = run_with_a_closed_stream(d, &["small.v2"], true);
    assert_eq!((got, stderr.as_str()), (Some(141), ""));
    let (got, stderr) = run_with_a_closed_stream(d, &["exit3.v2"], true);
    assert_eq!(got, Some(3), "{stderr}");
    for (args, code) in [
        (&["throw.v2"][..], 1),
        (&["bad.v2"][..], 1),
        (&["rec.v2"][..], 1),
        (&["missing.v2"][..], 2),
        (&["cfg/main.v2"][..], 2),
        (&["check", "bad.v2"][..], 1),
        (&["--bogus"][..], 2),
        (&[][..], 2),
    ] {
        let (got, _) = run_with_a_closed_stream(d, args, false);
        assert_eq!(got, Some(code), "stderr closed, args {args:?}");
    }
}

#[test]
fn check_finds_names_nothing_declares() {
    // INTERNALS 19.3 step 3: each use of a name no scope declares is the NameError a run would
    // raise there, with the run's text; a run still goes as far as it goes (none of these is
    // reached).
    let main = "let total = 0
@py tools {
    def first(xs):
        return xs[0]
    @export { first }
}
func count_up(n) {
    if n > 100 {
        print(totl, step)
    }
    let steps = n
    return steps
}
if total > 0 {
    print(True)
    for i in 0..3 {
        let summe = i
    }
    print(summe)
    totl = 1
    print(first([1]))
    print(later_nam)
}
print(\"ran\", count_up(1))
let later_name = 5
";
    let files = [("main.v2", main)];
    let (code, stdout, stderr) = run_in_project(&files, ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 1 file, 7 errors\n"), "{stderr}");
    let order = [
        // In a function, every top-level name counts as declared.
        "main.v2:9:15: NameError: 'totl' is not declared — did you mean 'total'?",
        // A local declared further on isn't offered, as a run wouldn't have it yet.
        "main.v2:9:21: NameError: 'step' is not declared\n",
        "main.v2:15:11: NameError: 'True' is not declared — V2 writes true",
        "main.v2:19:11: NameError: 'summe' is not declared here: its let on line 17 is inside the for loop, so it exists only there — declare it with let before the for loop, and change it inside with summe = …",
        "main.v2:20:5: NameError: 'totl' is not declared — did you mean 'total'? (or declare it with let)",
        "main.v2:21:11: NameError: 'first' is not declared — block 'tools' exports it: add import first from tools",
        // At the top level, a name declared after the use is further on.
        "main.v2:22:11: NameError: 'later_nam' is not declared — did you mean 'later_name'? (its let is on line 25, further on)",
    ];
    in_order(&stderr, &order);
    // The run never reaches them.
    let (code, stdout, stderr) = run_in_project(&files, ".", &["main.v2"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "ran 1\n", ""));
    // What a run has there (the review of 5.3): not a let's own name in its value; in a default,
    // the earlier parameters only, not the body's funcs; in a nested function, every name of the
    // function around it, as when it is called; a name further on is offered once, in its order.
    let main = "let total = totl + 1
func f(y = yy, x = 1) {
    return y
}
func g(a = helpr) {
    func helper() {
        return 1
    }
    return a
}
func outer() {
    func inner() {
        return valu
    }
    let value = 5
    return inner()
}
print(x2)
let x = 1
let w2 = 2
";
    let (code, stdout, stderr) = run_in_project(&[("main.v2", main)], ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 1 file, 5 errors\n"), "{stderr}");
    let order = [
        "main.v2:1:13: NameError: 'totl' is not declared — did you mean 'total'? (its let is on line 1, further on)\n",
        "main.v2:2:12: NameError: 'yy' is not declared\n",
        "main.v2:5:12: NameError: 'helpr' is not declared\n",
        "main.v2:13:16: NameError: 'valu' is not declared — did you mean 'value'?\n",
        "main.v2:18:7: NameError: 'x2' is not declared — did you mean 'x'? (its let is on line 19, further on)\n",
    ];
    in_order(&stderr, &order);
    // A name repeated on a line is one mistake.
    let (code, stdout, stderr) = run_in_project(&[("main.v2", "print(nope + nope * nope)\n")], ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 1 file, 1 error\n"), "{stderr}");
    // In an imported file, under that file's name.
    let files = [("main.v2", "import \"./util.v2\" as u\nprint(u.f())\n"), ("util.v2", "func f() {\n    return valeu\n}\nlet value = 1\n")];
    let (code, stdout, stderr) = run_in_project(&files, ".", &["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 2 files, 1 error\n"), "{stderr}");
    assert!(stderr.starts_with("util.v2:2:12: NameError: 'valeu' is not declared — did you mean 'value'?\n"), "{stderr}");
}

#[test]
fn check_keeps_file_order_for_files_that_are_not_utf8() {
    // INTERNALS 19.3: a file that isn't UTF-8 reports at the place it was met.
    let home = TempHome::new();
    let d = &home.0;
    std::fs::write(d.join("main.v2"), "import \"./bad.v2\" as b\nimport \"./good.v2\" as g\nlet x = 1\n").unwrap();
    std::fs::write(d.join("bad.v2"), b"let a = \"\xff\"\n").unwrap();
    std::fs::write(d.join("good.v2"), "let y = 1\nlet y = 2\n").unwrap();
    let check = |file: &str| finish(v2_command(d).env("LC_ALL", "C.UTF-8").args(["check", file]).current_dir(d));
    let (code, stdout, stderr) = check("main.v2");
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 3 files, 2 errors\n"), "{stderr}");
    let bad = stderr.find("bad.v2:1:10: SyntaxError: file is not valid UTF-8").expect(&stderr);
    let good = stderr.find("good.v2:2:5: SyntaxError: 'y' is already declared").expect(&stderr);
    assert!(bad < good, "{stderr}");
    let (code, stdout, stderr) = check("bad.v2");
    assert_eq!((code, stdout.as_str()), (Some(1), "check bad.v2: 1 file, 1 error\n"), "{stderr}");
    assert_eq!(stderr, format!("bad.v2:1:10: SyntaxError: {OLDER}\n"));
}

#[test]
fn no_home_folder_is_silent() {
    // INTERNALS 18.1: without a home folder the ~/.v2 caches are off; nothing says so.
    let home = home_with(&[("main.v2", "print(\"ran\")\n")]);
    let run = |args: &[&str]| finish(v2_command(&home.0).env_remove("HOME").args(args).current_dir(&home.0));
    assert_eq!(run(&["check", "main.v2"]), (Some(0), "check main.v2: 1 file, 0 errors\n".to_string(), String::new()));
    assert_eq!(run(&["main.v2"]), (Some(0), "ran\n".to_string(), String::new()));
    let (code, _, stderr) = run(&["doctor"]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
}

#[test]
fn block_head_and_close_errors() {
    // INTERNALS 3.7, 4.5 and the ch. 21 Syntax rows: each case is a SyntaxError (exit 1)
    // with these parts of the diagnostic, in order.
    let fence = "hint: if the block's code has braces V2 can't match, use the fence form";
    let no_args = "SyntaxError: compiled blocks take no args — @export a function and call it with arguments";
    let cases: &[(&str, &[&str])] = &[
        ("@py\n```\nx = 1\n```\n", &["b.v2:1:4: SyntaxError: expected { or a ``` fence after @py"]),
        (
            "@py(a,\n  b)\n{ x }\n",
            &[
                "b.v2:3:1: SyntaxError: the { that opens a block must be on the same line as @py",
                "note: the block starts here (b.v2:1:1)",
                "hint: move { to the end of line 2",
            ],
        ),
        (
            "@py {\n    x = 1 }\n",
            &["b.v2:1:1: SyntaxError: @py block closes at a } that does not start its line", "note: the } that closes it (b.v2:2:11)", "hint: put the } that ends the block on a line of its own"],
        ),
        (
            "let y = @py { 1 } + 2\n",
            &["b.v2:1:17: SyntaxError: unexpected text after the } that closes the @py block", fence, "(@py { 1 }) + 2"],
        ),
        ("@cpp(x: 1) {\n}\n", &["b.v2:1:5: ", no_args]),
        ("@cxx(x: 1) {\n}\n", &["b.v2:1:5: ", no_args]),
        ("@rust(x: 1) {\n}\n", &["b.v2:1:6: ", no_args]),
        ("@rs(x: 1) {\n}\n", &["b.v2:1:4: ", no_args]),
        ("let xs = [1, 2]\n@c(len(xs)) {\n    int x;\n}\n", &["b.v2:2:3: ", no_args]),
    ];
    for (src, parts) in cases {
        let (code, stdout, stderr) = run_generated("b.v2", src);
        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{src:?}: {stderr}");
        in_order(&stderr, parts);
    }
    // A closing } may be followed by ) ] } , ; or a comment (C2).
    let ok = "func f() {\n    let a = [@py {\n        1\n    }]\n    let b = {k: @py {\n        1\n    }}\n    print(@py {\n        1\n    }, 2); // c\n    let c = @py {\n        1\n    } /* c */\n}\nprint(\"ok\")\n";
    assert_eq!(run_generated("ok.v2", ok), (Some(0), "ok\n".to_string(), String::new()));
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_PANIC trigger exists in debug builds only")]
fn a_host_panic_exits_101() {
    // INTERNALS 6.5 and ch. 21 (Host panic): one line on stderr, exit 101, also when stderr is
    // closed. The trigger exists in debug builds only (22.2).
    let home = home_with(&[("ok.v2", "print(\"must not print\")\n")]);
    let (code, stdout, stderr) = run_in_home(&home.0, &["ok.v2"], &[("V2_TEST_PANIC", "1".as_ref())]);
    assert_eq!((code, stdout.as_str()), (Some(101), ""), "{stderr}");
    assert!(stderr.starts_with("v2: internal error: V2_TEST_PANIC is set (") && stderr.lines().count() == 1, "{stderr:?}");
    let (reader, writer) = std::io::pipe().expect("a pipe");
    drop(reader);
    let child = v2_command(&home.0)
        .env("V2_TEST_PANIC", "1")
        .arg("ok.v2")
        .current_dir(&home.0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(writer)
        .spawn()
        .expect("start v2");
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!(out.status.code(), Some(101));
}

#[test]
fn every_interrupt_signal_ends_the_run_by_it_and_ignored_ones_stay_ignored() {
    // INTERNALS 6.5: SIGINT, SIGTERM, SIGHUP and SIGQUIT each end the run by that signal (a shell
    // shows 128 + its number), with no catch, finally or diagnostic; a signal ignored at startup
    // (nohup) stays ignored.
    use std::os::unix::process::CommandExt;
    let src = "let n = 0\ntry {\n    while true { n += 1 }\n} catch e {\n    print(\"catch ran\")\n} finally {\n    print(\"finally ran\")\n}\n";
    let home = home_with(&[("busy.v2", src)]);
    let start = |ignore_hup: bool| {
        let mut cmd = v2_command(&home.0);
        cmd.arg("busy.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        if ignore_hup {
            // SAFETY: only an async-signal-safe call between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGHUP, libc::SIG_IGN);
                    Ok(())
                });
            }
        }
        let child = cmd.spawn().expect("start v2");
        std::thread::sleep(Duration::from_millis(300));
        child
    };
    for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP, libc::SIGQUIT] {
        let child = start(false);
        signal(child.id(), sig);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("v2 ended");
        assert_interrupted(&out.status, sig, &format!("signal {sig}"));
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "signal {sig}: {out:?}");
    }
    let mut child = start(true);
    signal(child.id(), libc::SIGHUP);
    std::thread::sleep(Duration::from_millis(300));
    assert!(child.try_wait().unwrap().is_none(), "an ignored SIGHUP must not end the run");
    signal(child.id(), libc::SIGTERM);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("v2 ended");
    assert_interrupted(&out.status, libc::SIGTERM, "");
}

#[test]
fn without_a_watchdog_an_interrupt_still_ends_the_run() {
    // INTERNALS 6.5: if the watchdog thread can't start, no handler is installed, so the OS
    // default ends the process instead of the interrupt being swallowed. A huge RUST_MIN_STACK
    // makes the watchdog's spawn fail (the interpreter thread sets its own stack size).
    let home = home_with(&[("busy.v2", "while true { }\n")]);
    let mut cmd = v2_command(&home.0);
    cmd.env("RUST_MIN_STACK", (1u64 << 50).to_string())
        .arg("busy.v2")
        .current_dir(&home.0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().expect("start v2");
    std::thread::sleep(Duration::from_millis(500));
    interrupt(&child);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("the interrupt ended v2");
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(out.status.signal(), Some(libc::SIGINT), "{:?}", out.status);
}

/// 16.7: a crash in native code is an uncaught ForeignError at the function V2 called, after what C had printed, with
/// what is certain about it and no more; the signal then ends the process. A `try` around the call doesn't catch it. A run
/// and a built program alike.
#[test]
fn a_crash_in_native_code_says_where() {
    needs!("c", "cpp");
    const APP: &str = "@c {
    #include <pthread.h>
    #include <setjmp.h>
    #include <signal.h>
    #include <stdio.h>
    #include <stdlib.h>
    #include <string.h>
    #include <sys/mman.h>
    #include <sys/syscall.h>
    #include <sys/wait.h>
    #include <time.h>
    #include <ucontext.h>
    #include <unistd.h>
    struct three { long a, b, c; };
    int reads(long p) { return *(volatile int *)p; }
    void writes(long p) { ((volatile struct three *)p)->c = 1; }
    int wild(void) { return *(volatile int *)0x4141414141414141L; }
    int divides(int a, int b) { return a / b; }
    int endless(int n) { volatile char b[200]; b[0] = n; return endless(n + 1) + b[0]; }
    int leaps(int n) { volatile char b[100000]; b[0] = n; return leaps(n + 1) + b[0]; }
    void aborts(void) { printf(\"C's own text\"); abort(); }
    int pthread_getattr_np(pthread_t t, pthread_attr_t *a);
    void overruns(void) {
        pthread_attr_t a; void *low; size_t n;
        pthread_getattr_np(pthread_self(), &a); pthread_attr_getstack(&a, &low, &n);
        ((volatile long *)low)[-1] = 1;
    }
    void literal(void) { volatile char *s = \"text\"; s[0] = 'T'; }
    int mapped(void) { return *(volatile char *)mmap(0, 4096, PROT_READ, MAP_SHARED, fileno(tmpfile()), 0); }
    const char *bad_text(void) { return (const char *)1; }
    char *inside(void) { char *p = malloc(64); strcpy(p, \"some text\"); return p + 2; }
    int *where(void) { return (int *)0x5000; }
    void calls(void (*f)(int)) { f(1); }
    void gives(void (*f)(const char *)) { f((const char *)1); }
    void leaves(void (*f)(int)) { f(1); reads(0); }
    void raises(void) { raise(SIGSEGV); }
    static ucontext_t here, own;
    static void over(void) { volatile char b[1000]; for (int i = 0;; i++) b[i] = 1; }
    void apart(void) {
        char *stack = mmap(0, (1 << 20) + 4096, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
        mprotect(stack + (1 << 20), 4096, PROT_NONE);
        getcontext(&own);
        own.uc_stack.ss_sp = stack; own.uc_stack.ss_size = 1 << 20;
        makecontext(&own, over, 0); swapcontext(&here, &own);
    }
    void past(unsigned char *xs, int n) { memset(xs, 'x', n); }
    const char *fills(void) {
        size_t size = 1 << 26;
        char *p = memset(malloc(size), 'x', size - 1);
        p[size - 1] = 0;
        for (size_t n = size; n >= 4096; n /= 2) while (mmap(0, n, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0) != MAP_FAILED);
        return p;
    }
    void frees_twice(void) { char *volatile p = malloc(5000), *volatile q = malloc(5000); q[0] = 1; free(p); free(p); }
    static void (*before)(int);
    static void mine(int s) { before(s); }
    void hands_on(void) { before = signal(SIGSEGV, mine); reads(0); }
    static struct sigaction old; static sigjmp_buf back;
    static void jumps(int s, siginfo_t *i, void *c) { old.sa_sigaction(s, i, c); siglongjmp(back, 1); }
    static void tick(void) {
        timer_t t; struct itimerspec fast = {{0, 20000}, {0, 20000}};
        struct sigevent here = { .sigev_notify = SIGEV_THREAD_ID, .sigev_signo = SIGALRM };
        here._sigev_un._tid = syscall(SYS_gettid);
        signal(SIGALRM, SIG_IGN); timer_create(CLOCK_MONOTONIC, &here, &t); timer_settime(t, 0, &fast, 0);
        usleep(1000);
    }
    void ticks(void) { tick(); reads(0); }
    void survives(void) {
        struct sigaction a = { .sa_sigaction = jumps, .sa_flags = SA_SIGINFO };
        tick();
        sigaction(SIGSEGV, &a, &old);
        for (volatile int i = 0; i < 300; i++) { sigaction(SIGSEGV, &a, 0); if (!sigsetjmp(back, 1)) reads(0); }
        sigaction(SIGSEGV, &old, 0);
        for (int i = 0; i < 15; i++) usleep(100000);
    }
    static volatile int held;
    static void *holds(void *p) { flockfile(stdout); held = 1; pause(); return p; }
    void stuck(void) { pthread_t t; pthread_create(&t, 0, holds, 0); while (!held) usleep(1000); reads(0); }
    static void *other(void *p) { return (void *)(long)*(volatile int *)p; }
    void threads(void) { pthread_t t; pthread_create(&t, 0, other, 0); pthread_join(t, 0); }
    int forks(void) { int st; pid_t p = fork(); if (!p) reads(0); waitpid(p, &st, 0); return WTERMSIG(st); }
    struct page { char body[4000]; const char *title; };
    const char *spoils(int n) {
        struct page *p = malloc(sizeof *p);
        p->title = \"a title\";
        for (volatile char *b = p->body; n--;) b[n] = 'x';
        return p->title;
    }
    int asks(const char *(*name)(int)) { return name(1)[0]; }
    int sends(void) { return told((const char *)0x10) != 0; }
    @import { told } from v2
    @export { spoils, asks, sends }
    @export { reads, writes, wild, divides, endless, aborts, overruns, literal, mapped, bad_text, inside, gives, where, calls }
    @export { frees_twice, stuck, hands_on, survives, ticks, threads, forks, leaps, leaves, raises, apart, past, fills }
}
@cpp {
    #include <cstdlib>
    #include <string>
    #define free(p) abort()
    std::string copied() { return \"a text\"; }
    @export { copied }
}
import { reads, writes, wild, divides, endless, aborts, overruns, literal, mapped, bad_text, inside, gives, where, calls } from @c
import { frees_twice, stuck, hands_on, survives, ticks, threads, forks, spoils, asks, sends } from @c
import { leaps, leaves, raises, apart, past, fills } from @c
import { copied } from @cpp
func told(x) { }
func stops(n) { exit(4) }
extern \"c\" as c { unsigned long strlen(const char *s); }
let what = args()[0]
print(\"before\")
func run() {
    if what == \"reads\" { reads(0) }
    if what == \"writes\" { writes(0) }
    if what == \"wild\" { wild() }
    if what == \"divides\" { divides(1, 0) }
    if what == \"endless\" { endless(1) }
    if what == \"aborts\" { aborts() }
    if what == \"overruns\" { overruns() }
    if what == \"literal\" { literal() }
    if what == \"mapped\" { mapped() }
    if what == \"bad_text\" { bad_text() }
    if what == \"inside\" { inside() }
    if what == \"gives\" { gives(s => { print(s) }) }
    if what == \"hands_on\" { hands_on() }
    if what == \"survives\" { survives(); divides(1, 0) }
    if what == \"ticks\" { ticks() }
    if what == \"V2's\" { calls(n => { print(where()[n]) }) }
    if what == \"memory\" { calls(n => { let a = [0]; while true { a = a + a } }) }
    if what == \"frees_twice\" { frees_twice() }
    if what == \"stuck\" { stuck() }
    if what == \"threads\" { threads() }
    if what == \"forks\" { print(forks()) }
    if what == \"spoils\" { spoils(5000) }
    if what == \"asks\" { asks(n => \"abc\") }
    if what == \"sends\" { sends() }
    if what == \"strlen\" { c.strlen(null) }
    if what == \"leaps\" { leaps(1) }
    if what == \"leaves\" { leaves(n => { stops(n) }) }
    if what == \"raises\" { raises() }
    if what == \"apart\" { apart() }
    if what == \"past\" { let xs = []; for i in 0..5000 { xs.push(0) }; past(xs, 5030) }
    if what == \"fills\" { fills() }
    if what == \"copied\" { copied() }
}
if what.starts_with(\"copies \") {
    for name in what.split(\" \")[1:] {
        what = name
        try { parallel([0], x => run()) } catch e { print(name, e.type, e.foreign_type, e.line, e.message) }
    }
    exit(0)
}
try { run() } catch e { print(\"caught\", e) }
print(\"after\")
";
    let home = home_with(&[("app.v2", APP)]);
    ok(run_in_home(&home.0, &["build", "app.v2"], &[]));
    // Its exit status, stdout and stderr; no core files from a test, and little memory.
    let crash = |program: &str, what: &str, env: &[(&str, &std::ffi::OsStr)]| {
        let mut cmd = if program == "app" { program_command(&home.0.join(program), &home.0) } else { v2_command(&home.0) };
        if program != "app" {
            cmd.arg(program);
        }
        cmd.arg(what).envs(env.iter().copied()).current_dir(&home.0);
        let cmd = with_limit(with_limit(&mut cmd, libc::RLIMIT_CORE, 0), libc::RLIMIT_AS, 600 << 20);
        let out = wait_with_timeout(start(cmd), Vec::new(), Duration::from_secs(60)).unwrap();
        (out.status, String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    use std::os::unix::process::ExitStatusExt;
    // The line that has `text` first, and its number.
    let line = |text: &str| APP.lines().enumerate().find(|(_, l)| l.contains(text)).map(|(i, l)| (i + 1, l)).unwrap();
    let (top, _) = line("try { run() }");
    let hint = "  hint: this ends the program: to catch it, make the call in a copy of the program, as in try { parallel([x], f) } catch e { … }\n";
    let check = |program: &str| {
        let mut wrong = String::new();
        let (mut names, mut caught) = ("copies".to_string(), "before\n".to_string());
        for (what, sig, kind, why) in [
            ("reads", libc::SIGSEGV, "SIGSEGV", "reads() crashed: it read through a null pointer"),
            ("writes", libc::SIGSEGV, "SIGSEGV", "writes() crashed: it wrote to address 0x10 (through a null pointer?)"),
            ("wild", libc::SIGSEGV, "SIGSEGV", "wild() crashed: it used a bad pointer (damaged or misaligned)"),
            ("divides", libc::SIGFPE, "SIGFPE", "divides() crashed: it divided an integer by zero (or the smallest one by -1)"),
            ("endless", libc::SIGSEGV, "SIGSEGV", "endless() crashed: its stack is used up (a function that calls itself without end?)"),
            // Frames larger than the page that ends the stack by itself, which would jump over it.
            ("leaps", libc::SIGSEGV, "SIGSEGV", "leaps() crashed: its stack is used up (a function that calls itself without end?)"),
            ("aborts", libc::SIGABRT, "SIGABRT", "aborts() called abort()"),
            ("raises", libc::SIGSEGV, "SIGSEGV", "raises() raised it itself"),
            // After exit() in a callback, which C goes on from: the calls that it ended aren't in the trace.
            ("leaves", libc::SIGSEGV, "SIGSEGV", "leaves() crashed: it read through a null pointer"),
            // The page that ends the stack, but not from the stack: malloc's big pieces lie below it.
            ("overruns", libc::SIGSEGV, "SIGSEGV", "overruns() crashed: it wrote to address 0x…, which isn't its memory"),
            // An array that runs over the top of a stack that C made for itself.
            ("apart", libc::SIGSEGV, "SIGSEGV", "apart() crashed: it wrote to address 0x…, which isn't its memory"),
            ("literal", libc::SIGSEGV, "SIGSEGV", "literal() crashed: it wrote to address 0x…, which is read-only (a string literal, or past the end of an array?)"),
            ("mapped", libc::SIGBUS, "SIGBUS", "mapped() crashed: it used a part of a mapped file that isn't there (the file is too short, or the disk full?)"),
            // V2's own steps with what a function gives it.
            ("bad_text", libc::SIGSEGV, "SIGSEGV", "V2 crashed during the call of bad_text() (a bad pointer or a text without its closing zero from it, or a write past the end of a list or an array, there or in an earlier call?)"),
            ("gives", libc::SIGSEGV, "SIGSEGV", "V2 crashed during the call of gives() (a bad pointer or a text without its closing zero from it, or a write past the end of a list or an array, there or in an earlier call?)"),
            ("sends", libc::SIGSEGV, "SIGSEGV", "V2 crashed during the call of sends() (a bad pointer or a text without its closing zero from it, or a write past the end of a list or an array, there or in an earlier call?)"),
            ("inside", libc::SIGABRT, "SIGABRT", "V2 couldn't free the text inside() returned: it isn't a new one from malloc (return a text that C keeps as const char*), or the heap is damaged (a write past the end of an array?)"),
            // A handler of C's own that gives V2's the signal's number only.
            ("hands_on", libc::SIGSEGV, "SIGSEGV", "hands_on() crashed"),
            // A timer whose signal is the one that V2 limits the report's time with (on a newer Linux it waits for a handler).
            ("ticks", libc::SIGSEGV, "SIGSEGV", "ticks() crashed: it read through a null pointer"),
        ] {
            let (status, out, err) = crash(program, what, &[]);
            let ((def, text), (call, _)) = (line(&format!("{what}(")), line(&format!("if what == \"{what}\"")));
            let want = format!("app.v2:{def}:5: ForeignError: {kind}: {why}\n{text}\n    ^\n{hint}  at {what} (app.v2:{def}, in @c block at app.v2:1)\n  at run (app.v2:{call})\n  at app.v2:{top}\n");
            // (glibc's own line, before `inside`'s; and no two runs have the same addresses.)
            let mut err = err.strip_prefix("free(): invalid pointer\n").unwrap_or(&err).to_string();
            if let Some(i) = err.find("address 0x").map(|i| i + 10).filter(|_| why.contains("0x…")) {
                let end = err[i..].find(|c: char| !c.is_ascii_hexdigit()).unwrap() + i;
                err.replace_range(i..end, "…");
            }
            let text = if what == "aborts" { "C's own text" } else { "" };
            if (status.signal(), err.as_str(), out) != (Some(sig), want.as_str(), format!("before\n{text}")) {
                wrong += &format!("{what}: {status:?}\n{err}expected:\n{want}");
            }
            names += &format!(" {what}");
            caught += &format!("{text}{what} ForeignError {kind} {def} {why}\n");
        }
        assert!(wrong.is_empty(), "{program} {wrong}");
        // 5.15: each in a copy that `parallel` made, where it is the item's error; the program lives on. The last three: a report
        // that can't be made leaves its line, at the call of `parallel`, and a crash on a thread of C's own has none.
        let (at, _) = line("try { parallel(");
        for (what, error) in [
            ("frees_twice", "ForeignError SIGABRT {at} frees_twice() called abort()"),
            ("stuck", "ForeignError SIGSEGV {at} stuck() crashed: it read through a null pointer"),
            ("threads", "Error null {at} parallel(): the copy of the program running items[0] ended without its result (killed by signal 11 (SIGSEGV))"),
        ] {
            names += &format!(" {what}");
            caught += &format!("{what} {}\n", error.replace("{at}", &at.to_string()));
        }
        let (status, out, err) = crash(program, &names, &[]);
        // (Now and then the damaged heap has what the whole report of this one needs: it is at the function's line then.)
        let at_its_line = format!("frees_twice ForeignError SIGABRT {} ", line("frees_twice(").0);
        let out = out.replace(&at_its_line, &format!("frees_twice ForeignError SIGABRT {at} "));
        let out: String = out.split_inclusive('\n').zip(caught.split_inclusive('\n')).map(|(l, want)| match (l.split_once("address 0x"), want.contains("0x…")) {
            (Some((a, b)), true) => format!("{a}address 0x…{}", b.trim_start_matches(|c: char| c.is_ascii_hexdigit())),
            _ => l.to_string(),
        }).collect();
        // (What is on stderr is glibc's, on a damaged heap.)
        assert!(status.success() && out == caught && !err.contains("app.v2"), "{program}: {status:?} {err}\n{out}expected:\n{caught}");
        // An `extern` function has no line of its own.
        let (status, _, err) = crash(program, "strlen", &[]);
        let (call, _) = line("c.strlen(null)");
        let (first, last) = (format!("app.v2:{call}:29: ForeignError: SIGSEGV: strlen() crashed: it read through a null pointer\n"), format!("{hint}  at run (app.v2:{call})\n  at app.v2:{top}\n"));
        assert!(status.signal() == Some(libc::SIGSEGV) && err.starts_with(&first) && err.ends_with(&last), "{program}: {status:?} {err}");
        // V2 code that C calls back runs out of memory, or V2 as it copies what C returned: that isn't the C function's crash.
        // (Rust's note says to set the variable, and what it prints then comes between the malloc that failed and abort().)
        for what in ["memory", "fills"] {
            let (status, _, err) = crash(program, what, &[("RUST_BACKTRACE", "1".as_ref())]);
            assert!(status.signal() == Some(libc::SIGABRT) && err.starts_with("memory allocation of ") && !err.contains("ForeignError"), "{program} {what}: {status:?} {err}");
        }
        // The text that `free` got is V2's own copy of a std::string: what it finds is the damage of another mistake.
        let (status, _, err) = crash(program, "copied", &[]);
        let first = format!("app.v2:{}:5: ForeignError: SIGABRT: V2 found the heap damaged during the call of copied() (a write past the end of a list or an array, there or in an earlier call?)\n", line("copied(").0);
        assert!(status.signal() == Some(libc::SIGABRT) && err.starts_with(&first), "{program}: {status:?} {err}");
        // And it crashes at its own line.
        let (status, _, err) = crash(program, "V2's", &[]);
        let (call, text) = line("where()[n]");
        let col = text.find("[n]").unwrap() + 1;
        let first = format!("app.v2:{call}:{col}: ForeignError: SIGSEGV: V2 crashed on this pointer: it read address 0x5004 (through a null pointer?)\n");
        assert!(status.signal() == Some(libc::SIGSEGV) && err.starts_with(&first) && err.ends_with(&format!("  at run (app.v2:{call})\n  at app.v2:{top}\n")), "{program}: {status:?} {err}");
        // The report may need a lock that isn't free: the heap's, held by the glibc code that calls abort(), or stdout's,
        // held for good; or the crash may have damaged the heap, so that glibc stops the report. Then its first line
        // is all there is.
        let began = Instant::now();
        for (what, sig, line_end) in [
            ("frees_twice", libc::SIGABRT, "SIGABRT: frees_twice() called abort()"),
            ("stuck", libc::SIGSEGV, "SIGSEGV: stuck() crashed: it read through a null pointer"),
            ("spoils", libc::SIGSEGV, "SIGSEGV: V2 crashed during the call of spoils() (a bad pointer or a text without its closing zero from it, or a write past the end of a list or an array, there or in an earlier call?)"),
        ] {
            let (status, _, err) = crash(program, what, &[]);
            let first = format!("app.v2:{}:5: ForeignError: {line_end}\n", line(&format!("{what}(")).0);
            assert!(status.signal() == Some(sig) && err.contains(&first) && (what != "stuck" || err == first), "{program}: {status:?} {err}");
        }
        assert!(began.elapsed() < Duration::from_secs(30), "{program}: {:?}", began.elapsed());
        // What a write past a list's end damages, and so who comes across it, is decided by where the memory lies. (The first few
        // bytes may damage nothing: malloc rounds up.)
        let (status, _, err) = crash(program, "past", &[]);
        let found = if status.signal() == Some(libc::SIGABRT) { "SIGABRT: V2 found the heap damaged" } else { "SIGSEGV: V2 crashed" };
        assert!(err.contains(&format!("app.v2:{}:5: ForeignError: {found} during the call of past() (", line("past(").0)), "{program}: {status:?} {err}");
        // C got NULL for what a callback raised, and used it.
        let (status, _, err) = crash(program, "asks", &[]);
        let cause = "\n  caused by: ConvertError: a callback's result: C would keep a copy that is gone when the callback returns; return a native pointer, as from C's strdup\n";
        assert!(status.signal() == Some(libc::SIGSEGV) && err.contains("asks() crashed: it read through a null pointer\n") && err.ends_with(cause), "{program}: {status:?} {err}");
        // C's handler jumps out once V2's has reported: the program goes on, past that second too and with such a timer, to its next
        // crash.
        let (status, _, err) = crash(program, "survives", &[]);
        let reports = err.matches("survives() crashed: it read through").count();
        assert!(status.signal() == Some(libc::SIGFPE) && reports == 300 && err.contains("divides() crashed: it divided"), "{program}: {status:?} {reports} {err}");
        // A thread that C started isn't in a call of V2's.
        let (status, _, err) = crash(program, "threads", &[]);
        assert_eq!((status.signal(), err.as_str()), (Some(libc::SIGSEGV), ""), "{program}");
        // Nor is a process that C forked, which has a copy of what V2 hasn't printed yet.
        let (status, out, err) = crash(program, "forks", &[]);
        assert_eq!((status.code(), out.as_str(), err.as_str()), (Some(0), "before\n11\nafter\n", ""), "{program}");
        // As a container's first process, which the default action of a signal never ends.
        let first = |args: &[&str]| {
            let mut cmd = program_command(Path::new("unshare"), &home.0);
            cmd.args(["-Urpf", "--kill-child"]).args(args).current_dir(&home.0);
            wait_with_timeout(start(with_limit(&mut cmd, libc::RLIMIT_CORE, 0)), Vec::new(), Duration::from_secs(60)).unwrap()
        };
        if !first(&["true"]).status.success() {
            let _ = writeln!(std::io::stderr(), "SKIP a_crash_in_native_code_says_where: as a container's first process (no namespaces without root here)");
            return;
        }
        for what in ["stuck", "raises"] {
            let path = home.0.join(program).display().to_string();
            let out = first(&if program == "app" { vec![&*path, what] } else { vec![BIN, &*path, what] });
            let (stdout, err) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.code() == Some(139) && stdout == "before\n" && err.contains(&format!("ForeignError: SIGSEGV: {what}()")), "{program} {what}: {out:?}");
        }
    };
    std::thread::scope(|s| {
        s.spawn(|| check("app.v2"));
        check("app");
    });
    // A handler that was there before V2 (a preloaded sanitizer's) stays.
    let theirs = home.0.join("libtheirs.so");
    assert!(build_library("#include <signal.h>\n#include <unistd.h>\nstatic void h(int s) { (void)s; if (write(2, \"theirs\\n\", 7)) _exit(7); }\n__attribute__((constructor)) static void c(void) { signal(SIGSEGV, h); }\n", &theirs));
    let (status, _, err) = crash("app.v2", "reads", &[("LD_PRELOAD", theirs.as_os_str())]);
    assert_eq!((status.code(), err.as_str()), (Some(7), "theirs\n"));
}

/// 5.15, 16.7: a copy waits for a run that is slow to take its crash, longer than the second that a report has, and with
/// a timer of the native code's that ticks meanwhile.
#[test]
fn a_crash_in_a_copy_is_told_to_a_run_that_is_slow_to_read() {
    needs!("c");
    let home = home_with(&[(
        "app.v2",
        "@c {
    #include <signal.h>
    #include <time.h>
    int deref(int n) {
        timer_t t; struct itimerspec often = {{0, 5000000}, {0, 5000000}};
        struct sigevent ring = { .sigev_notify = SIGEV_SIGNAL, .sigev_signo = SIGALRM };
        signal(SIGALRM, SIG_IGN); timer_create(CLOCK_MONOTONIC, &ring, &t); timer_settime(t, 0, &often, 0);
        int *p = 0; return *p + n;
    }
    @export { deref }
}
import { deref } from @c
try {
    parallel([0, 1], n => {
        print(\"x\" * 300000)
        if n == 1 { deref(n) }
    }, workers: 2)
} catch e { print(e.type, e.foreign_type, e.message) }
",
    )]);
    let mut cmd = v2_command(&home.0);
    cmd.arg("app.v2").current_dir(&home.0);
    let child = start(&mut cmd);
    // Nobody reads its stdout yet.
    std::thread::sleep(Duration::from_millis(2500));
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap();
    let want = format!("{0}\n{0}\nForeignError SIGSEGV deref() crashed: it read through a null pointer\n", "x".repeat(300_000));
    assert!(out.status.success() && out.stdout == want.as_bytes() && out.stderr.is_empty(), "{:?} {} {}", out.status, out.stdout.len(), String::from_utf8_lossy(&out.stderr));
}

/// 5.15, 16.7, 16.8: a C loop past a list's end writes over what V2 uses next, and its copy still ends: V2 doesn't search for ever
/// in what isn't whole any more, nor does its report, which has an error's words and no panic's.
#[test]
fn a_loop_past_a_lists_end_in_a_copy_ends() {
    needs!("c");
    let home = home_with(&[(
        "app.v2",
        "@c fill {
    #include <stdint.h>
    #include <stdio.h>
    #include <stdlib.h>
    #include <string.h>
    void count(int *xs, int n) { for (int i = 0; i < n; i++) xs[i] = i; }
    // The block's own place in V2's memory (file 0, its first line, how many it has) names a file that V2 doesn't have then,
    // and the heap's next block, behind the 200 bytes or at times 16 more, has no size, which free() finds with the heap's lock held.
    void spoils(unsigned char *xs, int n) {
        char line[512]; unsigned long lo = 0, hi = 0; int found = 0; void *q[40];
        FILE *maps = fopen(\"/proc/self/maps\", \"r\");
        while (fgets(line, sizeof line, maps)) if (strstr(line, \"[heap]\")) sscanf(line, \"%lx-%lx\", &lo, &hi);
        fclose(maps); size_t malloc_usable_size(void *); n = malloc_usable_size(xs);
        for (uint32_t *p = (uint32_t *)lo; p + 3 < (uint32_t *)hi; p++) if (!p[0] && p[1] == 2 && p[2] == 19) { p[0] = 49928; found = 1; }
        printf(\"found %d\\n\", found); fflush(stdout);
        for (int i = 0; i < 40; i++) q[i] = malloc(n);
        for (int i = 0; i < 40; i++) free(q[i]);
        *(size_t *)(xs + n) = 0;
    }
    @export { count, spoils }
}
import { count, spoils } from fill
func safely(f, size, n) {
    let xs = range(size).map(i => i % 256)
    try {
        parallel([n], n => f(xs, n))
        print(\"nothing\")
    } catch e { print(e.type, e.foreign_type, e.message) }
}
if args()[0] == \"spoils\" { safely(spoils, 200, 200) } else {
    for n in [400, 1000, 5000, 20000] { safely(count, 100, n) }
}
",
    )]);
    ok(run_in_home(&home.0, &["build", "app.v2"], &[]));
    let run = |program: &str, arg: &str| {
        let mut cmd = if program == "app" { program_command(&home.0.join("app"), &home.0) } else { v2_command(&home.0) };
        if program == "app.v2" {
            cmd.arg(program);
        }
        // (Under a limit the C library has one heap for all threads: the one that `spoils` looks through.)
        let cmd = with_limit(cmd.arg(arg).current_dir(&home.0), libc::RLIMIT_AS, 6 << 30);
        let out = wait_with_timeout(start(cmd), Vec::new(), Duration::from_secs(60)).unwrap();
        (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), String::from_utf8_lossy(&out.stderr).into_owned())
    };
    for program in ["app.v2", "app"] {
        let (code, stdout, stderr) = run(program, "count");
        // (Where the memory lies decides who comes across the damage, if anyone does.)
        let ends = |l: &str| l == "nothing" || l.starts_with("ForeignError SIG") || l.contains("ended without its result");
        assert!(code == Some(0) && stdout.lines().count() == 4 && stdout.lines().all(ends), "{program}: {code:?}\n{stdout}{stderr}");
    }
    let (code, stdout, stderr) = run("app.v2", "spoils");
    let want = "found 1\nForeignError SIGABRT V2 found the heap damaged during the call of spoils() (a write past the end of a list or an array, there or in an earlier call?)\n";
    assert_eq!((code, &*stdout), (Some(0), want), "{stderr}");
    assert!(!stderr.contains("panicked"), "{stderr}");
}

/// 16.7: where Go's runtime ends the process itself (its fatal errors are no panics), the report calls nothing of Go's:
/// that was a second fatal error, and exit code 4.
#[test]
fn a_fatal_error_of_go_is_told_at_the_function() {
    needs!("go");
    let home = home_with(&[(
        "app.v2",
        "@go lib {
    import \"sync\"
    func opens(n int) int {
        var m sync.Mutex
        m.Unlock()
        return n
    }
    @export { opens }
}
import { opens } from lib
try { opens(1) } catch e { print(\"caught\", e) }
",
    )]);
    let mut cmd = v2_command(&home.0);
    cmd.arg("app.v2").current_dir(&home.0);
    let out = wait_with_timeout(start(with_limit(&mut cmd, libc::RLIMIT_CORE, 0)), Vec::new(), Duration::from_secs(120)).unwrap();
    use std::os::unix::process::ExitStatusExt;
    let report = "app.v2:3:5: ForeignError: SIGABRT: opens() called abort()
    func opens(n int) int {
    ^
  hint: this ends the program: `try` can't catch it
  at opens (app.v2:3, in @go lib)
  at app.v2:11
";
    assert!(out.status.signal() == Some(libc::SIGABRT) && out.stdout.is_empty() && String::from_utf8_lossy(&out.stderr).ends_with(report), "{out:?}");
}

/// `v2 ARGS` in a fresh home with `files` (path, text) written there; (code, stdout, stderr).
#[track_caller]
fn run_with_files(files: &[(&str, &str)], args: &[&str]) -> (Option<i32>, String, String, TempHome) {
    run_with_files_env(files, args, &[])
}

/// `run_with_files` with these environment variables set (such as `V2_LANG_PY`).
#[track_caller]
fn run_with_files_env(files: &[(&str, &str)], args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String, TempHome) {
    let home = TempHome::new();
    write_files(&home.0, files);
    let (code, stdout, stderr) = finish(v2_command(&home.0).args(args).envs(env.iter().copied()).current_dir(&home.0));
    (code, stdout, stderr, home)
}

/// The rows of `v2 doctor`'s table by engine: (status, command, version, from).
fn doctor_rows(stdout: &str) -> HashMap<String, Vec<String>> {
    let mut lines = stdout.lines();
    let header = lines.next().unwrap_or_default();
    // 19.2: COMMAND is printed last; the cells come back as STATUS, COMMAND, VERSION, FROM.
    assert!(header.split_whitespace().eq(["LANGUAGE", "STATUS", "VERSION", "FROM", "COMMAND"]), "{stdout}");
    let starts: Vec<usize> = ["STATUS", "VERSION", "FROM", "COMMAND"].iter().map(|h| header.find(h).unwrap()).collect();
    let mut rows = HashMap::new();
    for line in lines.take_while(|l| !l.starts_with("notes:") && !l.starts_with("config file:")) {
        let cell = |i: usize| -> String {
            let from = starts[i];
            let to = starts.get(i + 1).copied().unwrap_or(line.len()).min(line.len());
            line.get(from..to).unwrap_or_default().trim().to_string()
        };
        let id = line[..starts[0]].trim().to_string();
        rows.insert(id, [0, 3, 1, 2].into_iter().map(cell).collect());
    }
    rows
}

#[test]
fn a_local_es_module_under_commonjs_shows_v2s_hint_without_nodes_warning() {
    // INTERNALS 13.5: Node's "Failed to load the ES module" warning says what V2's hint says
    // better, so a file of the user's gets only V2's.
    needs!("ts");
    let files = [
        ("package.json", "{\"type\": \"commonjs\"}\n"),
        ("math.ts", "export function add(a: number, b: number): number {\n  return a + b\n}\n"),
        ("m.v2", "import { add } from ts.\"./math.ts\"\nprint(add(1, 2))\n"),
    ];
    let (code, _, stderr, _home) = run_with_files(&files, &["m.v2"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("says \"type\": \"commonjs\""), "{stderr}");
    assert!(!stderr.contains("Failed to load the ES module"), "{stderr}");
}

#[test]
fn a_package_another_folder_has_its_own_copy_of_is_noted_once() {
    // DOCS 7, INTERNALS 13.5: a bare name is loaded once per run, from the first importer's
    // folder; a later importer whose folder resolves it to another file is told once.
    needs!("js");
    let legacy = |v: &str| format!("exports.version = '{v}'\nexports.v = () => '{v}'\n");
    let (old, new) = (legacy("0.9"), legacy("2.0"));
    let files = [
        ("node_modules/legacy/index.js", old.as_str()),
        ("tools/deep/node_modules/legacy/index.js", new.as_str()),
        ("scripts/lib2.v2", "import js.legacy as legacy\nfunc lib_version() {\n    return legacy.version\n}\n"),
        // Same folder as two.v2: no second note. Its own folder resolves to the first copy: none.
        ("tools/deep/other.v2", "import { v } from js.legacy\nfunc other() {\n    return v()\n}\n"),
        ("scripts/sub/same.v2", "import { v } from js.legacy\nfunc same() {\n    return v()\n}\n"),
        (
            "tools/deep/two.v2",
            "import \"../../scripts/lib2.v2\" as lib\nimport \"./other.v2\" as other\nimport \"../../scripts/sub/same.v2\" as same\nprint(lib.lib_version())\nimport js.legacy as legacy\nprint(legacy.version)\nfunc again() {\n    import { v } from js.legacy\n    return v()\n}\nprint(again(), again(), other.other(), same.same())\nprint(@js { require(\"legacy\").version })\n",
        ),
    ];
    let (code, stdout, stderr, _home) = run_with_files(&files, &["tools/deep/two.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    // @import gets the first copy everywhere; a block's require looks from its own folder.
    assert_eq!(stdout, "0.9\n0.9\n0.9 0.9 0.9 0.9\n2.0\n", "{stderr}");
    let notes: Vec<&str> = stderr.lines().filter(|l| l.starts_with("note: ")).collect();
    assert_eq!(notes.len(), 1, "{stderr}");
    let rest = notes[0].strip_prefix("note: js.legacy from ").expect(notes[0]);
    let (dir, rest) = rest.split_once(" resolves to ").expect(notes[0]);
    let (here, rest) = rest.split_once(", but this run already loaded ").expect(notes[0]);
    let first = rest.strip_suffix(": a package is loaded once per run (DOCS 7)").expect(notes[0]);
    assert!(Path::new(dir).ends_with("tools/deep"), "{dir}");
    assert!(Path::new(here).ends_with("tools/deep/node_modules/legacy/index.js"), "{here}");
    assert!(Path::new(first).ends_with("node_modules/legacy/index.js") && !first.contains("deep"), "{first}");
}

/// `v2 FILE` (INTERNALS 23.5): a run of a script without blocks that took 50 ms builds its program
/// in the background, and the next run is that program (here a stand-in, to see it ran), until a
/// file it loads changes; a script with a block never gets one.
#[test]
fn a_script_runs_as_its_program_from_the_next_start() {
    use std::os::unix::fs::PermissionsExt;
    let home = home_with(&[("lib.v2", "func word(i) {\n    return \"w\" + str(i % 50)\n}\n"), ("slow.v2", "import \"lib.v2\" as lib\nlet d = {}\nfor i in 0..100000 {\n    let w = lib.word(i)\n    d[w] = d.get(w, 0) + 1\n}\nprint(len(d), d[\"w7\"])\n")]);
    // A block it never reaches: no Python needed.
    std::fs::write(home.0.join("block.v2"), "let d = {}\nfor i in 0..100000 {\n    d[str(i % 9)] = i\n}\nif len(d) == 0 {\n    print(@py { 1 + 1 })\n}\nprint(len(d))\n").unwrap();
    let run = |file: &str| run_in_home(&home.0, &[file], &[("V2_TEST_BUILT_RUN", "1".as_ref())]);
    let runs = home.0.join(".v2").join("cache").join("run");
    let programs = || -> Vec<PathBuf> { std::fs::read_dir(&runs).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default() };
    let wait_built = || {
        assert!(wait_until(120, || !programs().is_empty() && programs().iter().all(|p| p.extension().is_none())), "no program built: {:?}", programs());
        programs()
    };
    assert_eq!(run("slow.v2"), (Some(0), "50 2000\n".to_string(), String::new()));
    let built = wait_built();
    assert_eq!(built.len(), 1, "{built:?}");
    // The program is what runs now: a stand-in for it says so.
    let whole = std::fs::read(&built[0]).unwrap();
    std::fs::write(&built[0], "#!/bin/sh\necho cached \"$@\"\n").unwrap();
    executable(&built[0]);
    assert_eq!(run("slow.v2").1, "cached\n");
    // One that can't start (ch. 21): the script runs.
    std::fs::set_permissions(&built[0], std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(run("slow.v2"), (Some(0), "50 2000\n".to_string(), String::new()));
    // One cut short, or emptied, as by a crash (15.8): the script runs, and builds it again.
    std::fs::set_permissions(&built[0], std::fs::Permissions::from_mode(0o755)).unwrap();
    for cut in [0, 4000] {
        std::fs::write(&built[0], &whole[..cut]).unwrap();
        assert_eq!(run("slow.v2"), (Some(0), "50 2000\n".to_string(), String::new()), "cut to {cut} bytes");
        assert_eq!(wait_built(), built);
        assert!(std::fs::read(&built[0]).unwrap() == whole, "built again");
    }
    // A file it imports changed: the script runs, and builds again, in place of the old one.
    std::fs::write(home.0.join("lib.v2"), "func word(i) {\n    return \"w\" + str(i % 40)\n}\n").unwrap();
    assert_eq!(run("slow.v2"), (Some(0), "40 2500\n".to_string(), String::new()));
    let rebuilt = wait_built();
    assert_eq!(rebuilt.len(), 1, "{rebuilt:?}");
    assert_ne!(rebuilt[0], built[0]);
    assert_eq!(run("slow.v2"), (Some(0), "40 2500\n".to_string(), String::new()));
    // A block: no program.
    assert_eq!(run("block.v2").1, "9\n");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(programs(), rebuilt);
}

/// 23.5: the recursion limit is in the name of a run's cached program, so no run gets a program that was built with another.
#[test]
fn a_cached_program_has_the_recursion_limit_of_the_v2_toml() {
    let home = home_with(&[("app.v2", "let n = 0\nfunc down() {\n    n += 1\n    down()\n}\ntry { down() } catch e { print(n, e.message) }\n")]);
    let runs = home.0.join(".v2").join("cache").join("run");
    let programs = || -> Vec<PathBuf> { std::fs::read_dir(&runs).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default() };
    let mut last = Vec::new();
    for (toml, limit) in [("", 10_000), ("recursion_limit = 50\n", 50), ("recursion_limit = 100_000\n", 100_000), ("", 10_000)] {
        std::fs::write(home.0.join("v2.toml"), toml).unwrap();
        let run = || run_in_home(&home.0, &["app.v2"], &[("V2_TEST_BUILT_RUN", "now".as_ref())]);
        let want = (Some(0), format!("{limit} maximum call depth ({limit}) exceeded\n"), String::new());
        assert_eq!(run(), want, "{toml:?}");
        let program = programs();
        assert!(program.len() == 1 && program != last, "{toml:?}: {program:?} after {last:?}");
        // The program of this limit is what the next run is.
        assert_eq!(run(), want, "{toml:?} again");
        assert_eq!(programs(), program, "{toml:?} again");
        last = program;
    }
}

/// 10.6 (security review): under umask 002 the build and run caches came out group-writable
/// (0775), and `v2 app.v2` ran whatever program was in `run/`. Every cache folder is owner-only
/// now, one left 0775 by an older V2 too (18.1).
#[test]
fn caches_are_owner_only_whatever_the_umask() {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::CommandExt;
    let home = home_with(&[("app.v2", "print(\"hi\")\n")]);
    let runs = home.0.join(".v2").join("cache").join("run");
    std::fs::create_dir_all(&runs).unwrap();
    std::fs::set_permissions(&runs, std::fs::Permissions::from_mode(0o775)).unwrap();
    // run_built marks the program used just before it runs it: the second run runs the program.
    let program = || std::fs::read_dir(&runs).unwrap().flatten().find(|e| !e.file_name().to_string_lossy().contains('.')).map(|e| e.path());
    let mut used = Vec::new();
    for _ in 0..2 {
        std::thread::sleep(Duration::from_millis(20));
        let mut cmd = v2_command(&home.0);
        cmd.arg("app.v2").current_dir(&home.0).stdin(Stdio::null()).env("V2_TEST_BUILT_RUN", "now");
        // SAFETY: umask is async-signal-safe and touches only the child.
        unsafe {
            cmd.pre_exec(|| {
                libc::umask(0o002);
                Ok(())
            });
        }
        let out = cmd.output().unwrap();
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), "hi\n".to_string()), "{}", String::from_utf8_lossy(&out.stderr));
        used.push(program().and_then(|p| std::fs::metadata(p).ok()).and_then(|m| m.modified().ok()));
    }
    assert!(used[0].is_some() && used[1] > used[0], "the cached program wasn't run: {used:?}");
    for name in ["run", "build"] {
        let mode = std::fs::metadata(home.0.join(".v2").join("cache").join(name)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{name}: {mode:o}");
    }
}

/// What a cached program can't do the same, a run doesn't cache (INTERNALS 23.5, 9.6's review):
/// a script naming an engine builtin other than in a call (a built program's NameError), or
/// importing a file that wasn't there when it started (a run looks for it again at the import);
/// and a build a run started whose files changed since builds nothing.
#[test]
fn a_cached_program_never_changes_what_a_script_does() {
    let home = home_with(&[("engine.v2", "let f = has_lang\nprint(f != null)\n"), ("writes.v2", "write_file(script_dir() + \"/gen.v2\", \"let v = 7\\n\")\nimport \"./gen.v2\" as g\nprint(g.v)\n")]);
    let run = |file: &str| run_in_home(&home.0, &[file], &[("V2_TEST_BUILT_RUN", "now".as_ref())]);
    let runs = home.0.join(".v2").join("cache").join("run");
    let programs = || -> Vec<PathBuf> { std::fs::read_dir(&runs).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default() };
    assert_eq!(run("engine.v2"), (Some(0), "true\n".to_string(), String::new()));
    let _ = std::fs::remove_file(home.0.join("gen.v2"));
    assert_eq!(run("writes.v2"), (Some(0), "7\n".to_string(), String::new()));
    assert_eq!(programs(), Vec::<PathBuf>::new());
    // A build for files that aren't these: nothing built, nothing marked, its lock gone.
    std::fs::create_dir_all(&runs).unwrap();
    let exe = runs.join("0000000000000000-0000000000000000");
    std::fs::write(runs.join("0000000000000000-0000000000000000.lock"), "").unwrap();
    let (code, _, err) = run_in_home(&home.0, &["build", "engine.v2"], &[("V2_BUILD_FOR_RUN", exe.as_os_str())]);
    assert_eq!(code, Some(4), "{err}");
    assert_eq!(programs(), Vec::<PathBuf>::new());
}

/// A C compiler that refuses everything, first in PATH: a program in `bin`, writing a line to
/// `log` each time it runs.
fn refusing_cc(home: &Path) -> (PathBuf, PathBuf) {
    let (bin, log) = (home.join("bin"), home.join("cc.log"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("cc"), format!("#!/bin/sh\necho \"$@\" >> '{}'\nexit 1\n", log.display())).unwrap();
    executable(bin.join("cc"));
    (bin, log)
}

/// ch. 21 (Build): a script's program that fails to build (here the C compiler refuses it) leaves
/// a mark, so no run builds it again until a file changes, and the script runs as before.
#[test]
fn a_script_whose_program_fails_to_build_runs_as_before() {
    let home = TempHome::new();
    let (bin, log) = refusing_cc(&home.0);
    let run = |src: &str| {
        std::fs::write(home.0.join("slow.v2"), src).unwrap();
        run_in_home(&home.0, &["slow.v2"], &[("PATH", bin.as_os_str()), ("V2_TEST_BUILT_RUN", "1".as_ref())])
    };
    let runs = home.0.join(".v2").join("cache").join("run");
    let names = || -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&runs).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
        v.sort();
        v
    };
    let wait_marks = |n: usize| {
        assert!(wait_until(120, || !names().iter().any(|f| f.ends_with(".lock")) && names().iter().filter(|f| f.ends_with(".failed")).count() >= n), "no mark: {:?}", names());
        names()
    };
    let calls = || std::fs::read_to_string(&log).map_or(0, |s| s.lines().count());
    let src = "let d = {}\nfor i in 0..100000 {\n    d[str(i % 50)] = i\n}\nprint(len(d))\n";
    assert_eq!(run(src), (Some(0), "50\n".to_string(), String::new()));
    let marked = wait_marks(1);
    assert_eq!(marked.len(), 1, "{marked:?}");
    assert!(calls() > 0, "the build didn't run the refusing cc");
    let before = calls();
    assert_eq!(run(src), (Some(0), "50\n".to_string(), String::new()));
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!((names(), calls()), (marked.clone(), before));
    // Changed: built again (and marked again).
    assert_eq!(run(&src.replace("50", "40")), (Some(0), "40\n".to_string(), String::new()));
    assert_eq!(wait_marks(2).len(), 2);
}

/// A big program's C is several files compiled at once (23.2: `split`, past 256 KB): functions in
/// one file call those in others and read the tables in a third, and the program does what the
/// run does.
#[test]
fn a_big_program_is_compiled_in_several_files() {
    let home = TempHome::new();
    let mut src = String::new();
    for k in 0..120 {
        src += &format!("func f{k}(n, s) {{\n    let xs = [n, s, \"f{k}\"]\n    let d = {{\"k\": n * {k}, \"t\": s + \"{k}\"}}\n    for i in 0..n {{\n        d[\"k\"] += i % 3\n    }}\n    return d[\"k\"] + len(xs) + (n > 2 ? f{}(n - 1, s) : 0)\n}}\n", k.max(1) - 1);
    }
    src += "let t = 0\n";
    for k in 0..120 {
        src += &format!("t += f{k}({}, \"s\")\nlet v{k} = [t, \"{k}\", {{\"a\": t % 7}}]\nif v{k}[2][\"a\"] == 3 {{\n    t -= 1\n}}\n", k % 5 + 1);
    }
    src += "print(t)\nprint(f119(9, \"z\"))\n";
    std::fs::write(home.0.join("many.v2"), &src).unwrap();
    let err = ok(run_in_home(&home.0, &["build", "many.v2"], &[("V2_TEST_BUILD_KEEP", "1".as_ref())])).1;
    // The kept build folder (debug builds' V2_TEST_BUILD_KEEP) holds the files it was made of.
    let kept = err.lines().find_map(|l| l.strip_prefix("v2: kept ")).expect("the kept folder");
    let parts = std::fs::read_dir(kept).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with('p')).count();
    assert!(parts >= 2 || std::thread::available_parallelism().map_or(1, |n| n.get()) == 1, "{parts} files of functions");
    let _ = std::fs::remove_dir_all(kept);
    assert_eq!(run_built(&home, "many", &[]), run_in_home(&home.0, &["many.v2"], &[]));
}

/// Typed code in a built program (INTERNALS 23.2) makes only the calls the general code would:
/// 5.9's 10,000, and under ulimit -v 20 MB, where the program gets a small stack, only as many as
/// the general code's frames (50 locals each) fit in it.
#[test]
fn typed_code_goes_as_deep_as_the_general_code_and_no_deeper() {
    let home = home_with(&[("d.v2", "func f(n) {\n    if n == 0 { return 0 }\n    return 1 + f(n - 1)\n}\nprint(f(9999))\nprint(f(10000))\n")]);
    let mut mid = String::from("func mid(n) {\n    if n == 0 { return 0 }\n");
    for k in 0..50 {
        mid += &format!("    let a{k} = n * {k} + n % {}\n", k + 2);
    }
    mid += "    let s = mid(n - 1)\n";
    for k in 0..50 {
        mid += &format!("    s = s + a{k}\n");
    }
    mid += "    return s\n}\nprint(mid(9000))\n";
    std::fs::write(home.0.join("mid.v2"), mid).unwrap();
    for name in ["d", "mid"] {
        let run = |typed: bool| {
            let out = home.0.join(if typed { format!("{name}-typed") } else { format!("{name}-plain") });
            let mut cmd = v2_command(&home.0);
            cmd.arg("build").arg(format!("{name}.v2")).current_dir(&home.0).stdin(Stdio::null()).env("V2_TEST_BUILD_OUT", &out);
            if !typed {
                cmd.env("V2_TEST_NO_TYPED", "1");
            }
            let b = cmd.output().unwrap();
            assert_eq!(b.status.code(), Some(0), "{}", String::from_utf8_lossy(&b.stderr));
            finish(with_limit(program_command(&out, &home.0).current_dir(&home.0), libc::RLIMIT_AS, 20 << 20))
        };
        assert_eq!(run(true), run(false), "{name}");
    }
}

/// 5.9: under a limit of its address space (ulimit -v) a built program takes the big stack only where that leaves
/// its values room: at every limit around where it starts to fit, 10,000 calls work beside 2.4 MB of data.
#[test]
fn a_built_programs_stack_leaves_its_values_room() {
    let home = home_with(&[("room.v2", "func f(n) {\n    if n == 0 { return 0 }\n    return 1 + f(n - 1)\n}\nlet xs = [1] * 300000\nprint(f(9999), len(xs))\nprint(f(10000))\n")]);
    let b = v2_command(&home.0).args(["build", "room.v2"]).current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(b.status.code(), Some(0), "{}", String::from_utf8_lossy(&b.stderr));
    for kb in (18 << 10..28 << 10).step_by(128) {
        let (code, stdout, stderr) = finish(with_limit(program_command(&home.0.join("room"), &home.0).current_dir(&home.0), libc::RLIMIT_AS, kb << 10));
        assert_eq!((code, &*stdout), (Some(1), "9999 300000\n"), "{kb} KB: {stderr}");
        assert!(stderr.contains("RecursionError: maximum call depth (10000) exceeded"), "{kb} KB: {stderr}");
    }
}

/// 18.2, 23.1, 23.6: a built program, one with V2's runtime in it too, keeps the recursion limit of the v2.toml it was built
/// with, whatever is beside it later. Its stack goes by the limit, as a run's does (1.3).
#[test]
fn a_built_program_keeps_its_recursion_limit() {
    let src = "let n = 0\nfunc down() {\n    n += 1\n    down()\n}\ntry { down() } catch e { print(n, e.message) }\n\
               let size = read_file(\"/proc/self/status\").split(\"VmSize:\")[1].split(\"kB\")[0]\nprint(int(size.trim()) > 4000000)\n";
    let home = home_with(&[("plain.v2", src), ("blocks.v2", &format!("{src}let carried = has_lang(\"sh\")\n"))]);
    for (limit, big) in [(50, false), (10_000, false), (100_000, true), (1_000_000, true)] {
        let toml = home.0.join("v2.toml");
        let want = (Some(0), format!("{limit} maximum call depth ({limit}) exceeded\n{big}\n"), String::new());
        for name in ["plain", "blocks"] {
            std::fs::write(&toml, format!("recursion_limit = {limit}\n")).unwrap();
            assert_eq!(run_in_home(&home.0, &[&format!("{name}.v2")], &[]), want, "{name} run");
            ok(run_in_home(&home.0, &["build", &format!("{name}.v2")], &[]));
            std::fs::write(&toml, "recursion_limit = 60\n").unwrap();
            assert_eq!(run_built(&home, name, &[]), want, "{name} built, beside another limit");
            std::fs::remove_file(&toml).unwrap();
            assert_eq!(run_built(&home, name, &[]), want, "{name} built, beside none");
        }
    }
}

/// 5.9: a memory limit of the shell (ulimit -v) can leave no stack for the calls that recursion_limit allows: an endless
/// recursion ends in V2's error there too, which says so and doesn't name the setting: a higher one would change nothing.
#[test]
fn a_high_recursion_limit_under_a_memory_limit_ends_in_v2s_error() {
    let src = "func down(n) { return 1 + down(n + 1) }\nprint(down(0))\n";
    let home = home_with(&[("v2.toml", "recursion_limit = 1000000\n"), ("plain.v2", src), ("blocks.v2", &format!("{src}print(has_lang(\"sh\"))\n"))]);
    for name in ["plain.v2", "blocks.v2"] {
        ok(run_in_home(&home.0, &["build", name], &[]));
    }
    let run = |program: &str, mb: u64| {
        let mut cmd = if program == "run" { v2_command(&home.0) } else { program_command(&home.0.join(program), &home.0) };
        if program == "run" {
            cmd.arg("plain.v2");
        }
        let (code, stdout, stderr) = finish(with_limit(cmd.current_dir(&home.0), libc::RLIMIT_AS, mb << 20));
        let first = stderr.lines().next().unwrap_or_default();
        assert_eq!((code, stdout.as_str()), (Some(1), ""), "{program}, {mb} MB: {stderr}");
        assert!(first.contains("RecursionError: maximum call depth exceeded at ") && first.ends_with(" calls deep: a memory limit for this shell (ulimit -v) left V2 a smaller stack"), "{program}, {mb} MB: {stderr}");
        assert!(stderr.matches("\n  hint: ").count() == 1 && !stderr.contains("recursion_limit"), "{program}, {mb} MB: {stderr}");
    };
    // The small ones are where a built program's stack and its values just fit.
    for mb in (16..40).step_by(2).chain([100]) {
        run("plain", mb);
    }
    run("blocks", 100);
    for mb in [100, 1000, 5000] {
        run("run", mb);
    }
}

/// 9.6, 10.3: an error with more frames than one message to a worker may hold goes through a block of another language as
/// itself, and has them all when it is back.
#[test]
fn an_error_from_very_deep_goes_through_a_block_with_its_frames() {
    needs!("py");
    let down = "down".repeat(300);
    let src = format!(
        "func {down}(n) {{\n    if n == 0 {{ throw error(\"Found\", \"at the bottom\") }}\n    {down}(n - 1)\n}}\n\
         try {{ {down}(60000) }} catch e {{ print(e.type, len(e.trace)) }}\n\
         try {{ @py({down}) {{ {down}(60000) }} }} catch e {{ print(e.type, e.message, len(e.trace)) }}\n"
    );
    let home = home_with(&[("v2.toml", "recursion_limit = 100000\n"), ("a.v2", &src)]);
    let (code, stdout, stderr) = run_in_home(&home.0, &["a.v2"], &[]);
    // The calls, the file's top level and, the second time, Python's frame.
    assert_eq!((code, stdout.as_str()), (Some(0), "Found 60002\nFound at the bottom 60003\n"), "{stderr}");
}

/// 6.5: a signal ends `v2` while it waits for its v2.toml: here this test holds a lease on the file, which the system has it
/// give back first.
#[test]
fn a_signal_ends_v2_while_it_waits_for_its_config() {
    use std::os::fd::AsRawFd;
    let home = home_with(&[("v2.toml", ""), ("a.v2", "print(1)\n")]);
    let toml = std::fs::File::options().read(true).write(true).open(home.0.join("v2.toml")).unwrap();
    let lease = |what: i32, value: i32| {
        // SAFETY: a call on this test's own file.
        unsafe { libc::fcntl(toml.as_raw_fd(), what, value) }
    };
    // (F_SETSIG: that somebody waits for the lease is told by a signal that does nothing; the usual one would end the tests.)
    assert_eq!((lease(10, libc::SIGURG), lease(libc::F_SETLEASE, libc::F_WRLCK)), (0, 0), "{}", std::io::Error::last_os_error());
    let child = start(v2_command(&home.0).arg("a.v2").current_dir(&home.0));
    let waits = wait_until(60, || lease(libc::F_GETLEASE, 0) != libc::F_WRLCK);
    // SAFETY: the child isn't reaped yet.
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let began = Instant::now();
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap();
    assert!(waits && began.elapsed() < Duration::from_secs(10), "ended after {:?}: {out:?}", began.elapsed());
    assert_eq!((std::os::unix::process::ExitStatusExt::signal(&out.status), out.stdout.len()), (Some(libc::SIGTERM), 0));
}

/// 5.9 (9.6's review): a built program that can't start a thread of its own under a tight
/// ulimit -v runs on the main thread, whose stack the heap could take: a deep recursion meets the
/// guard (RecursionError) or the memory's end, never a SIGSEGV. A shallow one still runs.
#[test]
fn a_built_program_on_the_main_threads_stack_never_crashes() {
    let home = TempHome::new();
    let src = |n: u32| format!("func g(n) {{\n    if n == 0 {{ return 0 }}\n    let xs = [n]\n    return g(n - 1) + len(xs)\n}}\nprint(g({n}))\n");
    for (name, n) in [("deep", 9990), ("shallow", 200)] {
        std::fs::write(home.0.join(format!("{name}.v2")), src(n)).unwrap();
        let b = v2_command(&home.0).args(["build", &format!("{name}.v2")]).current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
        assert_eq!(b.status.code(), Some(0), "{}", String::from_utf8_lossy(&b.stderr));
        let run = start(with_limit(program_command(&home.0.join(name), &home.0).current_dir(&home.0), libc::RLIMIT_AS, 7000 << 10));
        let out = wait_with_timeout(run, Vec::new(), Duration::from_secs(300)).unwrap();
        let (code, stdout, stderr) = (out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if name == "shallow" {
            assert_eq!((code, &*stdout), (Some(0), "200\n"), "{:?} {stderr}", out.status);
        } else {
            let guarded = code == Some(1) && stderr.contains("RecursionError: maximum call depth exceeded at ") && stderr.contains("a memory limit for this shell (ulimit -v) left V2 a smaller stack");
            let finished = code == Some(0) && stdout == "9990\n";
            assert!(guarded || finished, "{:?} {stdout} {stderr}", out.status);
        }
    }
}

/// Under `ulimit -v` a built program leaves the memory to its values, as a run does (main.rs): a stack of a quarter of
/// the limit at most, and one malloc arena, without which each text here takes a page.
#[test]
fn a_built_program_under_a_memory_limit_keeps_the_memory_for_its_values() {
    let src = "let xs = []\nlet pad = \"x\" * int(args()[1])\nfor i in 0..int(args()[0]) { xs.push(pad + str(i)) }\nprint(len(xs))\n";
    let (code, _, err, home) = run_with_files(&[("m.v2", src)], &["build", "m.v2"]);
    assert_eq!(code, Some(0), "{err}");
    for (kb, n, pad) in [(100_000, 24_000, 300), (270_000, 700_000, 4)] {
        let mut cmd = program_command(Path::new("sh"), &home.0);
        cmd.args(["-c", &format!("ulimit -v {kb}; exec ./m {n} {pad}")]).current_dir(&home.0).stdin(Stdio::null());
        let o = cmd.output().unwrap();
        assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned()), (Some(0), format!("{n}\n")), "{kb}: {}", String::from_utf8_lossy(&o.stderr));
    }
    // What is nested deeper than that stack has room for is let go of one after the other.
    std::fs::write(home.0.join("deep.v2"), "let v = []\nfor i in 0..600000 { v = [v] }\nv = null\nprint(\"let go\")\n").unwrap();
    ok(run_in_home(&home.0, &["build", "deep.v2"], &[]));
    let got = finish(with_limit(program_command(&home.0.join("deep"), &home.0).current_dir(&home.0), libc::RLIMIT_AS, 80 << 20));
    assert_eq!(got, (Some(0), "let go\n".into(), String::new()));
    // The collector doesn't wait longer because of a long list of numbers that stays, which it has no need to look at.
    std::fs::write(home.0.join("bools.v2"), "let all = {flags: [true] * 30000000, me: null}\nall.me = all\nlet n = 0\nfor i in 0..8000 {\n    let c = {xs: [false] * 100000, me: null}\n    c.me = c\n    n += len(c.xs)\n}\nprint(n, len(all.flags))\n").unwrap();
    ok(run_in_home(&home.0, &["build", "bools.v2"], &[]));
    let got = finish(with_limit(program_command(&home.0.join("bools"), &home.0).current_dir(&home.0), libc::RLIMIT_AS, 300 << 20));
    assert_eq!(got, (Some(0), "800000000 30000000\n".into(), String::new()));
}

/// What a file and a program gave is let go of when nothing has it any more, and a loop over a text's lines makes no list
/// of them (5.8), which would need more than the limit here: in a run and in a built program. A text made in a buffer
/// keeps no room there (5.1).
#[test]
fn long_texts_and_their_lines_take_their_memory_once() {
    let again = "let n = 0\nfor i in 0..300 {\n    n += len(read_file(\"m.txt\")) + len(read_file(\"m.txt\", binary: true)) + len(exec([\"cat\", \"m.txt\"]).stdout)\n}\nprint(n)\n";
    let lines = "let n = 0\nfor line in (\"line\\n\" * 3_000_000).lines() { n += len(line) }\nlet known = from_json(\"[\\\"ab\\\\n\\\"]\")[0] * 3_000_000\n\
                 for i, line in known.lines() { n += i % 2 }\nprint(n)\n";
    let kept = "let s = \"abcdefg hi\" * 105000\nlet kept = []\nfor i in 0..60 { kept.push(to_json([s, i])); kept.push(to_json({n: i, s: s})) }\nprint(len(kept))\n";
    let text = "0123456789abcde\n".repeat(1 << 16);
    let home = home_with(&[("again.v2", again), ("lines.v2", lines), ("kept.v2", kept), ("m.txt", &text)]);
    for (name, want) in [("again", "943718400\n"), ("lines", "13500000\n"), ("kept", "120\n")] {
        ok(run_in_home(&home.0, &["build", &format!("{name}.v2")], &[]));
        for (program, args) in [(PathBuf::from(BIN), vec![format!("{name}.v2")]), (home.0.join(name), vec![])] {
            let mut cmd = program_command(&program, &home.0);
            cmd.args(&args).current_dir(&home.0);
            assert_eq!(finish(with_limit(&mut cmd, libc::RLIMIT_AS, 200 << 20)), (Some(0), want.into(), String::new()), "{program:?} {name}");
        }
    }
}

/// Big values made one after the other take the memory of those before (5.1), where malloc alone maps each anew, or gives
/// the kernel its heap's free end back each round: many lists of some KB, a dict that grows, two texts of one size, a text
/// cut to its length (`rows`), and ones a little longer each time, from each place in v2rt that asks malloc for them. What a
/// program has let go of teaches malloc too, though its heap has a hole at first (`hole`). Small ones of another size each
/// time take those of before too, also where malloc has them in several heaps, and where its first holes don't serve them and
/// nothing big was ever let go of (`apart`).
#[test]
fn values_made_anew_take_the_memory_of_those_before() {
    let src = r#"func new_pages() { return int(read_file("/proc/self/stat").split(") ")[1].split(" ")[7]) }
let way = args()[0]
let s = way in ["both", "part"] ? "abcdefg hi" * 400000 : ""
let falling = way == "sort" ? range(200000).map(i => -i) : []
let names = way in ["dict", "join", "pushed"] ? range(way == "pushed" ? 60000 : 20000).map(i => str(i)) : []
let grid = way == "grid" ? range(300).map(y => range(200).map(x => x * y)) : []
let line = "x" * 4000
let rows = way == "rows" ? range(800).map(y => line) : []
let load = n => range(way == "hole" ? n : 0).map(y => range(y, y + 400))
let clean = load(1500).map(r => r.copy())
let scaled = clean.map(r => r.copy())
let small = load(200)
let kept = range(way == "apart" ? 21 : 0).map(i => "z" * (100000 + i))
for i in range(len(kept) - 2, 0, -2) { kept.pop(i) }
func texts(pad, n) {
    let xs = []
    for k in 0..n { xs.push("${pad}${k}") }
    return len(xs)
}
func chain(pad, n) {
    let end = null
    for k in 0..n { end = [end, "${pad}${k}"] }
    return n
}
let ways = {
    grid: i => grid.map(r => r.copy()),
    dict: i => { let d = {}; for k in names { d[k] = 1 }; return d },
    both: i => [s.upper(), s.lower()],
    rows: i => to_json(rows),
    part: i => "a ${s[:3000000 + i * 2000]} b",
    sort: i => { let xs = falling.copy(); xs.sort(); return xs },
    join: i => names.join("-" * (120 + div(i, 4))),
    range: i => range(400000 + i * 500),
    times: i => "ab" * (1200000 + i * 1000),
    lengths: i => i % 5 == 0 ? [100, 80, 60, 40].map(n => texts("x" * n, 80000)) : 0,
    apart: i => chain("x" * [100, 80, 60, 40][i % 4], 40000),
    heaps: i => i % 2 == 0 ? texts("x" * [100, 80, 60, 40][div(i, 2) % 4], 500000) : 0,
    hole: i => small.map(r => r.copy()),
    pushed: i => { names.push(str(i)); names.sort() },
}
let make = ways[way]
// (From the first ones malloc learns the size. An older one's heap, glibc 2.35's, may grow once more after them, by where its holes lie.)
for i in 0..20 { make(i) }
let took = []
while len(took) == 0 || took[-1] >= 1500 && len(took) < 3 {
    let before = new_pages()
    for i in 20..50 { make(i) }
    took.push(new_pages() - before)
}
print(took[-1] < 1500 ? "few" : took)
"#;
    let home = home_with(&[("anew.v2", src)]);
    ok(run_in_home(&home.0, &["build", "anew.v2"], &[]));
    // (Each way in a process of its own: what comes first teaches malloc for all that follow.)
    for way in ["grid", "dict", "both", "rows", "part", "sort", "join", "range", "times", "lengths", "apart", "hole", "pushed", "heaps"] {
        // (A debug build would take long over `heaps`: `alloc.rs` has a test of that.)
        for (program, args) in [(PathBuf::from(BIN), vec!["anew.v2", way]), (home.0.join("anew"), vec![way])].into_iter().skip((way == "heaps") as usize) {
            let mut cmd = program_command(&program, &home.0);
            cmd.args(&args).current_dir(&home.0);
            assert_eq!(finish(without_huge_pages(&mut cmd)), (Some(0), "few\n".into(), String::new()), "{program:?} {way}");
        }
    }
}

/// Texts that grow side by side aren't there twice: a block that grows teaches malloc nothing (5.1), and gets one of its own
/// where malloc was taught by others that were let go of (`later`). Free chunks of small
/// blocks serve again though those between them are in use, and though malloc has holes that are others'. A copy made by
/// `parallel()` leaves alone what the program had freed before.
#[test]
fn growing_texts_free_chunks_and_copies_take_little_memory() {
    let src = r#"let mb = (file, what) => int(read_file("/proc/self/${file}").split(what)[1].split(null)[0]) / 1024
let texts = (n, pad) => range(n).map(i => "${1000000 + i}${pad}")
let way = args()[0]
let n = int(args()[1])
let took = []
if way == "grow" {
    let piece = "0123456789abcdef" * 64
    let a = ""
    let b = ""
    let c = ""
    let d = ""
    for i in 0..n { a += piece; b += piece; c += piece; d += piece }
    took.push(mb("status", "VmHWM:") - (len(a) + len(b) + len(c) + len(d)) / 1000000)
} elif way == "holes" {
    let more = range(150).map(i => "z" * (60000 + i))
    let xs = texts(n, "x" * 70)
    let kept = range(div(n, 1700)).map(i => xs[i * 1700])
    xs = null
    let before = mb("status", "VmRSS:")
    let ys = texts(div(n * 9, 20), "y" * 100)
    took.push(mb("status", "VmRSS:") - before)
} elif way == "later" {
    for i in 0..4000 { let row = "x" * 1600 }
    let before = mb("status", "VmRSS:")
    let grown = range(8).map(i => "")
    for i in 0..n { for k in 0..8 { grown[k] += "0123456789abcdef" } }
    took.push(mb("status", "VmHWM:") - before)
} elif way == "columns" {
    let before = mb("status", "VmRSS:")
    let columns = range(8).map(i => [])
    let more = (i) => { for xs in columns { xs.push(i) } }
    for i in 0..n { more(i) }
    took.push(mb("status", "VmHWM:") - before)
} else {
    let xs = texts(n, "")
    xs = null
    took = parallel([1, 2], i => {
        let before = mb("smaps_rollup", "Private_Dirty:")
        let ys = texts(div(n, 8), "x" * 50)
        return mb("smaps_rollup", "Private_Dirty:") - before
    })
}
print(max(took) < {grow: 22, holes: 5, later: 12.5, columns: n > 100000 ? 11 : 18, copies: 7}[way] ? "little" : took)
"#;
    // (A program with a block carries the runtime, which makes its copies.)
    let home = home_with(&[("memory.v2", src), ("carried.v2", &format!("let lua = has_lang(\"lua\")\n{src}"))]);
    ok(run_in_home(&home.0, &["build", "memory.v2"], &[]));
    ok(run_in_home(&home.0, &["build", "carried.v2"], &[]));
    // (The chunks are looked at when they have doubled, and those of a run hold more texts: a number for each.)
    for (way, run, built) in [("grow", "9400", "9400"), ("holes", "616000", "494000"), ("copies", "240000", "240000"), ("later", "70000", "70000"), ("columns", "66000", "132000")] {
        for (program, args) in [(PathBuf::from(BIN), vec!["memory.v2", way, run]), (home.0.join("memory"), vec![way, built]), (home.0.join("carried"), vec![way, built])] {
            let mut cmd = program_command(&program, &home.0);
            cmd.args(&args).current_dir(&home.0);
            assert_eq!(finish(without_huge_pages(&mut cmd)), (Some(0), "little\n".into(), String::new()), "{program:?} {way}");
        }
    }
}

/// The frame a function keeps has room for its own names alone, and the collector notes little about each value it
/// goes over, about a list that only one value holds and that leads nowhere nothing (5.1). A part of a list has room for
/// its own items alone.
#[test]
fn many_functions_and_much_data_take_little_memory() {
    let functions = "let fs = []\nfor i in 0..300000 { fs.push(() => i) }\nprint(len(fs), fs[7]())\n";
    let data = "let fs = []\nfor i in 0..3 { fs.push(() => i) }\nlet rows = []\nfor i in 0..600000 { rows.push([i]) }\nprint(len(rows), fs[2]())\n";
    let parts = "let xs = [1, \"a\", 2.5]\nlet parts = []\nfor i in 0..500000 { parts.push(xs[i % 3:i % 3 + 1]) }\nprint(len(parts), parts[4])\n";
    let home = home_with(&[("functions.v2", functions), ("data.v2", data), ("parts.v2", parts)]);
    for (name, limit, want) in [("functions", 145, "300000 7\n"), ("data", 160, "600000 2\n"), ("parts", 117, "500000 [\"a\"]\n")] {
        let mut cmd = program_command(Path::new(BIN), &home.0);
        cmd.arg(format!("{name}.v2")).current_dir(&home.0);
        assert_eq!(finish(with_limit(&mut cmd, libc::RLIMIT_AS, limit << 20)), (Some(0), want.into(), String::new()), "{name}");
    }
}

/// v2rt's dealings with malloc, as alloc.rs's tests of its own: `mapped` tells a block that malloc mapped by itself from one of its
/// heap at the same place of a page, 1 in 256; and no chunk is mapped by itself, however much is free at the heap's end: 32 bytes
/// less each time, 256 KB in all, so malloc makes its heap longer meanwhile.
#[test]
fn a_built_program_takes_its_chunks_from_the_heap() {
    needs!("c");
    let src = format!("#include \"{}/src/build/v2rt/value.c\"\n", env!("CARGO_MANIFEST_DIR"))
        + r#"int main(void) {
    void *volatile kept;
    int own = 0, there = 0, wrong = !mapped(malloc(64 << 20));
    for (int i = 0; i < 8000; i++) {
        fresh_left = nchunks = 0;
        batch(1);
        own += (((volatile size_t *)chunks)[-1] & 2) != 0;
        free(chunks);
        chunks = NULL;
        kept = malloc(8);
    }
    for (int i = 0; i < 2000; i++) {
        void *p = malloc(4104);
        if ((uintptr_t)p % 4096 == 16) there++, wrong += mapped(p);
    }
    printf("%d %d %d\n", own, there > 0, wrong);
}
"#;
    let home = home_with(&[("look.c", &src)]);
    // (What the rest of the runtime has isn't linked: nothing that main reaches uses it.)
    let args = ["-std=gnu11", "-w", "-O1", "-ffunction-sections", "-Wl,--gc-sections", "look.c", "-o", "look"];
    let built = Command::new("cc").args(args).current_dir(&home.0).output().unwrap();
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    assert_eq!(finish(&mut Command::new(home.0.join("look"))), (Some(0), "0 1 0\n".into(), String::new()));
}

/// Memory that small blocks of one size had serves another size once it is free again (5.1): ten times 20 MB of texts, each
/// time longer ones, and half of those before, fit into 150 MB, though what is freed is kept in lists by its size. The few
/// texts that stay in use are left alone.
#[test]
fn texts_of_other_lengths_take_the_memory_of_those_before() {
    let src = "let n = 0\nlet old = []\nlet kept = []\nfor k in 1..11 {\n    let base = \"x\" * (16 * k)\n    let xs = []\n    \
               for i in 0..div(20000000, 16 * k + 40) { xs.push(\"${base}${10000000 + i}\") }\n    n += len(xs)\n    old = []\n    \
               for i in 0..len(xs) {\n        if i % 2 == 0 { old.push(xs[i]) }\n        \
               if i % 40000 == 7 { kept.push([base + str(10000000 + i), xs[i]]) }\n    }\n}\n\
               print(n, len(kept), kept.filter(x => x[0] != x[1]))\n";
    let (code, _, err, home) = run_with_files(&[("phases.v2", src)], &["build", "phases.v2"]);
    assert_eq!(code, Some(0), "{err}");
    for (program, args) in [(BIN.into(), &["phases.v2"][..]), (home.0.join("phases"), &[])] {
        let mut cmd = program_command(&program, &home.0);
        cmd.args(args).current_dir(&home.0);
        assert_eq!(finish(with_limit(&mut cmd, libc::RLIMIT_AS, 150 << 20)), (Some(0), "1827542 49 []\n".into(), String::new()), "{args:?}");
    }
}

/// A big text of the module's that an object has in a list of its own counts among what lives (5.1): else each such object
/// brings a collection, which goes over all the program's data.
#[test]
fn objects_over_a_big_text_bring_no_collection_each() {
    let src = "let text = \"word \" * 2000000\nlet rows = range(50000).map(i => [i])\nfunc parser(part) {\n    let parts = [part]\n    let p = {at: 0}\n    \
               p.next = () => { p.at += 1; return parts[0][p.at - 1] }\n    return p\n}\nfor i in 0..4000 { parser(text) }\nprint(len(rows))\n";
    let home = home_with(&[("parsers.v2", src)]);
    let mut cmd = program_command(Path::new(BIN), &home.0);
    cmd.arg("parsers.v2").current_dir(&home.0);
    // (Seconds of the CPU's time: this takes 0.05, and one collection for each object 11.)
    assert_eq!(finish(with_limit(&mut cmd, libc::RLIMIT_CPU, 3)), (Some(0), "50000\n".into(), String::new()));
}

/// A text that garbage alone holds goes with it, though a dict there has it as a key too (5.1): were it taken for alive,
/// each collection would put the next one further off.
#[test]
fn garbage_with_texts_as_keys_takes_little_memory() {
    let src = "func seen(text) {\n    let d = {}\n    d[text] = text\n    let xs = range(1000)\n    d.count = () => len(d) + len(xs)\n    \
               return d\n}\nfor i in 0..1000 { seen(\"x\" * 160000 + str(i)) }\nprint(\"done\")\n";
    let home = home_with(&[("keys.v2", src)]);
    let mut cmd = program_command(Path::new(BIN), &home.0);
    cmd.arg("keys.v2").current_dir(&home.0);
    // (All the texts take 160 MB, and those between two collections 16.)
    assert_eq!(finish(with_limit(&mut cmd, libc::RLIMIT_AS, 100 << 20)), (Some(0), "done\n".into(), String::new()));
}

/// An `exec` that can't start its program leaves none of the pipes it made open: with room for 7 or 8 descriptors
/// (three are the standard streams) a file can still be read after several.
#[test]
fn a_built_programs_exec_that_cant_start_closes_its_pipes() {
    let src = "let failed = 0\nfor i in 0..5 {\n    try { exec([\"cat\"], \"text\") } catch e { failed += 1 }\n    try { exec([\"cat\"]) } catch e { failed += 1 }\n}\n\
               print(failed, read_file(\"t.txt\"))\n";
    let (code, _, err, home) = run_with_files(&[("x.v2", src), ("t.txt", "read")], &["build", "x.v2"]);
    assert_eq!(code, Some(0), "{err}");
    for room in [7, 8] {
        let mut cmd = program_command(Path::new("sh"), &home.0);
        cmd.args(["-c", &format!("ulimit -n {room}; exec ./x")]).current_dir(&home.0).stdin(Stdio::null());
        let o = cmd.output().unwrap();
        assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).as_ref()), (Some(0), "10 read\n"), "{room}: {}", String::from_utf8_lossy(&o.stderr));
    }
}

/// `exec` in a built program has no helper threads, which a limit on memory or on the stack can keep from starting or
/// crash: its program's input and both outputs still go through.
#[test]
fn a_built_programs_exec_works_under_tight_limits() {
    let src = "let r = exec([\"tee\", \"/dev/stderr\"], \"x\" * 300000)\nprint(r.code, len(r.stdout), len(r.stderr))\n";
    let (code, _, err, home) = run_with_files(&[("x.v2", src)], &["build", "x.v2"]);
    assert_eq!(code, Some(0), "{err}");
    for limit in ["-v 28000", "-v 34000", "-s 64"] {
        let mut cmd = program_command(Path::new("sh"), &home.0);
        cmd.args(["-c", &format!("ulimit {limit}; exec timeout 20 ./x")]).current_dir(&home.0).stdin(Stdio::null());
        let o = cmd.output().unwrap();
        assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).as_ref()), (Some(0), "0 300000 300000\n"), "{limit}: {}", String::from_utf8_lossy(&o.stderr));
    }
}

/// A read past the most V2 reads at once (5.10; here 64 MiB) asks for no more memory than that: under a limit on it the
/// error comes, not the program's end.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_MAX_READ cap exists in debug builds only")]
fn a_built_programs_read_past_the_most_needs_no_more_memory() {
    let src = "for f in [() => read_file(\"/dev/zero\"), () => exec([\"cat\", \"/dev/zero\"])] {\n    try { f() } catch e { print(e.type) }\n}\n";
    let (code, _, err, home) = run_with_files(&[("x.v2", src)], &["build", "x.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let mut cmd = program_command(Path::new("sh"), &home.0);
    cmd.args(["-c", "ulimit -v 120000; exec ./x"]).env("V2_TEST_MAX_READ", (64 << 20).to_string()).current_dir(&home.0).stdin(Stdio::null());
    let o = cmd.output().unwrap();
    assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).as_ref()), (Some(0), "IOError\nIOError\n"), "{}", String::from_utf8_lossy(&o.stderr));
}

/// 8.3: an inherited `SIGCHLD = SIG_IGN` would have the kernel reap `exec`'s programs at once, and their exit codes with them.
#[test]
fn exec_sees_exit_codes_where_sigchld_was_ignored() {
    use std::os::unix::process::CommandExt;
    let src = "print(exec([\"sh\", \"-c\", \"exit 7\"]).code, exec([\"sh\", \"-c\", \"kill -9 $$\"]).code)\n";
    let (code, _, err, home) = run_with_files(&[("x.v2", src)], &["build", "x.v2"]);
    assert_eq!(code, Some(0), "{err}");
    for (program, args) in [(PathBuf::from(BIN), &["x.v2"][..]), (home.0.join("x"), &[])] {
        let mut cmd = program_command(&program, &home.0);
        cmd.args(args).current_dir(&home.0).stdin(Stdio::null());
        // SAFETY: signal is async-signal-safe and touches only the child.
        unsafe {
            cmd.pre_exec(|| {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                Ok(())
            });
        }
        let o = cmd.output().unwrap();
        assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).as_ref()), (Some(0), "7 137\n"), "{program:?}: {}", String::from_utf8_lossy(&o.stderr));
    }
}

/// 5.9, 5.11: a module imported where the stack guard already stops calls isn't run, and the call stack
/// stays as it was: the trace of the next error names its function.
#[test]
fn an_import_at_the_stack_guard_is_refused_in_a_built_program() {
    let home = TempHome::new();
    let src = "let said = false\nfunc f(n) {\n    try { return f(n + 1) } catch e {\n        if !said {\n            said = true\n\
               \x20           try {\n                import \"m.v2\" as m\n                print(\"ran\", m.v)\n            } catch x { print(\"refused\", x.type) }\n\
               \x20       }\n        return n\n    }\n}\nf(0)\nfunc g() { throw error(\"E\", \"after\") }\ng()\n";
    std::fs::write(home.0.join("a.v2"), src).unwrap();
    std::fs::write(home.0.join("m.v2"), "let v = 7\n").unwrap();
    let b = v2_command(&home.0).args(["build", "a.v2"]).current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(b.status.code(), Some(0), "{}", String::from_utf8_lossy(&b.stderr));
    // Under the first limit the guard is what stops f, under the second the count of calls.
    for kb in [12_000, 4_000_000u64] {
        let (code, stdout, stderr) = finish(with_limit(program_command(&home.0.join("a"), &home.0).current_dir(&home.0), libc::RLIMIT_AS, kb << 10));
        assert_eq!((code, stdout.as_str()), (Some(1), "refused RecursionError\n"), "{kb}: {stderr}");
        assert!(stderr.ends_with("\n  at g (a.v2:15)\n  at a.v2:16\n"), "{kb}: {stderr}");
    }
}

#[test]
fn a_virtual_memory_limit_gets_a_smaller_interpreter_stack() {
    // main.rs: under ulimit -v 260000 (254 MiB) the 256 MiB stack can't be reserved, so the
    // interpreter starts on a smaller one, and the script runs.
    let home = home_with(&[("m.v2", "func f(n) {\n    return n == 0 ? 0 : 1 + f(n - 1)\n}\nprint(f(1000))\n")]);
    let (code, stdout, stderr) = finish(with_limit(v2_command(&home.0).arg("m.v2").current_dir(&home.0), libc::RLIMIT_AS, 260_000 << 10));
    assert_eq!((code, stdout.as_str()), (Some(0), "1000\n"), "{stderr}");
    // Round 15: the stack is at most a quarter of the limit, so deep recursion under 400 MB ends
    // in V2's own error (or works), not in an abort ("memory allocation of 104 bytes failed",
    // exit 134) once the heap is used up; under 50 MB too, as glibc then keeps one malloc arena
    // (each holds 64 MiB of address space), and the error says why it came early.
    std::fs::write(home.0.join("d.v2"), "func f(n) {\n    if n == 0 { return 0 }\n    return 1 + f(n - 1)\n}\nprint(f(9000))\n").unwrap();
    for (mb, must_fail) in [(400u64, false), (50, true)] {
        let (code, stdout, stderr) = finish(with_limit(v2_command(&home.0).arg("d.v2").current_dir(&home.0), libc::RLIMIT_AS, mb << 20));
        match code {
            Some(0) if !must_fail => assert_eq!(stdout, "9000\n"),
            Some(1) => assert!(stderr.contains("RecursionError: maximum call depth exceeded at ") && stderr.contains("(ulimit -v) left V2 a smaller stack"), "{mb} MB: {stderr}"),
            other => panic!("{mb} MB: {other:?} {stderr}"),
        }
    }
    // Round 16: Node.js can't start under 400 MB, and the error names the limit.
    needs!("js");
    std::fs::write(home.0.join("j.v2"), "print(@js { 1 })\n").unwrap();
    let (code, _, stderr) = finish(with_limit(v2_command(&home.0).arg("j.v2").current_dir(&home.0), libc::RLIMIT_AS, 400 << 20));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("a memory limit (ulimit -v) of 400 MB is set for this shell, and Node.js reserves about 1 GB as it starts: raise it"), "{stderr}");
}

#[test]
fn a_function_with_very_many_trys_counts_right() {
    // Phase 4.3 review: 33,000 trys in one function wrapped compiled code's handler numbers
    // (errors went to another try's handler: a count of 232, not 33000). Such a function is now
    // too big to compile and stays on the walker.
    let home = TempHome::new();
    let mut src = String::from("func f() {\n    let count = 0\n");
    for i in 0..33_000 {
        src.push_str(&format!("    try {{\n        if count == {i} {{ throw \"t\" }}\n    }} catch e {{\n        count += 1\n    }}\n"));
    }
    src.push_str("    return count\n}\nprint(f())\n");
    std::fs::write(home.0.join("t.v2"), src).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["t.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "33000\n"), "{stderr}");
}

#[test]
fn another_users_v2_toml_is_skipped() {
    // 10.6 (security review), 18.1: the search for v2.toml went up to /, so one another user put
    // in /tmp (or a shared folder) chose the programs that run as engines, the C compiler of a
    // cached run too. V2 reads only the user's or root's; another's is passed over, the search
    // goes on, and doctor names it. A debug build takes V2_TEST_UID as the user's id, so these
    // files are another user's.
    let home = home_with(&[("v2.toml", "[lang.py]\nbogus = 1\n"), ("app.v2", "print(\"ran\")\n")]);
    let (code, stdout, stderr) = run_in_home(&home.0, &["app.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "the user's own v2.toml is read: {stderr}");
    let other: &[(&str, &std::ffi::OsStr)] = &[("V2_TEST_UID", std::ffi::OsStr::new("4242"))];
    let (code, stdout, stderr) = run_in_home(&home.0, &["app.v2"], other);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "ran\n", ""));
    let stdout = ok(run_in_home(&home.0, &["doctor"], other)).0;
    let file = home.0.join("v2.toml");
    assert!(stdout.contains(&format!("  config: skipped {}: it belongs to another user, and V2 reads only yours or root's\n", file.display())), "{stdout}");
    assert!(stdout.contains("config file: none\n"), "{stdout}");
}

#[test]
fn an_error_report_escapes_the_terminals_control_characters() {
    // 10.6 (security review): text an error quotes from data printed raw in the report, so a key
    // or int()'s argument read from a file could retitle the terminal, clear it or write the
    // clipboard (OSC 52). The report shows control and bidi characters escaped, as it shows a
    // file's name (2.4); its line breaks and tabs stay, and e.message keeps the text.
    let src = "let bad = \"x\\u{1b}]0;owned\\u{7}\\u{1b}[2J\\u{202e}y\"\ntry {\n    print({\"a\": 1}[bad])\n} catch e {\n    print(len(e.message) > len(\"key '' not found\"), \"\\u{1b}\" in e.message)\n}\nprint(int(bad))\n";
    let home = home_with(&[("ctl.v2", src)]);
    for (_, mut cmd) in built_kinds(&home, "ctl") {
        let (code, stdout, err) = finish(&mut cmd);
        assert_eq!((code, stdout.as_str()), (Some(1), "true true\n"), "{err}");
        assert!(!err.contains(['\u{1b}', '\u{7}', '\u{202e}']), "a control character reached the terminal: {err:?}");
        assert!(err.contains("ValueError: invalid int: 'x\\u{1b}]0;owned\\u{7}\\u{1b}[2J\\u{202e}y'"), "{err}");
    }
    // A thrown message's line break and tab stay.
    let home = home_with(&[("lines.v2", "throw error(\"ValueError\", \"two\\nlines\\tand \\u{1b}[31mred\")\n")]);
    let (_, _, err) = run_in_home(&home.0, &["lines.v2"], &[]);
    assert!(err.contains("ValueError: two\n") && err.contains("    lines\tand \\u{1b}[31mred\n"), "{err}");
    // A SyntaxError quotes the script: its message, and its hint.
    let home = home_with(&[("key.v2", "lang r { \"a\\u{1b}[31mb\": 1 }\n"), ("from.v2", "import x from \"a\\u{1b}[31mb\"\n")]);
    for (args, want) in [
        (&["key.v2"][..], "key.v2:1:10: SyntaxError: unknown key 'a\\u{1b}[31mb' in lang r\n"),
        (&["check", "key.v2"], "key.v2:1:10: SyntaxError: unknown key 'a\\u{1b}[31mb' in lang r\n"),
        (&["from.v2"], "\n  hint: V2 imports a JavaScript default export with import default as x from js.\"a\\u{1b}[31mb\"\n"),
    ] {
        let (_, _, err) = run_in_home(&home.0, args, &[]);
        assert!(err.contains(want) && !err.contains('\u{1b}'), "{err:?}");
    }
}

#[test]
fn v2_build_never_writes_through_a_planted_link() {
    // 10.6 (security review): `v2 build` staged its program as `.app.tmp<pid>` with fs::copy,
    // which follows a link: another user who can write the folder (a shared one) planted links for
    // the next pids and got their target overwritten with the program, mode 0755. The staged file
    // is now a new one of V2's own (O_EXCL), whatever is there.
    let home = home_with(&[("app.v2", "print(\"hi\")\n"), ("victim.txt", "mine\n")]);
    let last: u32 = std::fs::read_to_string("/proc/sys/kernel/ns_last_pid").unwrap().trim().parse().unwrap();
    let range = last + 1..last + 2000;
    for pid in range.clone() {
        for name in [format!(".app.tmp{pid}"), format!(".app.tmp{pid}-0"), format!(".app.tmp{pid}-1")] {
            std::os::unix::fs::symlink("victim.txt", home.0.join(name)).unwrap();
        }
    }
    let child = v2_command(&home.0).args(["build", "app.v2"]).current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let pid = child.id();
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(120)).unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(std::fs::read(home.0.join("victim.txt")).unwrap() == b"mine\n", "the build wrote through a link");
    let app = std::fs::symlink_metadata(home.0.join("app")).unwrap();
    assert!(app.is_file(), "app isn't a file of its own");
    let ran = program_command(&home.0.join("app"), &home.0).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&ran.stdout), "hi\n");
    if !range.contains(&pid) {
        eprintln!("note: the build's pid {pid} was outside the planted range; the links weren't in its way");
    }
}

#[test]
fn a_long_missing_key_costs_its_length() {
    // 10.6 (security review): a missed key's "did you mean" compared it with each key of about its
    // length over a whole (n+1) x (m+1) table: two keys of 32,768 characters, data a script reads,
    // aborted v2 and the built program under ulimit -v 1 GB. Only the cells within 3 of the
    // diagonal count (5.9).
    let src = "func long(c) {\n    let s = c\n    while len(s) < 20000 {\n        s = s + s\n    }\n    return s\n}\nlet table = {[long(\"b\")]: 1, [long(\"a\") + \"x\"]: 2}\ntry {\n    print(table[long(\"a\")])\n} catch e {\n    print(e.type, \"did you mean\" in e.message)\n}\n";
    let home = home_with(&[("miss.v2", src)]);
    for (_, mut cmd) in built_kinds(&home, "miss") {
        let (code, stdout, stderr) = finish(with_limit(&mut cmd, libc::RLIMIT_AS, 1 << 30));
        assert_eq!((code, stdout.as_str()), (Some(0), "KeyError true\n"), "{stderr}");
    }
}

#[test]
fn a_growing_strings_len_is_kept_as_it_grows() {
    // 10.7: a loop that tests the length of a string `+=` grows was quadratic. len() walked the
    // text, and in v2 its char cache entry made the next append copy the string: 800,000
    // appends took 10 s, 255 s with "é", and built programs recounted after each append. A grown
    // string keeps its count (5.4), and `t[len(t) - 1]` of an ASCII one makes no cache entry.
    let src = "let s = \"\"\nwhile len(s) < 2000000 {\n    s += \"é\"\n}\nlet t = \"\"\nwhile len(t) < 2000000 {\n    t += \"x\"\n    if t[len(t) - 1] != \"x\" {\n        print(\"wrong\")\n    }\n}\nprint(len(s), s[1999999], len(t))\n";
    let home = home_with(&[("grow.v2", src)]);
    for (kind, mut cmd) in built_kinds(&home, "grow") {
        let since = Instant::now();
        let out = wait_with_timeout(start(&mut cmd), Vec::new(), Duration::from_secs(60));
        let took = since.elapsed();
        let out = out.unwrap_or_else(|e| panic!("{kind}: 2,000,000 appends {e} (len() walks the string)"));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "2000000 é 2000000\n", "{kind}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(took < Duration::from_secs(30), "{kind}: {took:?} for 2,000,000 appends (len() walks the string)");
    }
}

#[test]
fn a_float_reads_its_whole_exponent() {
    // 10.7: Rust's parser, which float() and the lexer used, stops reading an exponent at
    // 655,360: "1" + a million zeros + "e-1000000" was inf in v2, and 1.0 built (strtod); such a
    // literal was "out of range".
    let home = TempHome::new();
    let calls = "let zeros = \"0\"\nwhile len(zeros) < 1000000 {\n    zeros = zeros + zeros\n}\nzeros = zeros[0:1000000]\nprint(float(\"1\" + zeros + \"e-1000000\"), float(\"-0.\" + zeros + \"25e1000001\"), float(\" 1\" + zeros[0:655360] + \"e-655360\\n\"))\n";
    let literal = format!("print(1{}e-700000)\n", "0".repeat(700_000));
    for (name, src, want) in [("calls", calls.to_string(), "1.0 -2.5 1.0\n"), ("literal", literal, "1.0\n")] {
        std::fs::write(home.0.join(format!("{name}.v2")), src).unwrap();
        for (kind, mut cmd) in built_kinds(&home, name) {
            let (code, stdout, stderr) = finish(&mut cmd);
            assert_eq!((code, stdout.as_str()), (Some(0), want), "{name}, {kind}: {stderr}");
        }
    }
}

#[test]
fn a_long_expression_runs_under_a_memory_limit() {
    // Phase 4 review: compiling a body recurses over its AST, and under ulimit -v 200 MB (a
    // 16 MiB interpreter stack) a 6,000-term sum overflowed the stack while compiling, where the
    // walker runs it. Compiling now gives up at the stack guard's line, and the walker runs it.
    let home = TempHome::new();
    let sum = vec!["1"; 6000].join(" + ");
    std::fs::write(home.0.join("c.v2"), format!("func f(x) {{\n    return x + {sum}\n}}\nprint(f(1))\n")).unwrap();
    let (code, stdout, stderr) = finish(with_limit(v2_command(&home.0).arg("c.v2").current_dir(&home.0), libc::RLIMIT_AS, 200 << 20));
    assert_eq!((code, stdout.as_str()), (Some(0), "6001\n"), "{stderr}");
}

#[test]
fn doctor_starts_node_under_a_memory_limit() {
    // Round 19, 19.2: `node --version` answers under a limit too small for Node.js to start,
    // so doctor also runs `node -e 0` then: one that can't start is broken, with the run's words
    // about the limit. This node dies as Node.js does there (SIGTRAP), except for --version.
    let home = TempHome::new();
    let bin = home.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let node = bin.join("node");
    std::fs::write(&node, "#!/bin/sh\n[ \"$1\" = --version ] && { echo v22.13.0; exit 0; }\nkill -TRAP $$\n").unwrap();
    executable(&node);
    let doctor = |limit: Option<libc::rlim_t>| {
        let mut cmd = v2_command(&home.0);
        cmd.arg("doctor").current_dir(&home.0).env("PATH", &bin).env_remove("NODE_OPTIONS").stdin(Stdio::null());
        if let Some(bytes) = limit {
            with_limit(&mut cmd, libc::RLIMIT_AS, bytes);
        }
        ok(finish(&mut cmd)).0
    };
    // No limit: --version is all doctor asks.
    let stdout = doctor(None);
    assert_eq!(doctor_rows(&stdout)["js"][0], "ok", "{stdout}");
    let stdout = doctor(Some(400 << 20));
    let rows = doctor_rows(&stdout);
    assert_eq!((rows["js"][0].as_str(), rows["ts"][0].as_str()), ("broken", "broken"), "{stdout}");
    let notes = format!(
        "\n  js: {} -e 0 failed (killed by signal 5 (SIGTRAP))\n  js: fix: a memory limit (ulimit -v) of 400 MB is set for this shell, and Node.js reserves about 1 GB as it starts: raise it\n",
        node.display()
    );
    assert!(stdout.contains(&notes), "{stdout}");
    assert!(stdout.contains("\n  ts: @ts blocks run on the js language: see js above\n"), "{stdout}");
    // Node.js can also stand still there: the run's time-out names the limit too.
    std::fs::write(&node, "#!/bin/sh\n[ \"$1\" = --version ] && { echo v22.13.0; exit 0; }\nexec /bin/sleep 60\n").unwrap();
    write_files(&home.0, &[("v2.toml", "[lang.js]\nstartup_timeout = 0.3\n"), ("j.v2", "print(@js { 1 })\n")]);
    let (code, _, stderr) = finish(with_limit(v2_command(&home.0).arg("j.v2").current_dir(&home.0).env("PATH", &bin), libc::RLIMIT_AS, 400 << 20));
    assert_eq!(code, Some(1), "{stderr}");
    let says = format!("TimeoutError: language 'js' did not start within 0.3 s ({}); raise [lang.js] startup_timeout if it is only slow; a memory limit (ulimit -v) of 400 MB is set", node.display());
    assert!(stderr.contains(&says), "{stderr}");
}

#[test]
fn a_library_that_cant_be_mapped_under_a_memory_limit_names_the_limit() {
    // Round 23, 7.8: under ulimit -v, Node.js's loader says "failed to map segment from shared
    // object", or Node.js dies of a signal before it answers --version: the limit, in a run and
    // in doctor alike, once, never "isn't installed", also for a configured command. Without a
    // limit, or under one far above what Node.js needs, no fix names a cause the skipped lines
    // don't show (the review).
    let home = TempHome::new();
    let (first, second) = (home.0.join("bin1"), home.0.join("bin2"));
    let crashes = first.join("node");
    let unmapped = second.join("node");
    for (dir, file, text) in [
        (&first, &crashes, "#!/bin/sh\nkill -SEGV $$\n"),
        (&second, &unmapped, "#!/bin/sh\necho \"$0: error while loading shared libraries: libbrotlienc.so.1: failed to map segment from shared object\" >&2\nexit 127\n"),
    ] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(file, text).unwrap();
        executable(file);
    }
    std::fs::write(home.0.join("j.v2"), "print(@js { 1 })\n").unwrap();
    let path = std::env::join_paths([&first, &second]).unwrap();
    let v2_with = |args: &[&str], limit: Option<libc::rlim_t>, command: Option<&Path>| {
        let mut cmd = v2_command(&home.0);
        cmd.args(args).current_dir(&home.0).env("PATH", &path).env_remove("NODE_OPTIONS").stdin(Stdio::null());
        if let Some(node) = command {
            cmd.env("V2_LANG_JS", node);
        }
        if let Some(bytes) = limit {
            with_limit(&mut cmd, libc::RLIMIT_AS, bytes);
        }
        finish(&mut cmd)
    };
    let v2 = |args: &[&str], limit: Option<libc::rlim_t>| v2_with(args, limit, None);
    let limit = "fix: a memory limit (ulimit -v) of 1024 MB is set for this shell, and Node.js reserves about 1 GB as it starts: raise it\n";
    let stdout = ok(v2(&["doctor"], Some(1 << 30))).0;
    assert_eq!(stdout.matches(&format!("  js: {limit}")).count(), 1, "{stdout}");
    assert!(!stdout.contains("isn't installed") && !stdout.contains("repair that"), "{stdout}");
    let (code, _, stderr) = v2(&["j.v2"], Some(1 << 30));
    assert_eq!(code, Some(3), "{stderr}");
    assert_eq!(stderr.matches(limit).count(), 1, "{stderr}");
    assert!(!stderr.contains("isn't installed"), "{stderr}");
    // A configured command: doctor shows the run's fix line too, each program's.
    for node in [&crashes, &unmapped] {
        let stdout = ok(v2_with(&["doctor"], Some(1 << 30), Some(node))).0;
        assert_eq!(stdout.matches(&format!("  js: {limit}")).count(), 1, "{stdout}");
        let (code, _, stderr) = v2_with(&["j.v2"], Some(1 << 30), Some(node));
        assert_eq!(code, Some(3), "{stderr}");
        assert_eq!(stderr.matches(limit).count(), 1, "{stderr}");
    }
    // No limit, or one far above what Node.js needs (8 GB): the skipped lines say what went
    // wrong, and doctor's fix is the general one.
    for limit in [None, Some(8 << 30)] {
        let stdout = ok(v2(&["doctor"], limit)).0;
        assert!(!stdout.contains("memory limit") && !stdout.contains("can't load"), "{stdout}");
        assert!(stdout.contains("\n  js: fix: repair that Node.js, or install one: "), "{stdout}");
        let (code, _, stderr) = v2(&["j.v2"], limit);
        assert_eq!(code, Some(3), "{stderr}");
        assert!(!stderr.contains("memory limit") && !stderr.contains("fix:"), "{stderr}");
        let stdout = ok(v2_with(&["doctor"], limit, Some(&crashes))).0;
        assert!(!stdout.contains("memory limit") && !stdout.contains("fix:"), "{stdout}");
    }
}

#[test]
fn a_write_past_the_file_size_limit_is_an_ioerror() {
    // INTERNALS 8.3: V2 ignores SIGXFSZ, so a write past ulimit -f fails with EFBIG, an IOError
    // the script can catch, instead of killing v2.
    let src = "try {\n    write_file(\"big.out\", \"x\" * 1048576)\n} catch e {\n    print(e.type, \"|\", e.hint)\n}\n";
    let home = home_with(&[("f.v2", src)]);
    let (code, stdout, stderr) = finish(with_limit(v2_command(&home.0).arg("f.v2").current_dir(&home.0), libc::RLIMIT_FSIZE, 100 << 10));
    assert_eq!((code, stdout.as_str()), (Some(0), "IOError | the file size limit (ulimit -f) stops it: raise the limit, or write less\n"), "{stderr}");
}

#[test]
fn a_python_that_never_answers_is_noted_in_the_run() {
    // INTERNALS 7.6: a hit on PATH whose --version probe times out costs the run its 10 s, so the
    // run says so on stderr, and goes on with the next one. Its folder's name can't act on the
    // terminal (2.1).
    needs!("py");
    let home = TempHome::new();
    let slow = home.0.join("slow\u{1b}[2J");
    std::fs::create_dir_all(&slow).unwrap();
    std::fs::write(slow.join("python3"), "#!/bin/sh\nsleep 60\n").unwrap();
    executable(slow.join("python3"));
    std::fs::write(home.0.join("p.v2"), "print(@py { 1 + 1 })\n").unwrap();
    let path = format!("{}:{}", slow.display(), std::env::var("PATH").unwrap_or_default());
    let (code, stdout, stderr) = run_in_home(&home.0, &["p.v2"], &[("PATH", std::ffi::OsStr::new(&path))]);
    assert_eq!((code, stdout.as_str()), (Some(0), "2\n"), "{stderr}");
    let note = format!("note: {} didn't answer --version in 10 s, so V2 used ", slow.join("python3").display()).replace('\u{1b}', "\\u{1b}");
    assert!(stderr.starts_with(&note) && stderr.ends_with(" (v2 doctor lists what it skips)\n"), "{stderr}");
}

#[test]
fn a_deleted_current_folder_is_said() {
    // INTERNALS 19.1: a terminal still in a folder that was deleted.
    let home = TempHome::new();
    let script = format!("mkdir gone && cd gone && rmdir ../gone && exec \"{}\" hello.v2", BIN);
    let out = Command::new("sh").arg("-c").arg(script).current_dir(&home.0).env("HOME", &home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "v2: cannot find 'hello.v2': the current folder no longer exists (it was deleted or moved)\ncd to another folder, or give the script's full path\n"
    );
}

#[test]
fn exit_inside_a_call_from_python_writes_its_open_files() {
    // Round 23: exit(n) in a V2 function Python called ends the worker without unwinding (9.10),
    // yet what its open files still buffer is written, as at the end of a Python script: a file
    // a definition block opened, and text and binary files opened in the call.
    needs!("py");
    let src = "func bye() {\n    exit(3)\n}\n@py keeper {\n    @import { bye } from v2\n    import atexit\n    f = open(\"top.txt\", \"w\")\n    f.write(\"written at the top level\")\n    atexit.register(lambda: open(\"atexit.txt\", \"w\").write(\"atexit ran\"))\n    def deep():\n        g = open(\"call.txt\", \"w\", encoding=\"utf-8\")\n        g.write(\"written in the call é\")\n        b = open(\"call.bin\", \"wb\")\n        b.write(b\"bytes\")\n        bye()\n    @export { deep }\n}\nimport { deep } from keeper\nprint(\"before\")\ndeep()\nprint(\"not reached\")\n";
    let (code, stdout, stderr, home) = run_with_files(&[("flush.v2", src)], &["flush.v2"]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(3), "before\n", ""));
    let read = |name: &str| std::fs::read(home.0.join(name)).unwrap_or_default();
    assert_eq!(read("atexit.txt"), b"atexit ran");
    assert_eq!(read("top.txt"), b"written at the top level");
    assert_eq!(String::from_utf8_lossy(&read("call.txt")), "written in the call é");
    assert_eq!(read("call.bin"), b"bytes");
}

#[test]
fn exit_inside_a_call_from_python_writes_a_file_open_before_the_worker() {
    // 9.10: a file that sitecustomize opened too, though what is there when the worker is ready is
    // out of the collector's sight from then on (14.3).
    needs!("py");
    let site = "import sys\nif \"-c\" not in sys.argv[:1]:\n    LOG = open(\"site.txt\", \"w\")\n    LOG.write(\"from the start\")\n";
    let src = "func bye() {\n    exit(3)\n}\n@py keeper {\n    @import { bye } from v2\n    def deep():\n        bye()\n    @export { deep }\n}\nimport { deep } from keeper\ndeep()\n";
    let (code, _, stderr, home) = run_with_files_env(&[("flush.v2", src), ("site/sitecustomize.py", site)], &["flush.v2"], &[("PYTHONPATH", "site")]);
    assert_eq!((code, stderr.as_str()), (Some(3), ""));
    assert_eq!(std::fs::read_to_string(home.0.join("site.txt")).unwrap_or_default(), "from the start");
}

#[test]
fn pythoninspect_doesnt_hold_the_python_worker() {
    // INTERNALS 14.3: PYTHONINSPECT (python -i) would print the worker's SystemExit at the end and
    // wait for input; atexit still runs.
    needs!("py");
    let src = "print(@py { 1 + 1 })\n@py {\n    import atexit\n    atexit.register(lambda: print(\"atexit ran\"))\n}\n";
    let (code, stdout, stderr, _home) = run_with_files_env(&[("p.v2", src)], &["p.v2"], &[("PYTHONINSPECT", "1")]);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (Some(0), "2\natexit ran\n", ""));
}

#[test]
fn a_script_in_a_folder_whose_name_isnt_utf8_is_refused() {
    // Round 16: given by its own name from inside such a folder, as given by its full path, the
    // script is refused (script_dir() would name a folder that isn't there).
    use std::os::unix::ffi::OsStrExt;
    let home = TempHome::new();
    let dir = home.0.join(std::ffi::OsStr::from_bytes(b"dir\xff"));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("sd.v2"), "print(script_dir())\n").unwrap();
    let (code, stdout, stderr) = finish(v2_command(&home.0).arg("sd.v2").current_dir(&dir));
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr}");
    assert!(stderr.contains("is not valid UTF-8, which V2 needs: a folder on the way has a name in another encoding; rename it"), "{stderr}");
}

#[test]
fn names_that_arent_utf8_say_what_to_do() {
    // Round 20 (L12): FILE's name ends as a folder's does (19.1); a path that args() or env()
    // gave U+FFFD names no file, and the hint says why (5.10).
    use std::os::unix::ffi::OsStrExt;
    let home = TempHome::new();
    let run = |args: &[&std::ffi::OsStr], env: &[(&str, &std::ffi::OsStr)]| {
        let (code, _, err) = finish(v2_command(&home.0).args(args).envs(env.iter().copied()).current_dir(&home.0));
        (code, err)
    };
    let latin = |b: &'static [u8]| std::ffi::OsStr::from_bytes(b);
    let file = latin(b"J\xfcrgen.v2");
    for args in [&[file][..], &[latin(b"check"), file], &[latin(b"build"), file], &[latin(b"build"), latin(b"--pack"), file], &[latin(b"build"), file, latin(b"--pack")]] {
        assert_eq!(
            run(args, &[]),
            (Some(2), "v2: the file name 'J\u{FFFD}rgen.v2' is not valid UTF-8, which V2 needs: the name is in another encoding; rename it\n".to_string()),
            "{args:?}"
        );
    }
    // An argument of the trial run (after --) is no FILE: the missing file is the one named.
    let (code, stderr) = run(&[latin(b"build"), latin(b"--pack"), latin(b"none.v2"), latin(b"--"), file], &[]);
    assert!(code == Some(2) && stderr.starts_with("v2: cannot find 'none.v2' in "), "{stderr}");
    std::fs::write(home.0.join("rf.v2"), "print(read_file(args().get(0) ?? env(\"DATA\")))\n").unwrap();
    let hint = |what: &str| format!("  hint: the path holds U+FFFD where {what} wasn't UTF-8: rename the file to a UTF-8 name, or use a UTF-8 locale\n");
    let (code, stderr) = run(&[latin(b"rf.v2"), latin(b"gr\xfc\xdfe.txt")], &[]);
    assert!(code == Some(1) && stderr.contains(&hint("an argument")), "{stderr}");
    let (code, stderr) = run(&[latin(b"rf.v2")], &[("DATA", latin(b"d\xfc.txt"))]);
    assert!(code == Some(1) && stderr.contains(&hint("an environment variable")), "{stderr}");
    // A U+FFFD written in the path itself gets no such hint.
    let (_, stderr) = run(&[latin(b"rf.v2"), latin("x\u{FFFD}.txt".as_bytes())], &[]);
    assert!(!stderr.contains("hint:"), "{stderr}");
}

#[test]
fn exec_says_when_path_is_unset_or_python_is_python3() {
    // Round 16: with no PATH nothing was searched, so say that; and where only python3 is on
    // PATH (Ubuntu), exec(["python", …]) points at it.
    let home = TempHome::new();
    let bin = home.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("python3"), "#!/bin/sh\necho 3\n").unwrap();
    executable(bin.join("python3"));
    let src = "for argv in [[\"ls\"], [\"python\", \"-V\"]] {\n    try { exec(argv) } catch e { print(e.message, \"|\", e.hint) }\n}\n";
    std::fs::write(home.0.join("t.v2"), src).unwrap();
    let out = v2_command(&home.0).arg("t.v2").current_dir(&home.0).env_remove("PATH").stdin(Stdio::null()).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "exec: cannot start 'ls': not found, as PATH isn't set: set it, or give the program's full path | null\nexec: cannot start 'python': not found, as PATH isn't set: set it, or give the program's full path | null\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let out = v2_command(&home.0).arg("t.v2").current_dir(&home.0).env("PATH", &bin).stdin(Stdio::null()).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "exec: cannot start 'ls': not found on PATH | null\nexec: cannot start 'python': not found on PATH | this system names it python3: write exec([\"python3\", …])\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn read_file_of_dev_stdin_gives_what_input_left() {
    // Round 16: after input(), read_file("/dev/stdin") reads on from there, for a pipe, a file
    // and a file the shell already read a line of (it reopened the path: a pipe lost input()'s
    // buffer, a file started over).
    let home = home_with(&[("data.csv", "header\nrow1\nrow2\n"), ("rest.v2", "let h = input()\nprint(h, to_json(read_file(\"/dev/stdin\")), input())\n"), ("all.v2", "print(to_json(read_file(\"/dev/fd/0\")))\n")]);
    let file = || std::fs::File::open(home.0.join("data.csv")).unwrap();
    let out = v2_command(&home.0).arg("rest.v2").current_dir(&home.0).stdin(file()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "header \"row1\\nrow2\\n\" null\n", "{}", String::from_utf8_lossy(&out.stderr));
    let child = v2_command(&home.0).arg("rest.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let out = wait_with_timeout(child, b"header\nrow1\nrow2\n".to_vec(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).as_ref()), (Some(0), "header \"row1\\nrow2\\n\" null\n"), "{}", String::from_utf8_lossy(&out.stderr));
    let mut sh = Command::new("sh");
    sh.args(["-c", "{ read -r h; \"$0\" all.v2; } < data.csv"]).arg(BIN);
    for (k, v) in v2_command(&home.0).get_envs() {
        match v {
            Some(v) => sh.env(k, v),
            None => sh.env_remove(k),
        };
    }
    let out = sh.current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "\"row1\\nrow2\\n\"\n", "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_big_input_is_shared_to_the_byte() {
    // DOCS 4.6, INTERNALS 9.9: V2 and blocks read big parts of the input ahead, here lines longer than one read with an "é"
    // cut by its end and a program that stops inside a line, and still each takes exactly what comes next.
    needs!("py", "js", "lua", "c");
    let src = r#"
print(len(input()))
print(@py { import sys; len(sys.stdin.readline()) })
print(@js {
    const rl = require("readline").createInterface({ input: process.stdin })
    new Promise((r) => rl.once("line", (l) => { rl.close(); r(l.length) }))
})
print(@lua { utf8.len(io.read()) })
let head = @js {
    process.stdin.setEncoding("utf8")
    new Promise((r) => process.stdin.once("data", (s) => setTimeout(r, 50, s.length)))
}
print(head + len(input()))
print(@py {
    import sys
    sum(int(sys.stdin.readline()[:-3]) for _ in range(20000))
})
print(@js {
    const rl = require("readline").createInterface({ input: process.stdin })
    async function sum() {
        let n = 0, sum = 0
        for await (const l of rl) { sum += parseInt(l); if (++n === 20000) break }
        rl.close()
        return sum
    }
    sum()
})
print(@lua {
    local sum = 0
    for _ = 1, 20000 do sum = sum + tonumber(io.read():sub(1, -4)) end
    return sum
})
let sum = 0
for i in 0..20000 { sum += int(input().split(" ")[0]) }
print(sum)
print(@c {
    #include <stdio.h>
    #include <unistd.h>
    int main(void) {
        static char b[50000];
        long left = 300003, n;
        while (left > 0 && (n = read(0, b, left < sizeof b ? left : sizeof b)) > 0) left -= n;
        printf("%ld", left);
        return 0;
    }
})
print(input())
print(@js { require("fs").readFileSync(0, "utf8").length }, input())
"#;
    // Lines of 100000 characters; then numbers: 80000 lines, and those that the C program ends in, 10 bytes each.
    let long = format!("x{}\n", "é".repeat(100_000));
    let numbers: String = (0..80_000).map(|i| format!("{i} é\n")).collect();
    let tail: String = (0..40_000).map(|i| format!("{:06} é\n", i)).collect();
    let input = format!("{}{numbers}{tail}", long.repeat(5));
    let sums: Vec<u64> = (0..4).map(|k| (k * 20_000..(k + 1) * 20_000).sum()).collect();
    let chars = 100_001;
    let want = format!(
        "{chars}\n{}\n{chars}\n{chars}\n{chars}\n{}\n{}\n{}\n{}\n0\n000 é\n{} null\n",
        chars + 1, sums[0], sums[1], sums[2], sums[3],
        (40_000 - 30_001) * 9
    );
    // V2's first read ends between the \r and the \n of the line that JavaScript takes: that \n ends no line of the next reader's.
    let edge = r#"
print(@js {
    const rl = require("readline").createInterface({ input: process.stdin })
    new Promise((r) => rl.once("line", (l) => { rl.close(); r(l.length) }))
}, input(), input())
"#;
    let windows = format!("{}\r\nnext\r\nlast\r\n", "x".repeat(65535));
    let home = home_with(&[("big.v2", src), ("edge.v2", edge)]);
    for (name, input, want) in [("big", input, want.as_str()), ("edge", windows, "65535 next last\n")] {
        std::fs::write(home.0.join("in.txt"), &input).unwrap();
        for (kind, mut cmd) in built_kinds(&home, name) {
            for file in [false, true] {
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                cmd.stdin(if file { std::fs::File::open(home.0.join("in.txt")).unwrap().into() } else { Stdio::piped() });
                let out = wait_with_timeout(cmd.spawn().unwrap(), input.clone().into_bytes(), Duration::from_secs(60)).unwrap();
                assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{name}, {kind}, a file: {file}\n{}", String::from_utf8_lossy(&out.stderr));
            }
        }
    }
}

#[test]
fn a_program_that_moves_a_files_position_loses_no_line() {
    // INTERNALS 5.10: what a block starts reads on in a file from behind what V2 and the block hold. Whoever reads the
    // descriptor itself after that goes on where V2 has given out to, not that much further on, and V2 from behind it.
    needs!("py");
    let src = r#"
lang sh { run: "sh {file}" }
@py job {
    import subprocess, sys
    def one():
        line = sys.stdin.readline().strip()
        return [line, subprocess.run(["sh", "-c", "read x; echo $x"], stdout=subprocess.PIPE).stdout > b"\n"]
    @export one
}
import one from job
let sh = () => @sh { read x; echo "$x" }
print(input(), one(), sh(), one(), sh(), one(), input(), sh(), input())
let seen = {}
let twice = 0
let line = one()[0] + one()[0]
while line != null {
    if line in seen { twice += 1 }
    seen[line] = true
    line = input()
}
print(twice, "line 1200" in seen)
"#;
    let lines: String = (1..=1200).map(|i| format!("line {i}\n")).collect();
    let home = home_with(&[("moves.v2", src), ("lines.txt", &lines)]);
    for (kind, mut cmd) in built_kinds(&home, "moves") {
        let (out, err) = ok(finish_with(&mut cmd, std::fs::File::open(home.0.join("lines.txt")).unwrap().into()));
        // (V2 gives the first call all that it has read. After that, there is some behind what a block holds.)
        assert_eq!(out, "line 1 [\"line 2\", false] line 3 [\"line 4\", true] line 5 [\"line 6\", true] line 7 line 8 line 9\n0 true\n", "{kind}: {err}");
    }
}

#[test]
fn what_is_neither_a_file_nor_read_as_a_pipe_is_read_to_its_end() {
    // INTERNALS 5.10: a pipe's other end (`v2 x.v2 <&1 | cat`) has ended for a block as for V2's own input(), and what can be
    // sought in without an effect, as a watch for new files, isn't a file, which V2 would read again from there.
    use std::os::fd::FromRawFd;
    needs!("py", "js", "lua");
    let ended = "print(input(), [@py { import sys; sys.stdin.readline() }], @lua { io.read() }, [@js { require(\"fs\").readFileSync(0, \"utf8\") }], input())\n";
    let names = "@py names {\n    import sys\n    def name(): return sys.stdin.buffer.read(32)[16:].rstrip(b\"\\0\").decode()\n    @export name\n}\nimport name from names\nprint(name(), name(), name())\n";
    let home = home_with(&[("ended.v2", ended), ("names.v2", names)]);
    for (kind, mut cmd) in built_kinds(&home, "ended") {
        let (reader, writer) = std::io::pipe().unwrap();
        assert_eq!(ok(finish_with(&mut cmd, writer.into())).0, "null [\"\"] null [\"\"] null\n", "{kind}");
        drop(reader);
    }
    for (kind, mut cmd) in built_kinds(&home, "names") {
        let new = home.0.join(kind.replace(' ', "_"));
        std::fs::create_dir(&new).unwrap();
        // SAFETY: a new descriptor, which the file owns, and a path that ends in a null.
        let watch = unsafe {
            let fd = libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK);
            let path = std::ffi::CString::new(new.to_str().unwrap()).unwrap();
            assert!(fd >= 0 && libc::inotify_add_watch(fd, path.as_ptr(), libc::IN_CREATE) >= 0, "{}", std::io::Error::last_os_error());
            std::fs::File::from_raw_fd(fd)
        };
        for i in 0..5 {
            std::fs::write(new.join(format!("new{i}")), "").unwrap();
        }
        assert_eq!(ok(finish_with(&mut cmd, watch.into())).0, "new0 new1 new2\n", "{kind}");
    }
}

#[test]
fn however_python_reads_its_text_the_rest_is_there() {
    // INTERNALS 9.9, 14.3: Python takes 8 KB of text ahead, whose end cuts a character here, and gives back what no code has
    // read, as the bytes that came: also when a block has said how sys.stdin decodes them, reads the bytes below the text, or
    // puts a stream of its own over them.
    needs!("py");
    let ways = [
        ("sys.stdin.reconfigure(encoding=\"utf-8\")", "sys.stdin.readline()"),
        ("sys.stdin.reconfigure(errors=\"replace\")", "sys.stdin.readline()"),
        ("sys.stdin.reconfigure(encoding=\"utf-8-sig\", newline=\"\")", "input()"),
        ("sys.stdin = io.TextIOWrapper(sys.stdin.buffer, encoding=\"utf-8\")", "sys.stdin.readline()"),
        ("sys.stdin = io.TextIOWrapper(sys.stdin.detach(), encoding=\"utf-8\")", "sys.stdin.readline()"),
        ("own = io.TextIOWrapper(sys.stdin.buffer, encoding=\"utf-8\")", "next(own)"),
        ("pass", "sys.stdin.readline().strip() + \"|\" + sys.stdin.buffer.readline().decode()"),
    ];
    let lines: Vec<String> = (0..2000).map(|i| format!("{i} zażółć мир")).collect();
    let input = format!("{}\r\n", lines.join("\r\n"));
    let home = home_with(&[("in.txt", &input)]);
    for (set, read) in ways {
        let src = format!(
            "@py way {{\n    import io, sys\n    {set}\n    def one(): return ({read}).strip()\n    @export {{ one }}\n}}\nimport {{ one }} from way\n\
             print([one(), one(), input(), one(), input()].join(\"|\"))\n\
             if {} {{ print([@py {{ import sys; sys.stdin.read(3) }}, input()]) }}\n\
             print(@py {{ import sys; len(sys.stdin.buffer.read()) }})\n",
            set.contains("reconfigure"),
        );
        std::fs::write(home.0.join("way.v2"), src).unwrap();
        for file in [false, true] {
            let mut cmd = v2_command(&home.0);
            cmd.arg("way.v2").current_dir(&home.0).stdout(Stdio::piped()).stderr(Stdio::piped());
            cmd.stdin(if file { std::fs::File::open(home.0.join("in.txt")).unwrap().into() } else { Stdio::piped() });
            let out = wait_with_timeout(cmd.spawn().unwrap(), input.clone().into_bytes(), Duration::from_secs(60)).unwrap();
            let (taken, mut left) = lines.split_at(if read.contains('|') { 8 } else { 5 });
            let mut want = taken.join("|") + "\n";
            if set.contains("reconfigure") {
                want += "[\"5 z\", \"ażółć мир\"]\n";
                left = &left[1..];
            }
            want += &format!("{}\n", left.iter().map(|l| l.len() + 2).sum::<usize>());
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{set}, a file: {file}\n{}", String::from_utf8_lossy(&out.stderr));
        }
    }
}

#[test]
fn a_time_limit_in_python_loses_no_input() {
    // INTERNALS 14.3: a signal's handler that raises can end a wait for input, and loses nothing that V2 has given meanwhile,
    // also when another thread is there, which the signal may come to; nor the start of a line, which V2's 64 KB cut in two; nor
    // the end, with limits that are shorter than V2 takes to say it.
    needs!("py");
    let src = r#"
print(@py {
    import signal, sys, threading, time
    threading.Thread(target=threading.Event().wait, daemon=True).start()
    class Late(Exception): pass
    def late(*_): raise Late
    signal.signal(signal.SIGALRM, late)
    got, times, ended, start = bytearray(), 0, False, time.time()
    while not ended:
        try:
            # (0 is no limit: a slow computer may need seconds for each round.)
            signal.setitimer(signal.ITIMER_REAL, 0.0004 if time.time() < start + 10 else 0)
            for line in sys.stdin.buffer:
                got += line
            ended = True
            signal.setitimer(signal.ITIMER_REAL, 0)
        except Late:
            times += 1
    def end(limit=0):
        start = time.perf_counter()
        try:
            signal.setitimer(signal.ITIMER_REAL, limit)
            sys.stdin.buffer.read1()
            signal.setitimer(signal.ITIMER_REAL, 0)
            return time.perf_counter() - start
        except Late:
            return None
    limit = min(end() for _ in range(20)) / 3
    lines = got.split()
    [len(lines), next((i for i, line in enumerate(lines) if int(line) != i), None), times > 9, any(end(limit) for _ in range(1000))]
}, input())
print(@py { "goes on" })
"#;
    let home = home_with(&[("limit.v2", src)]);
    let input: String = (0..200_000).map(|i| format!("{i}\n")).collect();
    let mut cmd = v2_command(&home.0);
    cmd.arg("limit.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = wait_with_timeout(cmd.spawn().unwrap(), input.into_bytes(), Duration::from_secs(60)).unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "[200000, null, true, true] null\ngoes on\n", "{}", String::from_utf8_lossy(&out.stderr));

    // The start of a line is all that V2 has left of its 64 KB of the file, and the signal comes as Python reads that line, at
    // another step each time.
    let src = r#"
func skip(n) { for i in 0..n { input() } }
print(@py(skip) {
    import signal, sys
    class Late(Exception): pass
    def late(*_): raise Late
    signal.signal(signal.SIGUSR1, late)
    left, at, times, odd = [0], 0, 0, []
    def step(frame, event, arg):
        left[0] -= event != "return"
        if left[0] == 0:
            sys.setprofile(None)
            signal.raise_signal(signal.SIGUSR1)
    for cut in range(1, 61):
        line, left[0] = cut * 65536 // 100, cut * 5
        skip(line - at)
        try:
            sys.setprofile(step)
            read = sys.stdin.buffer.readline()
            sys.setprofile(None)
        except Late:
            times, read = times + 1, None
        then = sys.stdin.buffer.readline()
        at = int(then) + 1
        if len(then) != 100 or (at not in (line + 1, line + 2) if read is None else (int(read), at) != (line, line + 2)):
            odd.append([cut, line, str(read), str(then)])
    [times > 9, odd]
})
"#;
    let lines: String = (0..40_000).map(|i| format!("{i:099}\n")).collect();
    let home = home_with(&[("cut.v2", src), ("lines.txt", &lines)]);
    let (code, out, err) = finish_with(v2_command(&home.0).arg("cut.v2").current_dir(&home.0), std::fs::File::open(home.0.join("lines.txt")).unwrap().into());
    assert_eq!((code, out.as_str()), (Some(0), "[true, []]\n"), "{err}");
}

/// What a signal's handler in a `@py` block raises, wherever it strikes (INTERNALS 14.3).
#[test]
fn a_handler_that_raises_in_python_leaves_v2s_channel_whole() {
    needs!("py");
    // The signal comes at the first, second, third ... step of what a block does with V2, until there are no more: Python calls
    // a profile function at each call, in the adapter's code too, and after those of functions in C, where handlers run.
    let src = r#"
@py steps {
    import signal, sys, threading
    class Late(Exception): pass
    def late(*_): raise Late
    signal.signal(signal.SIGUSR1, late)
    came = [False]
    def arm(k):
        left = [k]
        def step(frame, event, arg):
            left[0] -= event != "return"
            if left[0] == 0:
                sys.setprofile(None)
                came[0] = True
                signal.raise_signal(signal.SIGUSR1)
        came[0] = False
        sys.setprofile(step)
    def disarm():
        sys.setprofile(None)
        return came[0]
    def every(do, right):
        k = 0
        while True:
            k, got, lost = k + 1, Late, False
            try:
                arm(k)
                got = do()
                lost = disarm()
            except Late: pass
            except V2Error as e:  # raised in a block that V2 called for this one
                if e.foreign_type != "Late": raise
            if lost or not right(got): return "wrong after step %d" % k
            if not came[0]: return k > 3
    def run(quick, back, read):
        print(every(lambda: back(lambda i: i + 1, 1), lambda got: got in (Late, [2]) and quick(7) == [7]))
        print(every(lambda: print("line", 1, file=sys.stderr), lambda got: quick(7) == [7]))
        thread = threading.Thread(target=print, args=("a thread prints",), daemon=True)
        thread.start()
        thread.join(20)
        # At most the line that it was reading is lost.
        last = [0]
        def next_ones(got):
            now = int(sys.stdin.buffer.readline())
            ok = got is Late and now in (last[0] + 1, last[0] + 2) or got is not Late and int(got) == last[0] + 1 == now - 1
            last[0] = now
            return ok
        for reads in sys.stdin.buffer.readline, input, read:
            print(every(reads, next_ones))
    @export { run, arm, disarm }
}
import { run, arm, disarm } from steps
run((i) => [i], (f, i) => [f(i)], () => input())

// From one block to the next one: the end of its answer, the wait, and the next one's start.
let k = 0
let came = true
while came {
    k += 1
    try {
        arm(k)
        let twice = @py(k) { k * 2 }
        if twice != k * 2 { print("wrong after step", k) }
        came = disarm()
    } catch e {
        if e.foreign_type != "Late" { throw e }
    }
}
print(k > 10)
"#;
    let numbers: String = (1..=100_000).map(|i| format!("{i}\n")).collect();
    let home = home_with(&[("steps.v2", src), ("numbers.txt", &numbers)]);
    let (code, out, err) = finish_with(v2_command(&home.0).arg("steps.v2").current_dir(&home.0), std::fs::File::open(home.0.join("numbers.txt")).unwrap().into());
    assert_eq!((code, out.as_str()), (Some(1), "True\nTrue\na thread prints\nTrue\nTrue\nTrue\ntrue\n"), "{}", &err[err.len().saturating_sub(3000)..]);
    in_order(&err, &["Exception in the handler of signal SIGUSR1:\nTraceback (most recent call last):\n", "in late\n    def late(*_): raise Late\nLate\n"]);

    // While V2 works a handler runs at once, and what one raises comes out of the call. While no block runs it is told, as a
    // thread's exception is, and Python goes on.
    let src = r#"
func work() {
    sleep(0.2)
    return "done"
}
@py waits {
    import signal, time
    class Late(TimeoutError): pass
    def late(*_): raise Late("a limit")
    def limit(handler, *seconds):
        signal.signal(signal.SIGALRM, handler)
        signal.setitimer(signal.ITIMER_REAL, *seconds)
    def tries(work):
        ticks = []
        limit(lambda *_: ticks.append(time.monotonic()), 0.05, 0.05)
        got = work()
        limit(late, 0)
        print(got, time.monotonic() - ticks[0] > 0.1)
        limit(late, 0.05)
        try: work()
        except Late as e: print("late:", e)
        limit(lambda *_: work(), 0.05)
        try: work()
        except V2Error as e: print("a signal's handler while V2 works" in str(e))
        print(work())
        limit(late, 0.05)
    @export tries
}
import tries from waits
tries(work)
work()
print("V2 goes on,", @py { "and Python" })
"#;
    let home = home_with(&[("waits.v2", src)]);
    for (kind, mut cmd) in built_kinds(&home, "waits") {
        let (code, out, err) = finish(&mut cmd);
        assert_eq!((code, out.as_str()), (Some(1), "done True\nlate: a limit\nTrue\ndone\nV2 goes on, and Python\n"), "{kind}: {err}");
        in_order(&err, &["Exception in the handler of signal SIGALRM:\nTraceback (most recent call last):\n", "in late\n", "\nLate: a limit\n"]);
    }
}

#[test]
fn a_handler_calls_v2_while_python_waits_for_input() {
    // INTERNALS 14.3: what the block has not read yet stays its own then. Two that waited run one after the other.
    needs!("py");
    let src = r#"
let ticks = 0
func tick(who) {
    ticks += 1
    print("tick", ticks, who)
}
@py(tick) {
    import os, signal
    signal.signal(signal.SIGUSR1, lambda *_: tick("one"))
    signal.signal(signal.SIGUSR2, lambda *_: tick("two"))
    class Both:
        def __str__(self):
            signal.raise_signal(signal.SIGUSR1)
            signal.raise_signal(signal.SIGUSR2)
            return "Name? "
    print(os.getpid(), flush=True)
    print("got", input(), input())
    print("and", input(Both()))
}
print("v2", input())
"#;
    let home = home_with(&[("tick.v2", src)]);
    for (kind, mut cmd) in built_kinds(&home, "tick") {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut stdin, mut out, mut seen) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), String::new());
        read_to(&mut out, &mut seen, "\n");
        let worker: u32 = seen.trim().parse().unwrap();
        for tick in ["tick 1 one\n", "tick 2 one\n"] {
            std::thread::sleep(Duration::from_millis(200));
            signal(worker, libc::SIGUSR1);
            read_to(&mut out, &mut seen, tick);
        }
        stdin.write_all(b"ada\nbob\ncid\ndan\n").unwrap();
        drop(stdin);
        out.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, format!("{worker}\ntick 1 one\ntick 2 one\ngot ada bob\nName? tick 3 one\ntick 4 two\nand cid\nv2 dan\n"), "{kind}");
        assert!(child.wait().unwrap().success(), "{kind}");
    }
}

/// Reads `from` into `seen` until `text` is in it, waiting a minute at most.
#[track_caller]
fn read_to(from: &mut (impl Read + std::os::fd::AsRawFd), seen: &mut String, text: &str) {
    let mut buf = [0; 4096];
    while !seen.contains(text) {
        let mut some = libc::pollfd { fd: from.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: it is told of the one there is.
        assert_eq!(unsafe { libc::poll(&mut some, 1, 60_000) }, 1, "it waits without {text:?}: {seen:?}");
        let n = from.read(&mut buf).unwrap();
        assert!(n > 0, "the output ended without {text:?}: {seen:?}");
        seen.push_str(std::str::from_utf8(&buf[..n]).unwrap());
    }
}

#[test]
fn javascript_misses_nothing_of_a_slow_pipe() {
    // INTERNALS 14.4: input that comes in pieces while JavaScript waits for it, and a part of it to another reader first.
    needs!("js");
    let src = r#"
@js {
    // One piece ends inside a character, of which a stream with an encoding has nothing to give yet.
    process.stdin.setEncoding("utf8")
    new Promise((r) => process.stdin.on("readable", function some() {
        for (let s; (s = process.stdin.read()) !== null;) {
            console.log("readable", s.trim())
            if (s.includes("b")) { process.stdin.removeListener("readable", some); r() }
        }
    }))
}
print(@js {
    // fs.readSync asks beside a listener that waits, and leaves some, which that gets before more comes.
    const got = []
    new Promise((r) => {
        process.stdin.on("data", function some(s) {
            got.push(s)
            if (s.includes("three")) console.log("left")
            if (s.includes("five")) { process.stdin.pause().removeListener("data", some); r(got.join("")) }
        })
        setTimeout(() => {
            console.log("sync?")
            const b = Buffer.alloc(3)
            console.log("readSync", String(b.subarray(0, require("fs").readSync(0, b))))
        }, 20)
    })
})
let next = () => input()
print(@js(next) {
    // So does a V2 function.
    const rl = require("readline").createInterface({ input: process.stdin })
    const got = []
    new Promise((r) => {
        rl.on("line", (l) => { got.push(l); if (l === "last") { rl.close(); r(got) } })
        setTimeout(() => { console.log("v2?"); got.push("v2 " + next()) }, 20)
    })
}, input())
"#;
    let home = home_with(&[("slow.v2", src)]);
    for (kind, mut cmd) in built_kinds(&home, "slow") {
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let (mut stdin, mut out, mut seen) = (child.stdin.take().unwrap(), child.stdout.take().unwrap(), String::new());
        let steps: [(&str, &[&[u8]]); 5] = [
            ("", &[b"a\n"]),
            ("readable a\n", &[b"\xc5", b"\xbc\nb\n"]),
            ("sync?\n", &[b"one\ntwo\nthree\n"]),
            ("left\n", &[b"four\n", b"five\n"]),
            ("v2?\n", &[b"one\ntwo\nthree\n", b"four\nlast\n", b"rest\n"]),
        ];
        for (text, pieces) in steps {
            read_to(&mut out, &mut seen, text);
            for piece in pieces {
                stdin.write_all(piece).unwrap();
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        drop(stdin);
        out.read_to_string(&mut seen).unwrap();
        let want = "readable a\nreadable ż\nb\nsync?\nreadSync one\nleft\n\ntwo\nthree\nfour\nfive\n\nv2?\n[\"v2 one\", \"two\", \"three\", \"four\", \"last\"] rest\n";
        assert_eq!(seen, want, "{kind}");
        assert!(child.wait().unwrap().success(), "{kind}");
    }
}

#[test]
fn a_block_that_waits_for_input_isnt_timed_and_lets_nodes_event_loop_run() {
    // INTERNALS 8.5, 9.9: the wait for a line is the user's time, not the language's, whose clock goes on after it. Node's
    // timers run meanwhile, and may print and call V2; and a listener that a block with an @export leaves keeps no program
    // from ending.
    // V2 waits too where a program that shares its stdin made that non-blocking, as Node does with a pipe.
    needs!("py", "js", "lua");
    let src = r#"
@py { import os; os.set_blocking(0, False) }
print("v2?")
print("v2", input())
let say = text => print(text)
print("js", @js(say) {
    const rl = require("readline").createInterface({ input: process.stdin })
    let ticks = 0
    const clock = setInterval(() => { if (++ticks === 2) say("two ticks"); if (ticks === 3) console.log("three ticks") }, 10)
    new Promise((r) => rl.once("line", (l) => { clearInterval(clock); rl.close(); r(l) }))
})
print("open?")
print("js left open", @js { new Promise((r) => require("readline").createInterface({ input: process.stdin }).once("line", r)) })
print("js?")
print("js at once", @js { const b = Buffer.alloc(9); String(b.subarray(0, require("fs").readSync(0, b))).trim() })
print("lua?")
print("lua", @lua { io.read() })
print("py?")
try {
    @py { print("py", input()); [0 for _ in iter(int, 1)] }
} catch e {
    print(e.type)
}
@js {
    process.stdin.on("data", () => {})
    const left = 1
    @export left
}
@js { console.log("end") }
"#;
    let home = home_with(&[("wait.v2", src), ("v2.toml", "[lang.py]\ncall_timeout = 2\n[lang.js]\ncall_timeout = 2\n[lang.lua]\ncall_timeout = 2\n")]);
    ok(build_in(&home.0, &home.0, &["wait.v2"]));
    let mut runs: Vec<_> = [false, true].map(|built| {
        let mut cmd = if built { program_command(&home.0.join("wait"), &home.0) } else { v2_command(&home.0) };
        cmd.args((!built).then_some("wait.v2")).current_dir(&home.0);
        let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        (child.stdin.take().unwrap(), child.stdout.take().unwrap(), String::new(), child)
    }).into();
    for (prompt, line) in [("v2?\n", "z\n"), ("three ticks\n", "a\n"), ("open?\n", "o\n"), ("js?\n", "b\n"), ("lua?\n", "c\n"), ("py?\n", "d\n")] {
        for (_, out, seen, _) in &mut runs {
            read_to(out, seen, prompt);
        }
        std::thread::sleep(Duration::from_millis(2300));
        for (stdin, ..) in &mut runs {
            stdin.write_all(line.as_bytes()).unwrap();
        }
    }
    for (stdin, mut out, mut seen, mut child) in runs {
        let ended = wait_until(20, || !running(child.id()));
        if !ended {
            let _ = child.kill();
        }
        out.read_to_string(&mut seen).unwrap();
        assert!(ended, "it waits for the end of its input: {seen:?}");
        assert_eq!(seen, "v2?\nv2 z\ntwo ticks\nthree ticks\njs a\nopen?\njs left open o\njs?\njs at once b\nlua?\nlua c\npy?\npy d\nTimeoutError\nend\n");
        drop(stdin);
        assert!(child.wait().unwrap().success());
    }
    // What comes after a wait is timed: one that the block ends itself, one that leaves a readline open that asks for nothing,
    // one that an earlier block left, and one that is given up, as a question or as a listener.
    let ways = [
        ("closed", "", "const rl = open(); rl.on(\"line\", () => {}); setTimeout(() => { rl.close(); console.log(\"closed\"); busy(6000); r() }, 2300)"),
        ("answered", "", "open().question(\"\", () => { console.log(\"answered\"); setTimeout(r, 6000) })"),
        ("left", "@js { new Promise((r) => process.stdin.once(\"data\", () => r())) }\n", "console.log(\"left\"); setTimeout(r, 6000)"),
        ("question", "", "asks.question(\"\", { signal }).catch(() => { console.log(\"question\"); setTimeout(r, 6000) })"),
        ("listener", "", "require(\"events\").once(asks, \"line\", { signal }).catch(() => { console.log(\"listener\"); setTimeout(r, 6000) })"),
    ];
    for (says, before, wait) in ways {
        let src = format!(
            "{before}try {{\n    @js {{\n        const open = () => require(\"readline\").createInterface({{ input: process.stdin }})\n\
             \x20       const busy = (ms) => {{ for (const end = Date.now() + ms; Date.now() < end; ) {{}} }}\n\
             \x20       const asks = require(\"readline/promises\").createInterface({{ input: process.stdin }}), signal = AbortSignal.timeout(300)\n\
             \x20       new Promise((r) => {{ {wait} }})\n    }}\n}} catch e {{\n    print(e.type)\n}}\n"
        );
        std::fs::write(home.0.join("after.v2"), src).unwrap();
        let mut cmd = v2_command(&home.0);
        cmd.arg("after.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        let line: &[u8] = if ["question", "listener"].contains(&says) { b"" } else { b"a\n" };
        child.stdin.as_mut().unwrap().write_all(line).unwrap();
        read_to(child.stdout.as_mut().unwrap(), &mut String::new(), &format!("{says}\nTimeoutError\n"));
        assert!(child.wait().unwrap().success());
    }
    // In Python: a read that got a part of a line, and one that a handler ends as V2 says that there is nothing yet.
    for (says, line) in [("part", "part"), ("late", "")] {
        let src = r#"
try {
    @py {
        import signal, sys, time
        def late(*_): raise EOFError("late")
        def strike(frame, event, arg):
            if frame.f_code.co_name == "recv":
                sys.setprofile(None)
                signal.raise_signal(signal.SIGUSR1)
        signal.signal(signal.SIGUSR1, late)
        try:
            sys.setprofile(strike if "SAYS" == "late" else None)
            print(sys.stdin.buffer.read1(9).decode())
        except EOFError as e:
            print(e)
        end = time.time() + 6
        while time.time() < end: pass
    }
} catch e {
    print(e.type)
}
"#;
        std::fs::write(home.0.join("after.v2"), src.replace("SAYS", says)).unwrap();
        let mut child = v2_command(&home.0).arg("after.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.as_mut().unwrap().write_all(line.as_bytes()).unwrap();
        read_to(child.stdout.as_mut().unwrap(), &mut String::new(), &format!("{says}\nTimeoutError\n"));
        assert!(child.wait().unwrap().success());
    }
}

#[test]
fn exec_of_a_file_not_marked_as_a_program_says_what_works() {
    // Round 15: a script in the current folder without its x bit, by its bare name or its path,
    // gets a hint whose line works (the bare-name hint alone led to "Permission denied").
    use std::os::unix::fs::PermissionsExt;
    let home = TempHome::new();
    for f in ["job.sh", "tool"] {
        std::fs::write(home.0.join(f), "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(home.0.join(f), std::fs::Permissions::from_mode(0o644)).unwrap();
    }
    // One without a `#!` line would be read by sh once it is marked, so only its own program is named.
    std::fs::write(home.0.join("job.py"), "print('hi')\n").unwrap();
    std::fs::write(home.0.join("bang.py"), "#!/usr/bin/env python3\nprint('hi')\n").unwrap();
    let src = "for argv in [[\"job.sh\"], [\"./job.sh\"], [\"tool\"], [\"./tool\"], [\"job.py\"], [\"./bang.py\"]] {\n    try { exec(argv) } catch e { print(e.type, e.message, \"|\", e.hint) }\n}\nprint(exec([\"sh\", \"./job.sh\"]).stdout.trim())\n";
    std::fs::write(home.0.join("t.v2"), src).unwrap();
    let expected = concat!(
        "IOError exec: cannot start 'job.sh': not found on PATH | V2 doesn't look in the current folder for a bare name, and ./job.sh isn't marked as a program: write exec([\"sh\", \"./job.sh\"]), or mark it once with chmod +x ./job.sh and write exec([\"./job.sh\"])\n",
        "IOError exec: cannot start './job.sh': Permission denied | ./job.sh isn't marked as a program: write exec([\"sh\", \"./job.sh\"]), or mark it once with chmod +x ./job.sh\n",
        "IOError exec: cannot start 'tool': not found on PATH | V2 doesn't look in the current folder for a bare name, and ./tool isn't marked as a program: mark it once with chmod +x ./tool and write exec([\"./tool\"])\n",
        "IOError exec: cannot start './tool': Permission denied | ./tool isn't marked as a program: mark it once with chmod +x ./tool\n",
        "IOError exec: cannot start 'job.py': not found on PATH | V2 doesn't look in the current folder for a bare name, and ./job.py isn't marked as a program: write exec([\"python3\", \"./job.py\"]), or run its code in a @py block\n",
        "IOError exec: cannot start './bang.py': Permission denied | ./bang.py isn't marked as a program: write exec([\"python3\", \"./bang.py\"]), or run its code in a @py block, or mark it once with chmod +x ./bang.py\n",
        "hi\n",
    );
    for (kind, mut cmd) in built_kinds(&home, "t") {
        let (code, stdout, stderr) = finish(&mut cmd);
        assert_eq!((code, stderr.as_str()), (Some(0), ""), "{kind}");
        assert_eq!(stdout, expected, "{kind}");
    }
}

#[test]
fn a_signal_during_exec_stops_the_next_statement() {
    // INTERNALS 6.5: a SIGTERM that lands while exec runs (here the program's own `kill $PPID`)
    // ends the run as exec returns: the write after it never happens.
    let home = TempHome::new();
    // No sleep after the kill: exec returns before the watchdog's next tick (round 15).
    let src = "exec([\"sh\", \"-c\", \"kill -TERM $PPID\"])\nprint(\"after\")\nwrite_file(\"after.txt\", \"written after the signal\")\n";
    std::fs::write(home.0.join("t.v2"), src).unwrap();
    let out = v2_command(&home.0).arg("t.v2").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_interrupted(&out.status, libc::SIGTERM, &String::from_utf8_lossy(&out.stderr));
    assert!(!home.0.join("after.txt").exists(), "the write ran after the signal");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    // The same from a worker that signals v2 while it answers a block (the session's request).
    let src = "if has_lang(\"py\") {\n    @py { import os, signal; os.kill(os.getppid(), signal.SIGTERM) }\n} else {\n    exec([\"sh\", \"-c\", \"kill -TERM $PPID\"])\n}\nprint(\"after\")\nwrite_file(\"after.txt\", \"written after the signal\")\n";
    std::fs::write(home.0.join("t.v2"), src).unwrap();
    let out = v2_command(&home.0).arg("t.v2").current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_interrupted(&out.status, libc::SIGTERM, &String::from_utf8_lossy(&out.stderr));
    assert!(!home.0.join("after.txt").exists(), "the write ran after the worker's signal");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
}

#[test]
fn doctor_rows_for_configured_engines() {
    // INTERNALS 19.2: a configured compiled engine (cpp), a custom run engine and a configured
    // worker (lua: its program and flags) each get a row.
    let lua = "[\"lua\", \"-W\"]";
    let toml = format!("[lang.r]\nrun = [\"Rscript\", \"{{file}}\"]\n\n[lang.cpp]\nflags = [\"-O2\"]\n\n[lang.lua]\nprogram = {lua}\n");
    let (code, stdout, stderr, _home) = run_with_files(&[("v2.toml", &toml)], &["doctor"]);
    assert_eq!(code, Some(0), "{stderr}");
    let rows = doctor_rows(&stdout);
    assert!(rows.contains_key("cpp") && !stdout.contains("isn't in this version"), "{stdout}");
    assert!(rows.contains_key("r"), "{stdout}");
    if rows["lua"][0] == "ok" {
        let end = " -W";
        assert!(rows["lua"].iter().any(|c| c.ends_with(end)), "{stdout}");
    }
}

#[test]
fn doctor_prints_the_engine_table() {
    // INTERNALS 19.2: one row per registered engine, in order, the built-in run engines included
    // (R58); exit 0 even when some are missing.
    // c, cpp, rust, zig and go: compiled engines on Linux (2.3-2.5, 6.2, 6.3), where V2 is built.
    let all: Vec<&str> = vec!["py", "js", "ts", "c", "cpp", "rust", "zig", "go", "lua", "ruby", "java", "cs"];
    let probe: String = all.iter().map(|t| format!("print(has_lang(\"{t}\"))\n")).collect();
    let (code, stdout, stderr, home) = run_with_files(&[("probe.v2", &probe)], &["probe.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let available: Vec<bool> = stdout.split_whitespace().map(|w| w == "true").collect();
    let (code, stdout, stderr, _) = run_with_files(&[], &["doctor"]);
    assert_eq!(code, Some(0), "{stderr}");
    let ids: Vec<&str> = stdout.lines().skip(1).take(all.len()).map(|l| l.split_whitespace().next().unwrap_or_default()).collect();
    assert_eq!(ids, all, "{stdout}");
    let rows = doctor_rows(&stdout);
    for (id, avail) in all.iter().zip(available) {
        let row = &rows[*id];
        assert!(["ok", "missing", "old", "unsupported", "broken"].contains(&row[0].as_str()), "{stdout}");
        assert_eq!(row[0] == "ok", avail, "{id}: doctor and has_lang agree:\n{stdout}");
        if row[0] == "missing" {
            assert_eq!(&row[1..], ["-", "-", "-"], "{stdout}");
        }
    }
    assert!(stdout.contains("config file: none"), "{stdout}");
    // The summary names the engines that are ready (19.2).
    let ok: Vec<&str> = all.iter().copied().filter(|id| rows[*id][0] == "ok").collect();
    let ready = if ok.is_empty() { "none".to_string() } else { ok.join(", ") };
    assert!(stdout.contains(&format!("\nready: {ready}\n")), "{stdout}");
    drop(home);
}

#[test]
fn doctor_writes_the_probe_cache() {
    let (code, stdout, stderr, home) = run_with_files(&[], &["doctor"]);
    assert_eq!(code, Some(0), "{stderr}");
    let probed = doctor_rows(&stdout).values().any(|r| r[0] == "ok" || r[0] == "old");
    let cache = home.0.join(".v2").join("cache").join("toolchains.json");
    assert_eq!(cache.is_file(), probed, "{stdout}");
    if probed {
        let text = std::fs::read_to_string(&cache).unwrap();
        assert!(text.starts_with("{\"format\":1,\"entries\":{"), "{text}");
    }
}

#[test]
fn doctor_reports_configured_problems() {
    // A configured command never falls back to auto-detection (7.6): broken, FROM its source.
    let files = [("v2.toml", "[lang.py]\nprogram = [\"missing/python.exe\"]\n")];
    let (code, stdout, stderr, home) = run_with_files_env(&files, &["doctor"], &[("V2_LANG_JS", "missing/node.exe")]);
    assert_eq!(code, Some(0), "{stderr}");
    let rows = doctor_rows(&stdout);
    assert_eq!((rows["py"][0].as_str(), rows["py"][3].as_str()), ("broken", "v2.toml"), "{stdout}");
    assert!(rows["py"][1].ends_with("python.exe"), "{stdout}");
    assert_eq!((rows["js"][0].as_str(), rows["js"][3].as_str()), ("broken", "V2_LANG_JS"), "{stdout}");
    assert!(stdout.contains("js: language 'js' program '") && stdout.contains("not found (set by V2_LANG_JS)"), "{stdout}");
    assert_eq!(rows["ts"][0], "broken", "ts follows js:\n{stdout}");
    // The working directory with its links followed, as a run's script folder is (18.1, round 19).
    let real = PathBuf::from(real_path(&home.0));
    let toml = real.join("v2.toml");
    assert!(stdout.contains(&format!("py: language 'py' program '{}' not found (set by {})", real.join("missing").join("python.exe").display(), toml.display())), "{stdout}");
    assert!(stdout.contains(&format!("config file: {}", toml.display())), "{stdout}");
}

#[test]
fn doctor_names_the_programs_it_could_not_use() {
    // 19.2: an old Python and a Node.js that doesn't run, found on PATH: their rows show the
    // program and FROM PATH, ts shows js's, and the notes say why.
    let home = TempHome::new();
    let bin = home.0.join("fake bin");
    std::fs::create_dir_all(&bin).unwrap();
    let (py, node) = (bin.join("python3"), bin.join("node"));
    std::fs::write(&py, "#!/bin/sh\necho Python 3.8.1\n").unwrap();
    std::fs::write(&node, "#!/bin/sh\necho 'node: error while loading shared libraries: libatomic.so.1: cannot open shared object file: No such file or directory' >&2\nexit 127\n").unwrap();
    for f in [&py, &node] {
        executable(f);
    }
    let (code, stdout, stderr) = run_in_home(&home.0, &["doctor"], &[("PATH", bin.as_os_str())]);
    assert_eq!(code, Some(0), "{stderr}");
    let rows = doctor_rows(&stdout);
    let (py, node) = (py.display().to_string(), node.display().to_string());
    assert_eq!(rows["py"], ["old", py.as_str(), "3.8.1", "PATH"], "{stdout}");
    assert_eq!(rows["js"], ["broken", node.as_str(), "-", "PATH"], "{stdout}");
    assert_eq!(rows["ts"], ["broken", node.as_str(), "-", "PATH"], "{stdout}");
    assert!(stdout.contains("\n  py: too old: found 3.8.1, V2 needs 3.10+; install: "), "{stdout}");
    // The row and that note say it all: no skipped line repeats it.
    assert!(!stdout.contains(&format!("py: skipped {py}")), "{stdout}");
    // The package's line fits the system (apt or dnf, sudo unless root): INTERNALS 7.8.
    let fix = format!("\n  js: fix: {node} needs libatomic.so.1: ");
    let line = stdout.split(&*fix).nth(1).and_then(|r| r.lines().next()).unwrap_or_else(|| panic!("{stdout}"));
    assert!(line.contains("apt install libatomic1") || line.contains("dnf install libatomic"), "{stdout}");
    // The note, then the program it skipped and why, which "see why below" points at.
    let below = format!("\n  js: language 'js' (JavaScript) was found but doesn't run (see why below)\n  js: skipped {node} (version probe failed (exit code 127): error while loading shared libraries: libatomic.so.1: cannot open shared object file: No such file or directory)\n");
    assert!(stdout.contains(&below), "{stdout}");
    // ts runs on that node: js's notes, fix included, are its own (19.2).
    assert!(stdout.contains("\n  ts: @ts blocks run on the js language: see js above\n"), "{stdout}");
    // The only Python fails with no word: repair it, or install one, as for a missing one.
    std::fs::write(&py, "#!/bin/sh\nexit 109\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["doctor"], &[("PATH", bin.as_os_str())]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(doctor_rows(&stdout)["py"][0], "broken", "{stdout}");
    let note = format!("\n  py: skipped {py} (version probe failed (exit code 109))\n  py: fix: repair that Python, or install one: ");
    assert!(stdout.contains(&note), "{stdout}");
}

#[test]
fn a_fence_closed_with_more_on_its_line_in_an_imported_file_names_the_line() {
    // Round 23's review, 6.4: an imported file's syntax error shows its own line and hint but no
    // notes, so the hint names the line whose closing fence goes on.
    let files = [("main.v2", "import \"./mf.v2\" as m\nprint(\"x\")\n"), ("mf.v2", "t(@py ```\n    1\n```)\n")];
    let (code, out, err, _home) = run_with_files(&files, &["main.v2"]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(err.starts_with("main.v2:1:1: ImportError: cannot import './mf.v2': mf.v2:1:3: SyntaxError: @py block is never closed\n"), "{err}");
    assert!(err.contains("\n  hint: the closing ``` on line 3 must stand alone on its line: put what follows it (the ')') on the next line\n"), "{err}");
}

#[test]
fn an_imported_files_syntax_error_shows_its_line_and_hint() {
    // 6.4: uncaught, the ImportError shows the problem as v2 check would: its line and its hint.
    let files = [("main.v2", "import \"./lib/util.v2\" as util\nprint(util.shout(\"x\"))\n"), ("lib/util.v2", "func shout(s) => s.upper()\n")];
    let (code, _out, err, _home) = run_with_files(&files, &["main.v2"]);
    assert_eq!(code, Some(1), "{err}");
    let shown = "lib/util.v2";
    let want = format!(
        "main.v2:1:1: ImportError: cannot import './lib/util.v2': {shown}:1:15: SyntaxError: expected {{, found `=>`\n    import \"./lib/util.v2\" as util\n    ^\n  in {shown}:\n    func shout(s) => s.upper()\n                  ^\n  hint: a named function has a {{ }} body: func shout(s) {{ return … }}, or write let shout = (s) => …\n"
    );
    assert!(err.starts_with(&want), "{err}");
}

#[test]
fn a_script_run_through_a_symlink_uses_its_own_folders_v2_toml() {
    // 18.1: the config is searched for from the real file's folder, as script_dir() sees it.
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("proj")).unwrap();
    std::fs::create_dir_all(home.0.join("links")).unwrap();
    std::fs::write(home.0.join("proj/v2.toml"), "[lang.py]\nprogram = [\"missing/python\"]\n").unwrap();
    std::fs::write(home.0.join("proj/s.v2"), "print(has_lang(\"py\"))\n").unwrap();
    std::os::unix::fs::symlink(home.0.join("proj/s.v2"), home.0.join("links/s.v2")).unwrap();
    let (code, out, err) = run_in_home(&home.0, &["links/s.v2"], &[]);
    assert_eq!((code, out.as_str()), (Some(0), "false\n"), "{err}");
}

#[test]
fn a_relative_or_empty_tmpdir() {
    // 17.3, 20.3: a relative one names a folder in V2's own, whatever folder a block's program or a compiler runs in;
    // an empty one counts as none.
    let src = r##"lang away { run: ['sh', '-c', 'cd / && sh "$0"', '{file}'] }
lang made { build: ['sh', '-c', 'ls -d "${TMPDIR:-/tmp}" && printf "#!/bin/sh\necho\n" > "$0" && chmod +x "$0"', '{out}', '{file}'] }
@made { }
print(@away { echo "$0" })
"##;
    let home = home_with(&[("tmp/keep", ""), ("main.v2", src)]);
    for (tmp, folder) in [("tmp", home.0.join("tmp")), ("", "/tmp".into())] {
        let (out, _) = ok(run_in_home(&home.0, &["main.v2"], &[("TMPDIR", tmp.as_ref())]));
        assert!(out.starts_with(&format!("\n{}/v2-", folder.display())), "TMPDIR={tmp:?}: {out}");
    }
}

#[test]
fn a_temp_folder_that_doesnt_exist_is_named() {
    // 20.3 and 19.2: blocks need a temp folder; the message and doctor name the variable.
    let home = TempHome::new();
    let missing = home.0.join("no such temp");
    let var = "TMPDIR";
    let env = [(var, missing.as_os_str())];
    let (code, out, _err) = run_in_home(&home.0, &["doctor"], &env);
    assert_eq!(code, Some(0));
    let problem = format!("{var} names {}, which doesn't exist: blocks can't run until it names a folder you can write to", missing.display());
    assert!(out.contains(&format!("\n  temp: {problem}\n")), "{out}");
    assert!(out.contains("not ready: ") && out.contains("blocks"), "{out}");
    needs!("py");
    std::fs::write(home.0.join("b.v2"), "print(@py { 1 })\n").unwrap();
    let (code, _out, err) = run_in_home(&home.0, &["b.v2"], &env);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("IOError: cannot create a private temp folder in ") && err.contains(&format!("; {problem}")), "{err}");
    // 23.6: a built program without a home folder keeps a compiled block's program there: the same error.
    needs!("c");
    std::fs::write(home.0.join("c.v2"), "try { @c { return 0; } } catch e { print(e.type) }\n").unwrap();
    for (kind, mut cmd) in built_kinds(&home, "c") {
        let out = cmd.env_remove("HOME").env(var, &missing).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "IOError\n", "{kind}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
fn file_and_exec_errors_say_what_to_write() {
    // 5.10: what a shell would have done for the script (~, %VAR%, $env:VAR, its own commands)
    // and a folder given to remove_file get a hint with what to write instead.
    let home = "HOME";
    let mut cases: Vec<(&str, String)> = vec![
        ("read_file(\"~/no-such-v2-file.txt\")\n", format!("write env(\"{home}\") + \"/no-such-v2-file.txt\", or ./~ for a folder that is really named ~")),
        ("read_file(\"%NO_SUCH_V2_VAR%/x.txt\")\n", "write env(\"NO_SUCH_V2_VAR\") in its place, or ./%NO_SUCH_V2_VAR% for a folder that is really named %NO_SUCH_V2_VAR%".into()),
        ("write_file(\"$env:NO_SUCH_V2_VAR/x.txt\", \"x\")\n", "write env(\"NO_SUCH_V2_VAR\") in its place, or ./$env:NO_SUCH_V2_VAR for a folder that is really named $env:NO_SUCH_V2_VAR".into()),
        // Written as is, these would make a folder named ~ (or $HOME) here (5.10).
        ("make_dir(\"~/out\")\n", format!("write env(\"{home}\") + \"/out\", or ./~ for a folder that is really named ~")),
        ("write_file(\"$HOME/x.txt\", \"a\")\n", "write env(\"HOME\") in its place, or ./$HOME for a folder that is really named $HOME".into()),
        ("make_dir(\"fold\")\nremove_file(\"fold\")\n", "a @py block removes a folder with what is in it: @py(path) { import shutil; shutil.rmtree(path) }".into()),
    ];
    cases.push(("exec([\"cd\", \"build\"])\n", "'cd' is a command of the shell, not a program: to run a program in another folder, write exec([\"sh\", \"-c\", \"cd build && program\"])".into()));
    cases.push(("exec([\"export\", \"A=1\"])\n", "'export' is a command of the shell, not a program: write exec([\"sh\", \"-c\", \"export A=1\"])".into()));
    for (src, hint) in cases {
        let (code, _, stderr) = run_generated("hint.v2", src);
        assert_eq!(code, Some(1), "{src}{stderr}");
        assert!(stderr.contains(&format!("\n  hint: {hint}\n")), "{src}{stderr}");
    }
}

#[test]
fn a_null_from_windows_name_for_the_home_folder_names_home() {
    // Round 19: env("USERPROFILE") names HOME (INTERNALS 5.3, 5.10).
    let home = TempHome::new();
    let src = "func hint(f) {\n    try { f() } catch e { print(e.hint) }\n}\n\
     hint(() => env(\"USERPROFILE\") + \"/x.csv\")\nlet u = env(\"USERPROFILE\")\nhint(() => u + \"/x.csv\")\n";
    std::fs::write(home.0.join("h.v2"), src).unwrap();
    let stdout = ok(finish(v2_command(&home.0).env_remove("USERPROFILE").arg("h.v2").current_dir(&home.0))).0;
    let why = "USERPROFILE is Windows' name for the home folder: write env(\"HOME\")";
    let want = format!("env(\"USERPROFILE\") gave null: {why}\n'u' is null: it was set from env(\"USERPROFILE\"), and {why}\n");
    assert_eq!(stdout, want);
}

#[test]
fn a_read_only_file_says_how_to_make_it_writable() {
    // Round 19: the hint of a write to a file without its write bit says how to set it. remove_file
    // removes such a file, as rm does (DOCS 3.11, INTERNALS 5.10).
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("sub")).unwrap();
    for name in ["ro.txt", "sub/my ro.txt", "-ro.txt"] {
        let p = home.0.join(name);
        std::fs::write(&p, "orig").unwrap();
        let mut perms = std::fs::metadata(&p).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&p, perms).unwrap();
    }
    let src = "func hint(f) {\n    try {\n        f()\n        print(\"written\")\n    } catch e {\n        print(e.message)\n        print(e.hint)\n    }\n}\n\
               hint(() => write_file(\"ro.txt\", \"changed\"))\nhint(() => write_file(\"ro.txt\", \"more\", append: true))\n\
               hint(() => write_file(\"sub/my ro.txt\", \"changed\"))\nhint(() => write_file(\"-ro.txt\", \"changed\"))\n\
               remove_file(\"ro.txt\")\nremove_file(\"sub/my ro.txt\")\nprint(exists(\"ro.txt\"), exists(\"sub/my ro.txt\"))\n";
    std::fs::write(home.0.join("r.v2"), src).unwrap();
    // root may write any file: then there is nothing to say, but remove_file still removes them.
    let root = std::fs::OpenOptions::new().append(true).open(home.0.join("ro.txt")).is_ok();
    let stdout = ok(run_in_home(&home.0, &["r.v2"], &[])).0;
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.last(), Some(&"false false"), "{stdout}");
    if root {
        let _ = writeln!(std::io::stderr(), "SKIP the hint part of a_read_only_file_says_how_to_make_it_writable (root writes read-only files)");
        return;
    }
    let (ro, sub) = ("make it writable with chmod u+w ro.txt", "make it writable with chmod u+w 'sub/my ro.txt'");
    let denied = |name: &str| lines.iter().any(|l| l.starts_with(&format!("cannot write '{name}': ")));
    assert!(denied("ro.txt") && denied("sub/my ro.txt") && denied("-ro.txt"), "{stdout}");
    assert_eq!(lines[1], format!("'ro.txt' is read-only: {ro}"), "{stdout}");
    assert_eq!(lines[3], format!("'ro.txt' is read-only: {ro}"), "{stdout}");
    assert_eq!(lines[5], format!("'sub/my ro.txt' is read-only: {sub}"), "{stdout}");
    // Round 19 review: a name that starts with `-`, which chmod would read as an option, gets ./
    // before it; the command as shown makes it writable.
    let (dash, argv) = ("make it writable with chmod u+w ./-ro.txt", ["chmod", "u+w", "./-ro.txt"]);
    assert_eq!(lines[7], format!("'-ro.txt' is read-only: {dash}"), "{stdout}");
    let ran = Command::new(argv[0]).args(&argv[1..]).current_dir(&home.0).output().unwrap();
    assert!(ran.status.success(), "{}", String::from_utf8_lossy(&ran.stdout));
    assert!(!std::fs::metadata(home.0.join("-ro.txt")).unwrap().permissions().readonly());
}

#[test]
fn exec_and_file_errors_name_the_part_that_is_wrong() {
    // 5.10: a folder, a missing folder and a file in the way.
    for (src, message, hint) in [
        ("exec([\"./sub\"])\n", "IOError: exec: cannot start './sub': it is a folder, not a program", None),
        ("write_file(\"out/r.html\", \"x\")\n", "IOError: cannot write 'out/r.html': there is no folder 'out'", Some("make the folder first, with make_dir(\"out\")")),
        ("make_dir(\"notes.txt/sub\")\n", "IOError: cannot create 'notes.txt/sub': 'notes.txt' is a file, not a folder", None),
        ("read_file(\"notes.txt/a.txt\")\n", "IOError: cannot read 'notes.txt/a.txt': 'notes.txt' is a file, not a folder", None),
    ] {
        let files = [("x.v2", src), ("sub/keep.txt", "k"), ("notes.txt", "n")];
        let (code, _, stderr, _home) = run_with_files(&files, &["x.v2"]);
        assert_eq!(code, Some(1), "{src}{stderr}");
        assert!(stderr.contains(message), "{src}{stderr}");
        match hint {
            Some(h) => assert!(stderr.contains(&format!("\n  hint: {h}\n")), "{src}{stderr}"),
            None => assert!(!stderr.contains("hint:"), "{src}{stderr}"),
        }
    }
}

#[test]
fn exec_with_too_long_a_command_line_says_how_to_pass_it() {
    // Round 23 (W5), INTERNALS 5.10: E2BIG names no fix. 60,000 names of 100 characters are past
    // Linux's 2 MiB.
    let (program, count, size) = ("true", 60_000, 100);
    let src = format!("let names = []\nfor i in 0..{count} {{ names.push(\"${{i}}\" + \"n\" * {size}) }}\ntry {{\n    exec([\"{program}\"] + names)\n}} catch e {{\n    print(e.message)\n    print(e.hint)\n}}\n");
    let (code, stdout, stderr, _home) = run_with_files(&[("long.v2", &src)], &["long.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let (message, hint) = stdout.split_once('\n').unwrap();
    let wanted = "exec: cannot start 'true': Argument list too long";
    assert!(message.starts_with(wanted), "{stdout}");
    assert_eq!(hint, "pass the data another way: as input (one per line), in a file, or a part at a time\n");
}

#[test]
fn a_member_of_a_deprecated_builtin_named_as_a_module_prints_no_warning() {
    // Review of round 23 (W4), INTERNALS 13.5: js.js looks the member up in the built-in it
    // loads, without the DeprecationWarning that loading punycode prints.
    needs!("js");
    let src = "try {\n    import { x } from js.punycode.encode\n} catch e {\n    print(e.message, \"|\", e.hint)\n}\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("p.v2", src)], &["p.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "'punycode.encode' is a function in Node's module punycode, not a module | import encode from js.punycode\n"), "{stderr}");
    assert!(!stderr.contains("Warning"), "{stderr}");
}

#[test]
fn make_dir_with_a_nul_gives_the_true_reason() {
    // Round 19 review (INTERNALS 5.10): make_dir took every error without an OS code for
    // create_dir_all's "failed to create whole tree", so a NUL in the path said "the drive or
    // share it is on isn't there" (an absolute path, on Linux too) or "The system cannot find
    // the path specified" (a relative one). It says Rust's reason, as write_file does.
    let home = TempHome::new();
    let rust = std::fs::create_dir_all("a\0b").unwrap_err();
    assert_eq!((rust.kind(), rust.raw_os_error()), (std::io::ErrorKind::InvalidInput, None), "{rust}");
    let reason = rust.to_string().trim_end_matches('.').to_string();
    let abs = home.0.display();
    let src = format!(
        "func why(f) {{\n    try {{\n        f()\n        print(\"no error\")\n    }} catch e {{\n        print(e.message)\n    }}\n}}\n\
         why(() => make_dir(\"a\\0b\"))\nwhy(() => make_dir(\"{abs}/a\\0b\"))\nwhy(() => make_dir(\"{abs}/new/a\\0b\"))\nwhy(() => write_file(\"a\\0b\", \"x\"))\n"
    );
    std::fs::write(home.0.join("n.v2"), src).unwrap();
    let stdout = ok(run_in_home(&home.0, &["n.v2"], &[])).0;
    let want = [
        format!("cannot create 'a\\u{{0}}b': {reason}"),
        format!("cannot create '{abs}/a\\u{{0}}b': {reason}"),
        format!("cannot create '{abs}/new/a\\u{{0}}b': {reason}"),
        format!("cannot write 'a\\u{{0}}b': {reason}"),
    ];
    assert_eq!(stdout.lines().collect::<Vec<_>>(), want, "{stdout}");
    assert_eq!(std::fs::read_dir(&home.0).unwrap().count(), 1, "only n.v2 is there");
}

#[test]
fn list_dir_names_the_name_that_isnt_utf8() {
    // 5.10: the name, with U+FFFD for each byte that isn't UTF-8.
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("names")).unwrap();
    let bad = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"bad\xff.txt").to_os_string();
    std::fs::write(home.0.join("names").join(bad), "x").unwrap();
    std::fs::write(home.0.join("l.v2"), "print(list_dir(\"names\"))\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["l.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("IOError: cannot list 'names': the name 'bad\u{FFFD}.txt' is not valid UTF-8 (\u{FFFD} marks what isn't), and V2's strings are: rename it\n"), "{stderr}");
    // The hint's code runs as written, and the bytes name it gives opens the file.
    let hint = "keep them as bytes in a @py block: @py(d) { import os; os.listdir(os.fsencode(d)) }, and open one there with os.path.join(os.fsencode(d), name)";
    assert!(stderr.contains(hint), "{stderr}");
    let src = "if has_lang(\"py\") {\n    let d = \"names\"\n    let name = (@py(d) { import os; os.listdir(os.fsencode(d)) })[0]\n    print(@py(d, name) { import os; open(os.path.join(os.fsencode(d), name), \"rb\").read() })\n} else {\n    print(\"no py\")\n}\n";
    std::fs::write(home.0.join("h.v2"), src).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["h.v2"], &[]);
    let required = std::env::var("V2_TEST_REQUIRE").unwrap_or_default().split([',', ' ']).any(|t| t == "py");
    if stdout != "no py\n" || required {
        assert_eq!((code, stdout.as_str()), (Some(0), "b\"x\"\n"), "{stderr}");
    }
}

#[test]
fn blocks_run_in_a_deep_temp_folder() {
    // 20.3: blocks run and doctor sees no problem when the temp folder's path is 230 characters or
    // longer.
    needs!("py");
    let home = TempHome::new();
    let mut tmp = home.0.join("tmp");
    while tmp.as_os_str().len() < 230 {
        tmp.push("a folder with a long name");
    }
    std::fs::write(home.0.join("deep.v2"), "print(@py { 6 * 7 })\n").unwrap();
    for args in [&["deep.v2"][..], &["doctor"]] {
        let mut cmd = v2_command(&home.0);
        with_temp(&mut cmd, &tmp);
        let (_, stdout, stderr) = finish(cmd.args(args).current_dir(&home.0));
        if args == ["deep.v2"] {
            assert!(stdout == "42\n", "{stdout}{stderr}");
        } else {
            assert!(!stdout.contains("temp: "), "{stdout}");
        }
    }
    assert!(names_in(&tmp).is_empty(), "the run dir is removed");
}

#[test]
fn a_home_folder_that_doesnt_exist_gets_no_cache() {
    // 18.1: no folder is made for a HOME that isn't there.
    let home = TempHome::new();
    let missing = home.0.join("nonexistent");
    std::fs::write(home.0.join("p.v2"), "print(has_lang(\"py\"))\n").unwrap();
    ok(run_in_home(&home.0, &["p.v2"], &[("HOME", missing.as_os_str())]));
    assert!(!missing.exists(), "{} was created", missing.display());
}

#[test]
fn a_relative_path_next_to_the_script_gets_a_hint() {
    // 5.10: run from another folder, a relative path misses the file beside the script.
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("proj")).unwrap();
    std::fs::write(home.0.join("proj/data.csv"), "a,b\n").unwrap();
    std::fs::write(home.0.join("proj/rel.v2"), "print(read_file(\"data.csv\"))\n").unwrap();
    let (code, _out, err) = run_in_home(&home.0, &["proj/rel.v2"], &[]);
    assert_eq!(code, Some(1), "{err}");
    let hint = "\n  hint: relative paths start in the folder you ran v2 from; for the file next to the script: read_file(\"${script_dir()}/data.csv\")\n";
    assert!(err.contains("IOError: cannot read 'data.csv': ") && err.contains(hint), "{err}");
}

#[test]
fn a_backslash_is_part_of_a_name() {
    // `/` alone separates a path's parts on Linux: `back\slash.v2` is one name in a did-you-mean
    // (19.1, 6.4) and in read_file's hint, a V2 string (5.10); `x\y` is looked up on PATH (7.5),
    // also for a custom language (7.4); `~\x` isn't in the home folder; and a Lua block finds the
    // module next to its file (13.5).
    let home = TempHome::new();
    let proj = home.0.join("proj");
    std::fs::create_dir_all(proj.join("bin")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(proj.join(name), text).unwrap();
    write(r"back\slash.v2", "print(1)\n");
    write(r"bin/x\y", "#!/bin/sh\necho ran\n");
    executable(proj.join(r"bin/x\y"));
    let (code, _, stderr) = run_in_home(&home.0, &[r"proj/back\slas.v2"], &[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.ends_with("\ndid you mean 'proj/back\\slash.v2'?\n"), "{stderr}");
    write("typo.v2", r#"import "./back\\slas.v2" as m"#);
    let (code, _, stderr) = run_in_home(&home.0, &["proj/typo.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains(" — did you mean './back\\slash.v2'?\n"), "{stderr}");
    write("data.v2", r#"import "./a\\b.txt" as m"#);
    write(r"a\b.txt", "x");
    let (_, _, stderr) = run_in_home(&home.0, &["proj/data.v2"], &[]);
    assert!(stderr.contains(r#"read a data file with read_file("${script_dir()}/a\\b.txt")"#), "{stderr}");
    // A built program as the run.
    write("app.v2", r#"try { read_file("a\\b.txt") } catch e { print(e.hint) }
print(exec(["x\\y"]).stdout.trim(), exists("~\\x"))
try { list_dir("~\\x") } catch e { print(e.message, e.hint) }
"#);
    let path = std::env::join_paths(std::iter::once(proj.join("bin")).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
    let want = "relative paths start in the folder you ran v2 from; for the file next to the script: read_file(\"${script_dir()}/a\\\\b.txt\")\nran false\ncannot list '~\\x': No such file or directory null\n";
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/app.v2"], &[("PATH", &path)]);
    assert_eq!((code, stdout.as_str()), (Some(0), want), "{stderr}");
    ok(run_in_home(&home.0, &["build", "proj/app.v2"], &[]));
    let (_, stdout, stderr) = finish(program_command(&proj.join("app"), &home.0).current_dir(&home.0).env("PATH", &path));
    assert_eq!(stdout, want, "{stderr}");
    write("v2.toml", "[lang.odd]\nrun = ['x\\y', \"{file}\"]\next = \"odd\"\n");
    write("odd.v2", "@odd {\n}\n");
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/odd.v2"], &[("PATH", &path)]);
    assert_eq!((code, stdout.as_str()), (Some(0), "ran\n"), "{stderr}");
    if needs("lua") {
        std::fs::create_dir_all(proj.join("lib")).unwrap();
        write("lib/one.lua", "return 1\n");
        write(r"lib/a\b.v2", "func f() { return @lua {\n    require(\"one\")\n} }\n");
        write("lua.v2", "import \"./lib/a\\\\b.v2\" as m\nprint(m.f())\n");
        let (code, stdout, stderr) = run_in_home(&home.0, &["proj/lua.v2"], &[]);
        assert_eq!((code, stdout.as_str()), (Some(0), "1\n"), "{stderr}");
    }
}

#[test]
fn a_path_with_a_control_character_gets_the_escape_hint() {
    // 5.10: "notes\new.txt" holds a line break: the message shows it escaped, with a hint.
    let (code, _out, err, _home) = run_with_files(&[("p.v2", "read_file(\"notes\\new.txt\")\n")], &["p.v2"]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.starts_with("p.v2:1:1: IOError: cannot read 'notes\\new.txt': "), "{err}");
    let hint = "\n  hint: in \"…\", a backslash starts an escape (\\n is a line break, \\t a tab): write the path with /, as in \"notes/new.txt\"\n";
    assert!(err.contains(hint), "{err}");
}

#[test]
fn doctor_calls_node_23_1_unsupported() {
    // 19.2: 23.0 and 23.1 are newer than the minimum but can't run ts: `unsupported`, not `old`.
    let home = TempHome::new();
    let bin = home.0.join("fake bin");
    std::fs::create_dir_all(&bin).unwrap();
    let node = bin.join("node");
    std::fs::write(&node, "#!/bin/sh\necho v23.1.0\n").unwrap();
    executable(&node);
    let stdout = ok(run_in_home(&home.0, &["doctor"], &[("PATH", bin.as_os_str())])).0;
    let rows = doctor_rows(&stdout);
    let node = node.display().to_string();
    assert_eq!(rows["js"], ["unsupported", node.as_str(), "23.1.0", "PATH"], "{stdout}");
    assert!(stdout.contains("\n  js: not supported: found 23.1.0, which has no type stripping; V2 needs 22.13+, not 23.0 or 23.1; install: "), "{stdout}");
    assert!(!stdout.contains("js: skipped"), "{stdout}");
}

#[test]
fn a_tilde_path_entry_is_named_by_doctor_and_engine_not_found() {
    // Round 19, 7.5: export PATH="~/.nvm/…/bin:$PATH" (quoted, so not expanded): only bash's own
    // lookup expands ~, so V2 skips the entry as relative, as execvp and dash do, and says so.
    let home = TempHome::new();
    let (nvm, system) = (home.0.join(".nvm/v24/bin"), home.0.join("system"));
    for (dir, version) in [(&nvm, "v24.1.0"), (&system, "v22.13.0")] {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("node"), format!("#!/bin/sh\necho {version}\n")).unwrap();
        executable(dir.join("node"));
    }
    let why = "(its PATH entry starts with ~, which only bash expands: write $HOME/.nvm/v24/bin in your startup file)";
    let path = format!("~/.nvm/v24/bin:{}", system.display());
    let stdout = ok(run_in_home(&home.0, &["doctor"], &[("PATH", std::ffi::OsStr::new(&path))])).0;
    let used = system.join("node").display().to_string();
    assert_eq!(doctor_rows(&stdout)["js"], ["ok", used.as_str(), "22.13.0", "PATH"], "{stdout}");
    assert!(stdout.contains(&format!("\n  js: skipped ~/.nvm/v24/bin/node {why}\n")), "{stdout}");
    // After the one V2 uses, bash runs that one too: nothing to say.
    let after = format!("{}:~/.nvm/v24/bin", system.display());
    let (_, stdout, _) = run_in_home(&home.0, &["doctor"], &[("PATH", std::ffi::OsStr::new(&after))]);
    assert!(!stdout.contains("~/.nvm"), "{stdout}");
    // Nothing else on PATH: LangNotFoundError's skipped line.
    std::fs::write(home.0.join("j.v2"), "@js { 1 }\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["j.v2"], &[("PATH", std::ffi::OsStr::new("~/.nvm/v24/bin"))]);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("LangNotFoundError: language 'js' (JavaScript) not found\n"), "{stderr}");
    assert!(stderr.contains(&format!("\n    tried: node on PATH\n    skipped: ~/.nvm/v24/bin/node {why}\n    install: ")), "{stderr}");
}

#[test]
fn a_conda_run_command_is_told_to_pass_input_and_output_through() {
    // Round 19, 8.4: `conda run` keeps the program's standard input and output unless given
    // --no-capture-output, so the worker ends with code 0 before its hello, with nothing above
    // the message. This conda answers --version as the environment's Python, then exits at once.
    let home = TempHome::new();
    let conda = fake_conda(&home.0);
    std::fs::write(home.0.join("s.v2"), "@py { 1 }\n").unwrap();
    let general = "LangCrashError: language 'py' exited during startup (exit code 0); see its error output above, if any; it ended without a word to V2, which talks to the program over its standard input and output: a command that runs it through another program must pass them through";
    let python = "envs/sales/bin/python";
    let conda_line = format!("; conda run passes them through only with --no-capture-output: add it after run, or name the environment's python ({python} in conda's folder) in [lang.py] program\n");
    for (words, named) in [("'run', '-n', 'sales', 'python'", true), ("'run', '--no-capture-output', '-n', 'sales', 'python'", false)] {
        std::fs::write(home.0.join("v2.toml"), format!("[lang.py]\nprogram = ['{}', {words}]\n", conda.display())).unwrap();
        let (code, _, stderr) = run_in_home(&home.0, &["s.v2"], &[]);
        assert_eq!(code, Some(1), "{stderr}");
        let want = if named { format!("{general}{conda_line}") } else { format!("{general}\n") };
        assert!(stderr.starts_with("s.v2:1:1: ") && stderr.contains(&want), "{words}: {stderr}");
    }
}

/// A `conda` in `home`/conda/bin that answers `--version` as the environment's program (Node.js
/// when the words have `node`, else Python), then exits at once, as `conda run` does to a worker
/// whose protocol it keeps or closes.
fn fake_conda(home: &Path) -> PathBuf {
    let bin = home.join("conda").join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let conda = bin.join("conda");
    let script = "#!/bin/sh\nnode=\nfor a in \"$@\"; do [ \"$a\" = node ] && node=1; done\nfor a in \"$@\"; do\n  if [ \"$a\" = --version ]; then\n    if [ -n \"$node\" ]; then echo v22.14.0; else echo Python 3.12.1; fi\n    exit 0\n  fi\ndone\nexit 0\n";
    std::fs::write(&conda, script).unwrap();
    executable(&conda);
    conda
}

#[test]
fn doctor_and_a_js_run_name_a_conda_run_that_cant_work() {
    // Review of round 19, 8.4 and 19.2: doctor gives the run's advice from the configured
    // command's words; js talks over two pipes of its own (V2_VEP_FDS), which conda run
    // closes even with --no-capture-output, so naming the environment's node is the fix there.
    let home = TempHome::new();
    let conda = fake_conda(&home.0);
    let toml = |py: &str, js: &str| format!("[lang.py]\nprogram = ['{0}', {py}]\n[lang.js]\nprogram = ['{0}', {js}]\n", conda.display());
    let (captured, passed) = ("'run', '-n', 'sales', 'python'", "'run', '--no-capture-output', '-n', 'sales', 'python'");
    let (node_captured, node_passed) = ("'run', '-n', 'web', 'node'", "'run', '--no-capture-output', '-n', 'web', 'node'");
    let python = "envs/sales/bin/python";
    let py_note = format!("\n  py: V2 talks to the program over its standard input and output, and conda run passes them through only with --no-capture-output: add it after run, or name the environment's python ({python} in conda's folder) in [lang.py] program\n");
    let pipes = "\n  js: V2 talks to the program over two pipes it inherits (named in V2_VEP_FDS), and conda run closes them, even with --no-capture-output: name the environment's node (envs/web/bin/node in conda's folder) in [lang.js] program\n";
    for (py, js, py_told) in [(captured, node_passed, true), (passed, node_captured, false)] {
        std::fs::write(home.0.join("v2.toml"), toml(py, js)).unwrap();
        let stdout = ok(run_in_home(&home.0, &["doctor"], &[])).0;
        let rows = doctor_rows(&stdout);
        // Round 21 (L1): no block can run, so the row is broken and the engine isn't ready (ts
        // runs on js), and DOCS 15's `grep -q '^ready:.* py'` fails as the scripts would.
        let status = |told: bool| if told { "broken" } else { "ok" };
        assert_eq!((&*rows["py"][0], &*rows["js"][0], &*rows["ts"][0]), (status(py_told), "broken", "broken"), "{stdout}");
        // The run engines this machine has are ready too; py, js and ts as told.
        let line = stdout.lines().find_map(|l| l.strip_prefix("ready: ")).unwrap_or_default();
        let listed: Vec<&str> = line.split(", ").collect();
        for (id, told) in [("py", py_told), ("js", true), ("ts", true)] {
            assert_eq!(listed.contains(&id), !told, "{id}: {stdout}");
        }
        assert!(stdout.contains("\n  ts: @ts blocks run on the js language: see js above\n"), "{stdout}");
        assert_eq!(stdout.contains(&py_note), py_told, "{py}: {stdout}");
        assert!(stdout.contains(pipes), "{js}: {stdout}");
        assert!(!stdout.contains("ts: V2 talks"), "{stdout}");
    }
    // The run's words about js's channel.
    std::fs::write(home.0.join("v2.toml"), toml(captured, node_passed)).unwrap();
    std::fs::write(home.0.join("j.v2"), "@js { 1 }\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["j.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    let want = "LangCrashError: language 'js' exited during startup (exit code 0); see its error output above, if any; it ended without a word to V2, which talks to the program over two pipes it inherits (named in V2_VEP_FDS): a command that runs it through another program must leave them open; conda run closes them, even with --no-capture-output: name the environment's node (envs/web/bin/node in conda's folder) in [lang.js] program";
    assert!(stderr.starts_with("j.v2:1:1: ") && stderr.contains(want), "{stderr}");
}

#[test]
fn doctor_quotes_a_configured_command_with_a_space() {
    // 19.2: an item with a space is quoted when there is more than one, also when it isn't found.
    let files = [("v2.toml", "[lang.py]\nprogram = [\"no such/python\", \"-X\", \"utf8\"]\n")];
    let (code, stdout, stderr, _home) = run_with_files(&files, &["doctor"]);
    assert_eq!(code, Some(0), "{stderr}");
    let command = &doctor_rows(&stdout)["py"][1];
    assert!(command.starts_with('"') && command.ends_with("python\" -X utf8"), "{stdout}");
}

#[test]
fn an_uncaught_engine_not_found_exits_3() {
    // R48 (LangNotFoundError part) and INTERNALS 19.1: no usable toolchain is exit 3; it is catchable.
    let script = "print(\"before\")\n@py {\n    x = 1\n}\n";
    let missing = [("V2_LANG_PY", "missing/python.exe")];
    let (code, stdout, stderr, _) = run_with_files_env(&[("main.v2", script)], &["main.v2"], &missing);
    assert_eq!(code, Some(3), "{stderr}");
    assert_eq!(stdout, "before\n");
    assert!(stderr.starts_with("main.v2:2:1: LangNotFoundError: language 'py' program '") && stderr.contains("not found (set by V2_LANG_PY)"), "{stderr}");
    let files = [("v2.toml", "[lang.py]\nprogram = [\"missing/python.exe\"]\n"), ("main.v2", script)];
    let (code, _, stderr, _) = run_with_files(&files, &["main.v2"]);
    assert_eq!(code, Some(3), "{stderr}");
    let caught = "try {\n    @py {\n        x = 1\n    }\n} catch e {\n    print(e.type)\n}\n";
    let (code, stdout, stderr, _) = run_with_files_env(&[("main.v2", caught)], &["main.v2"], &missing);
    assert_eq!((code, stdout.as_str()), (Some(0), "LangNotFoundError\n"), "{stderr}");
}

#[test]
fn a_module_written_during_the_run_is_parsed_when_imported() {
    // late.v2 doesn't exist at startup, so the startup parse skips it; the import parses it
    // (INTERNALS 6.4 step 1). write_file is relative to the working directory, which
    // run_generated sets to the script's folder.
    // A missing module is not remembered: a later import retries (ch. 21 Host rows).
    let src = "write_file(\"late.v2\", \"let answer = 42\\n\")\n\
               import \"./late.v2\" as late\n\
               print(late.answer)\n\
               write_file(\"broken.v2\", \"let = 1\\n\")\n\
               try { import \"./broken.v2\" as b } catch e { print(e.message) }\n\
               try { import \"./later.v2\" as l } catch e { print(e.type) }\n\
               write_file(\"later.v2\", \"let n = 5\\n\")\n\
               import \"./later.v2\" as later\n\
               print(later.n)\n";
    let stdout = ok(run_generated("main.v2", src)).0;
    assert_eq!(stdout, "42\ncannot import './broken.v2': broken.v2:1:5: SyntaxError: expected a name after `let`, found `=`\nImportError\n5\n");
}

#[test]
fn deep_recursion_then_a_long_chain_is_a_recursion_error() {
    // The stack guard covers every expression node, so a 9,990-term chain evaluated near the
    // bottom of a deep recursion raises RecursionError instead of overflowing (INTERNALS 5.9).
    let chain = " + 1".repeat(9_990);
    for depth in [0, 500, 1000, 1500] {
        let src = format!(
            "func plain(m) {{ if m == 0 {{ return deep(100) }}; return plain(m - 1) }}\n\
             func deep(n) {{\n    if n == 0 {{ return 0 }}\n    return deep(n - 1){chain}\n}}\n\
             try {{ print(plain({depth})) }} catch e {{ print(e.type + \": \" + e.message) }}\n"
        );
        let (code, stdout, stderr) = run_generated("chain.v2", &src);
        assert_eq!(code, Some(0), "depth {depth}: {stderr}");
        assert!(stdout.starts_with("RecursionError: maximum call depth ") || stdout.trim().parse::<i64>().is_ok(), "depth {depth}: {stdout:?}");
    }
}

#[test]
fn generated_input_never_overflows_the_stack() {
    // A million-term chain is a SyntaxError, not a crash (INTERNALS 4.1).
    for (name, src) in [
        ("plus.v2", format!("let x = 1{}\n", " + 1".repeat(1_000_000))),
        ("member.v2", format!("let a = 1\nlet x = a{}\n", ".b".repeat(1_000_000))),
        ("nested.v2", format!("let x = {}1{}\n", "(".repeat(100_000), ")".repeat(100_000))),
        // Groups of 9,999-link chains, each under the next one's chain.
        ("groups.v2", {
            let mut s = "a".to_string();
            for _ in 0..250 {
                s = format!("({s}{})", " + a".repeat(9_999));
            }
            format!("let x = {s}\n")
        }),
    ] {
        let (code, _, err) = run_generated(name, &src);
        assert_eq!(code, Some(1), "{name}: {err}");
        let message = if name == "nested.v2" { "SyntaxError: nested too deeply" } else { "SyntaxError: expression too long" };
        assert!(err.contains(message), "{name}: {err}");
    }
}

#[test]
fn nesting_stops_past_256_levels() {
    // A body is a level, and so is each expression, a statement's own included (INTERNALS 4.1).
    let parens = |n: usize| format!("let x = {}1{}\n", "(".repeat(n), ")".repeat(n));
    let ifs = |n: usize| format!("{}{}", "if true {\n".repeat(n), "}\n".repeat(n));
    for (src, fits) in [(parens(255), true), (parens(256), false), (ifs(256), true), (ifs(257), false)] {
        let (code, _, stderr, _home) = run_with_files(&[("deep.v2", &src)], &["deep.v2"]);
        assert_eq!(code == Some(0), fits, "{stderr}");
        assert_eq!(stderr.contains("SyntaxError: nested too deeply"), !fits, "{stderr}");
    }
}

// ---------------------------------------------------------------------------------------------
// The harness checks itself

#[test]
fn header_parsing() {
    let h = parse_header("// exit: 1\n// stderr: a\n// note: just a comment\n// stderr: b\n// args: x y\nprint(1)\n// exit: 9\n")
        .unwrap();
    assert_eq!(h.exit, 1);
    assert_eq!(h.stderr, vec!["a", "b"]);
    assert_eq!(h.args, vec!["x", "y"]);
    assert_eq!(h.timeout, DEFAULT_TIMEOUT_SECS);
    assert!(parse_header("// exit: one\n").is_err());
    assert_eq!(parse_header("\u{feff}// exit: 3\r\n").unwrap().exit, 3);
}

// ---------------------------------------------------------------------------------------------
// Mutation kills

/// `v2 ARGS` in an existing home, with extra environment.
#[track_caller]
fn run_in_home(home: &Path, args: &[&str], env: &[(&str, &std::ffi::OsStr)]) -> (Option<i32>, String, String) {
    finish(v2_command(home).args(args).envs(env.iter().copied()).current_dir(home))
}

#[test]
fn runs_use_the_probe_cache_and_doctor_probes_afresh() {
    needs!("py", "js");
    let home = home_with(&[("probe.v2", "print(has_lang(\"py\"), has_lang(\"js\"))\n")]);
    let stdout = ok(run_in_home(&home.0, &["probe.v2"], &[])).0;
    assert_eq!(stdout, "true true\n", "this test needs py and js");
    let cache = home.0.join(".v2").join("cache").join("toolchains.json");
    // Every usable entry now claims 99.0.0, a version no real probe prints.
    let tamper = || {
        let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        for e in v["entries"].as_object_mut().unwrap().values_mut() {
            *e = "99.0.0".into();
        }
        std::fs::write(&cache, v.to_string()).unwrap();
    };
    let tampered = || std::fs::read_to_string(&cache).unwrap().contains("99.0.0");
    tamper();
    assert_eq!(run_in_home(&home.0, &["probe.v2"], &[]).1, "true true\n");
    assert!(tampered(), "a run reads the cache and keeps its hits (7.7)");
    let stdout = ok(run_in_home(&home.0, &["doctor"], &[])).0;
    assert!(!stdout.contains("99.0.0") && !tampered(), "doctor probes afresh (19.2):\n{stdout}");
}

#[test]
fn doctor_columns_are_longest_cell_plus_two() {
    let (code, stdout, stderr, _) = run_with_files(&[], &["doctor"]);
    assert_eq!(code, Some(0), "{stderr}");
    let lines: Vec<&str> = stdout.lines().take_while(|l| !l.starts_with("notes:") && !l.starts_with("config file:")).collect();
    let header = lines[0];
    let starts: Vec<usize> = ["LANGUAGE", "STATUS", "VERSION", "FROM", "COMMAND"].iter().map(|h| header.find(h).unwrap()).collect();
    for c in 0..4 {
        let longest = lines.iter().map(|l| l.get(starts[c]..starts[c + 1]).unwrap_or_default().trim_end().chars().count()).max().unwrap();
        assert_eq!(starts[c + 1] - starts[c], longest + 2, "column {c}:\n{stdout}");
    }
}

#[test]
fn doctor_without_engines_notes_install_hints() {
    let home = TempHome::new();
    let empty = home.0.join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    let stdout = ok(run_in_home(&home.0, &["doctor"], &[("PATH", empty.as_os_str())])).0;
    let rows = doctor_rows(&stdout);
    for id in ["py", "js", "ts"] {
        assert_eq!(rows[id], ["missing", "-", "-", "-"], "{stdout}");
        assert!(stdout.contains(&format!("\n  {id}: not found; install: ")), "{stdout}");
    }
    // With no PATH at all, installing wouldn't help: nothing was searched (19.2).
    let (_, unset, _) = run_in_home(&home.0, &["doctor"], &[("PATH", std::ffi::OsStr::new(""))]);
    assert!(unset.contains("\n  py: not found: PATH isn't set, so nothing was searched; set it, or name the program in v2.toml, [lang.py] program\n"), "{unset}");
    assert!(unset.contains("\n  ts: not found: PATH isn't set, so nothing was searched; set it, or name the program in v2.toml, [lang.js] program\n"), "{unset}");
    // Then the version line for bug reports and what it means for the user's scripts (19.2).
    let end = format!(
        "config file: none\nv2 {} (VEP/1), {} {}\nready: none\nnot ready: py, js, ts, {} (see the notes); plain V2 scripts still run\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        // The compiled engines are Linux's (2.3-2.5, 6.2, 6.3).
        "c, cpp, rust, zig, go, lua, ruby, java, cs",
    );
    assert!(stdout.ends_with(&end), "{stdout}");
}

#[test]
fn an_inner_import_that_fails_at_load_starts_no_worker() {
    // INTERNALS 12.1: a block's inner imports (step 5) are checked before its engine's worker
    // starts (step 6). A sitecustomize.py on PYTHONPATH marks every Python start; the probe
    // (`--version`) doesn't run it.
    needs!("py");
    let mark = "import os\nopen(os.path.join(os.path.dirname(os.path.abspath(__file__)), 'started'), 'a').write('x')\n";
    let failing = "try {\n    @py {\n        @import { nope } from v2\n        pass\n    }\n} catch e {\n    print(e.type, e.message)\n}\n";
    let files = [("site/sitecustomize.py", mark), ("main.v2", failing), ("v2.toml", "")];
    let (code, out, err, home) = run_with_files_env(&files, &["main.v2"], &[("PYTHONPATH", "site")]);
    assert_eq!((code, out.as_str()), (Some(0), "ImportError 'nope' is not a top-level name in main.v2\n"), "{err}");
    assert!(!home.0.join("site/started").exists(), "no Python worker was started");
    // The control: a block that loads starts one.
    let files = [("site/sitecustomize.py", mark), ("main.v2", "@py { pass }\n"), ("v2.toml", "")];
    let (code, _, err, home) = run_with_files_env(&files, &["main.v2"], &[("PYTHONPATH", "site")]);
    assert_eq!(code, Some(0), "{err}");
    assert!(home.0.join("site/started").exists(), "the marker works");
}

#[test]
fn an_uncaught_foreign_error_prints_like_docs_10() {
    // R16 (uncaught): the header at the foreign frame's .v2 position, the excerpt and caret, then
    // the foreign frames before V2's (DOCS 10, INTERNALS 2.4, 2.5, 12.6). Python 3.11+ reports
    // columns; 3.10 would put the caret at the line's first character.
    let py = "@py risky {\n    def ratio(a, b):\n        return a / b\n    @export { ratio }\n}\nimport { ratio } from risky\n\n\nratio(1, 0)\n";
    let js = "@js calc {\n    function ratio(a, b) {\n        if (b === 0) throw new RangeError(\"division by zero\");\n        return a / b;\n    }\n    @export { ratio }\n}\nimport { ratio } from calc\nfunc go() {\n    return ratio(1, 0)\n}\ngo()\n";
    let has_cols = needs("py") && {
        let out = ok(run_generated("cols.v2", "print(@py { import sys; sys.version_info >= (3, 11) })\n")).0;
        out == "true\n"
    };
    let py_expected = if has_cols {
        "main.v2:3:16: ForeignError: ZeroDivisionError: division by zero\n    return a / b\n           ^\n  at ratio (main.v2:3, in @py risky)\n  at main.v2:9\n"
    } else {
        "main.v2:3:9: ForeignError: ZeroDivisionError: division by zero\n    return a / b\n    ^\n  at ratio (main.v2:3, in @py risky)\n  at main.v2:9\n"
    };
    let cases = [
        ("py", py, py_expected),
        ("js", js, "main.v2:3:28: ForeignError: RangeError: division by zero\n    if (b === 0) throw new RangeError(\"division by zero\");\n                       ^\n  at ratio (main.v2:3, in @js calc)\n  at go (main.v2:10)\n  at main.v2:12\n"),
    ];
    for (tag, src, expected) in cases {
        if !needs(tag) {
            continue;
        }
        let (code, out, err, _home) = run_with_files(&[("main.v2", src), ("v2.toml", "")], &["main.v2"]);
        assert_eq!((code, out.as_str(), err.as_str()), (Some(1), "", expected), "{tag}");
    }
}

// ---------------------------------------------------------------------------------------------
// The phase 0-1 audit (ROADMAP 1.14): promises that had no test

#[test]
fn a_syntax_error_is_the_first_thing_on_stderr() {
    // R07: stderr *starts* with the diagnostic (the harness finds header lines in order only).
    let src = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/host/syntax/unterminated.v2")).unwrap();
    let first = parse_header(&src).unwrap().stderr[0].clone();
    let (code, stdout, stderr) = run_generated("unterminated.v2", &src);
    assert_eq!((code, stdout.as_str()), (Some(1), ""), "{stderr}");
    assert!(stderr.starts_with(&format!("{first}\n")), "{stderr}");
}

#[test]
fn exit_codes_past_8_bits() {
    // DOCS 3.11: only the low 8 bits of exit's code reach the shell.
    for (n, shell) in [(257, 1), (-1, 255)] {
        let (code, _, stderr) = run_generated("exit.v2", &format!("exit({n})\n"));
        assert_eq!(code, Some(shell), "exit({n}): {stderr}");
    }
}

#[test]
fn args_and_getenv_turn_invalid_utf8_into_replacement_characters() {
    // DOCS 3.11: they don't fail on bytes that aren't UTF-8.
    use std::os::unix::ffi::OsStrExt;
    let home = home_with(&[("a.v2", "print(args())\nprint(env(\"V2_BAD\"))\n")]);
    let (code, stdout, stderr) = finish(v2_command(&home.0).arg("a.v2").arg(std::ffi::OsStr::from_bytes(b"x\xfey")).env("V2_BAD", std::ffi::OsStr::from_bytes(b"a\xffb")).current_dir(&home.0));
    assert_eq!((code, stdout.as_str()), (Some(0), "[\"x\u{FFFD}y\"]\na\u{FFFD}b\n"), "{stderr}");
}

#[test]
fn check_starts_no_engine_and_writes_nothing() {
    // DOCS 15, 16: `v2 check` only parses and checks. Blocks, package imports and imports from
    // blocks start nothing, run nothing and write nothing, not even the probe cache.
    let src = "import { mean } from py.statistics\n@py stats {\n    def f():\n        return 1\n    @export { f }\n}\nimport { f } from stats\n@py { open(\"ran_py.txt\", \"w\").write(\"x\") }\n@js { require(\"fs\").writeFileSync(\"ran_js.txt\", \"x\") }\nprint(f(), mean([1]))\n";
    let (code, stdout, stderr, home) = run_with_files(&[("c.v2", src), ("v2.toml", "# root\n")], &["check", "c.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "check c.v2: 1 file, 0 errors\n"), "{stderr}");
    let mut left = names_in(&home.0);
    left.sort();
    assert_eq!(left, ["c.v2", "v2.toml"]);
}

#[test]
fn a_waiting_import_that_failed_is_tried_again_at_its_next_use() {
    // INTERNALS 12.7, ch. 21: a waiting @import that fails when its language starts leaves its
    // references waiting; each use tries again, and works once the module exists.
    needs!("py");
    let src = "import { hi } from py.late_mod\nprint(\"waiting\")\ntry {\n    @py { print(\"not printed\") }\n} catch e {\n    print(\"first:\", e.type, e.message)\n}\ntry {\n    print(hi())\n} catch e {\n    print(\"second:\", e.type, e.message)\n}\nwrite_file(\"late_mod.py\", \"def hi():\\n    return 'hi'\\n\")\n@py {\n    import importlib\n    importlib.invalidate_caches()\n}\nprint(hi())\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("retry.v2", src), ("v2.toml", "# root\n")], &["retry.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let missing = "ImportError No module named 'late_mod'";
    assert_eq!(stdout, format!("waiting\nfirst: {missing}\nsecond: {missing}\nhi\n"));
}

#[test]
fn exit_inside_nested_foreign_calls_runs_no_finally() {
    // ch. 21 Host row, INTERNALS 9.10: exit() under V2 -> js -> py -> V2 ends the run with its
    // code at once; no `finally` runs, V2's or the workers'.
    needs!("py", "js");
    let src = r#"@py w {
    def go(f):
        try:
            f()
        finally:
            open("py_finally.txt", "w").write("ran")
    @export { go }
}
@js j {
    function jgo(f) {
        try {
            return f()
        } finally {
            require("fs").writeFileSync("js_finally.txt", "ran")
        }
    }
    @export { jgo }
}
import { go } from w
import { jgo } from j
print("start")
try {
    jgo(() => go(() => exit(5)))
} finally {
    write_file("v2_finally.txt", "ran")
}
print("not reached")
"#;
    let (code, stdout, stderr, home) = run_with_files(&[("nested.v2", src)], &["nested.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(5), "start\n"), "{stderr}");
    std::thread::sleep(Duration::from_millis(300));
    let ran: Vec<String> = names_in(&home.0).into_iter().filter(|n| n.ends_with("_finally.txt")).collect();
    assert!(ran.is_empty(), "these finally blocks ran: {ran:?}");
}

#[test]
fn workers_run_in_v2s_working_directory_and_environment() {
    // DOCS 16, INTERNALS 8.3: workers inherit V2's working directory, not the script's folder,
    // and its environment.
    needs!("py", "js");
    let home = TempHome::new();
    let main = "print(@py { import os; [os.path.basename(os.getcwd()), os.environ.get(\"V2_TEST_MARK\")] })\nprint(@js { [require(\"path\").basename(process.cwd()), process.env.V2_TEST_MARK] })\n";
    write_files(&home.0, &[("proj/v2.toml", "# root\n"), ("proj/sub/main.v2", main)]);
    std::fs::create_dir_all(home.0.join("work")).unwrap();
    let (code, stdout, stderr) = finish(v2_command(&home.0).arg(home.0.join("proj/sub/main.v2")).current_dir(home.0.join("work")).env("V2_TEST_MARK", "mark"));
    assert_eq!((code, stdout.as_str()), (Some(0), "[\"work\", \"mark\"]\n[\"work\", \"mark\"]\n"), "{stderr}");
}

#[test]
fn js_packages_are_found_through_node_path() {
    // DOCS 7: after the node_modules folders from the script's folder up, Node looks in NODE_PATH.
    needs!("js");
    let home = TempHome::new();
    let main = "import { hi } from js.npmod\nprint(hi())\nprint(@js { require(\"npmod\").hi() })\n";
    write_files(&home.0, &[("np/npmod/index.js", "exports.hi = () => \"from NODE_PATH\";\n"), ("proj/v2.toml", "# root\n"), ("proj/main.v2", main)]);
    let run = |node_path: Option<PathBuf>| finish(v2_command(&home.0).arg("proj/main.v2").current_dir(&home.0).env_remove("NODE_PATH").envs(node_path.map(|p| ("NODE_PATH", p))));
    let (code, stdout, stderr) = run(Some(home.0.join("np")));
    assert_eq!((code, stdout.as_str()), (Some(0), "from NODE_PATH\nfrom NODE_PATH\n"), "{stderr}");
    let (code, _, stderr) = run(None);
    assert!(code == Some(1) && stderr.contains("Cannot find module 'npmod'"), "{stderr}");
}

#[test]
fn jsx_files_run_through_a_loader_from_node_options() {
    // DOCS 7, INTERNALS 13.5: a .jsx or .tsx file goes to Node like any other, so a loader that
    // NODE_OPTIONS registers (--require @babel/register) runs it, for an @import and a block's
    // require alike, and a syntax error it leaves gets no JSX hint. Without one: the hint.
    needs!("js");
    let hook = r#"const fs = require('fs');
for (const ext of ['.jsx', '.tsx']) {
  require.extensions[ext] = (m, file) => m._compile(fs.readFileSync(file, 'utf8').replace(/<b>(\w+)<\/b>/g, '"$1"').replace(/: number/g, ''), file);
}
"#;
    let main = r#"print(@js { require("./comp.jsx")() })
import js."./comp.jsx" as comp
print(comp())
import { typed } from ts."./typed.tsx"
print(typed(2))
try {
    print(@js { require("./bad.jsx") })
} catch e {
    print(e.type, "|", e.hint)
}
"#;
    let home = TempHome::new();
    write_files(&home.0, &[
        ("hook.cjs", hook),
        ("comp.jsx", "module.exports = () => <b>hi</b>;\n"),
        ("typed.tsx", "exports.typed = (n: number) => n * 2;\n"),
        ("bad.jsx", "module.exports = <i>x</i>;\n"),
        ("main.v2", main),
    ]);
    let run = |node_options: Option<&str>| finish(v2_command(&home.0).arg("main.v2").current_dir(&home.0).env_remove("NODE_OPTIONS").envs(node_options.map(|o| ("NODE_OPTIONS", o))));
    let (code, stdout, stderr) = run(Some("--require ./hook.cjs"));
    assert_eq!((code, stdout.as_str()), (Some(0), "hi\nhi\n4\nForeignError | null\n"), "{stderr}");
    let (code, stdout, stderr) = run(None);
    let hint = "hint: Node has no JSX, so it can't run .jsx or .tsx files: compile comp.jsx first";
    assert!(code == Some(1) && stdout.is_empty() && stderr.contains(hint), "{stdout}{stderr}");
}

#[test]
fn a_nested_typescript_file_gets_its_own_module_form() {
    // INTERNALS 12.5 (round 18 review): import = and export = are written as the file that
    // failed takes them: an .mts or .cts file that a .ts file imports gets its own form where
    // Node names that file (24); Node 22 names none, and the imported .ts file's form is left.
    needs!("ts");
    let stripped = "Node runs TypeScript by removing its types, and ";
    let cases = [
        ("outer_m.ts", "export { f } from \"./inner.mts\";\n", "inner.mts", "import fs = require(\"fs\");\nexport const f = 1;\n", "import x = require(…) is code: write import x from \"…\""),
        ("outer_c.ts", "import inner from \"./inner.cts\";\nexport const f = inner.g;\n", "inner.cts", "const g = 2;\nexport = { g };\n", "export = is code: write module.exports = x"),
    ];
    for (outer, outer_src, inner, inner_src, form) in cases {
        let main = format!("import {{ f }} from ts.\"./{outer}\"\nprint(f)\n");
        let (code, stdout, stderr, _home) = run_with_files(&[("main.v2", &*main), (outer, outer_src), (inner, inner_src)], &["main.v2"]);
        assert_eq!(code, Some(1), "{stdout}{stderr}");
        let hint = stderr.lines().find_map(|l| l.trim().strip_prefix("hint: ")).unwrap_or_else(|| panic!("{stderr}"));
        // Where a frame names the inner file, the hint is that file's; else the .ts file's.
        if stderr.contains(&format!("{inner}:")) {
            assert_eq!(hint, format!("{stripped}{form}"), "{stderr}");
        } else {
            assert!(hint.starts_with(stripped) && hint.contains("in CommonJS, or"), "{stderr}");
        }
    }
}

#[test]
fn ts_module_keyword_gets_the_hint_of_its_message() {
    // INTERNALS 12.5: Node 24 refuses `module M` for its keyword, and Node 22.13 as a namespace,
    // as it does a namespace with only types, which Node 24 runs. Each message gets its own hint.
    needs!("ts");
    let main = r#"func show(f) {
    try {
        print(f())
    } catch e {
        print(e.message, "=>", e.hint)
    }
}
show(() => {
    return @ts {
        module M { export type T = number }
        1
    }
})
show(() => {
    import { x } from ts."./mk.ts"
    return x
})
show(() => {
    return @ts {
        module V { export const x = 1 }
        V.x
    }
})
show(() => {
    return @ts {
        namespace N { export type T = number }
        2
    }
})
"#;
    let mk = "module M { export type T = number }\nexport const x = 1;\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("main.v2", main), ("mk.ts", mk)], &["main.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let module = "write namespace M for module M: Node's type stripping takes only that spelling, and only for a namespace of types (one with values is code: use a module of its own (a file) or an object, as in const NS = { x: 1 })";
    let namespace = "Node runs TypeScript by removing its types, and a namespace with values is code (an older Node, such as 22.13, refuses even one with only types): use a module of its own (a file) or an object, as in const NS = { x: 1 }";
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 4, "{stdout}");
    // Round 18 review: a module with values is refused either way, and the hint says so first.
    for line in &lines[..3] {
        let (message, hint) = line.split_once(" => ").unwrap_or_else(|| panic!("{stdout}"));
        if message.contains("`module` keyword is not supported") {
            assert_eq!(hint, module, "{stdout}");
        } else {
            assert!(message.contains("namespace declaration is not supported"), "{stdout}");
            assert_eq!(hint, namespace, "{stdout}");
        }
    }
    let refused = lines[3].contains("namespace declaration is not supported") && lines[3].ends_with(&format!(" => {namespace}"));
    assert!(lines[3] == "2" || refused, "{stdout}");
}

/// The Python that blocks run on here (a block's `sys.executable`), for tests that make their own
/// venv or engine command.
fn block_python() -> String {
    let stdout = ok(run_generated("which.v2", "print(@py { import sys; sys.executable })\n")).0;
    stdout.trim().to_string()
}

/// The first folder named `name` under `root`.
fn find_dir(root: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == name) {
                return Some(p);
            }
            if let Some(found) = find_dir(&p, name) {
                return Some(found);
            }
        }
    }
    None
}

#[test]
fn a_python_venv_from_v2_toml_is_used_unless_v2_engine_py_is_set() {
    // DOCS 5, 7, 14: `[python] venv`, relative to the v2.toml, gives blocks that venv's Python and
    // its packages; `V2_LANG_PY` wins over it, and `[lang.py] program` beside it in v2.toml
    // is a configuration error (INTERNALS 18.3).
    needs!("py");
    let python = block_python();
    let home = TempHome::new();
    let made = Command::new(&python).args(["-m", "venv", "--without-pip"]).arg(home.0.join(".venv")).output().expect("run python -m venv");
    assert!(made.status.success(), "python -m venv: {}", String::from_utf8_lossy(&made.stderr));
    let site = find_dir(&home.0.join(".venv"), "site-packages").expect("the venv's site-packages");
    std::fs::write(site.join("venvonly.py"), "def where():\n    return \"venv package\"\n").unwrap();
    std::fs::create_dir_all(home.0.join("sub")).unwrap();
    let main = "import { where } from py.venvonly\nprint(where())\nprint(@py { import os, sys; os.path.basename(sys.prefix) })\n";
    std::fs::write(home.0.join("sub/main.v2"), main).unwrap();
    std::fs::write(home.0.join("v2.toml"), "[python]\nvenv = \".venv\"\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["sub/main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "venv package\n.venv\n"), "{stderr}");
    std::fs::write(home.0.join("v2.toml"), format!("[python]\nvenv = \".venv\"\n\n[lang.py]\nprogram = ['{python}']\n")).unwrap();
    std::fs::write(home.0.join("sub/main.v2"), "print(@py { import os, sys; os.path.basename(sys.prefix) })\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["sub/main.v2"], &[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("config error: [python] venv and [lang.py] program both choose the Python: keep one"), "{stderr}");
    std::fs::write(home.0.join("v2.toml"), "[python]\nvenv = \".venv\"\n").unwrap();
    let stdout = ok(run_in_home(&home.0, &["sub/main.v2"], &[("V2_LANG_PY", std::ffi::OsStr::new(&python))])).0;
    assert_ne!(stdout, ".venv\n", "V2_LANG_PY lost to the venv");
    // Round 22 (4) and its review (6): the venv's own module, missing from the Python
    // V2_LANG_PY names: the hint says why, before the install line (INTERNALS 13.5).
    std::fs::write(home.0.join("sub/main.v2"), "import { where } from py.venvonly\nprint(where())\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["sub/main.v2"], &[("V2_LANG_PY", std::ffi::OsStr::new(&python))]);
    assert_eq!(code, Some(1), "{stderr}");
    let unset = "unset V2_LANG_PY";
    let note = format!(".venv' (v2.toml) isn't used: to use it, {unset}; or if 'venvonly' isn't misspelled, install it for the Python V2 uses");
    assert!(stderr.contains("ImportError: No module named 'venvonly'") && stderr.contains("hint: V2_LANG_PY is set, so [python] venv '") && stderr.contains(&note), "{stderr}");
}

#[test]
fn a_venv_made_with_another_python_is_broken_and_doctor_says_venv() {
    // Round 19 (L0, L9): a venv whose pyvenv.cfg names another Python than its python now runs
    // (an unversioned python3 an upgrade repointed) is LangNotFoundError, exit 3, and doctor's row
    // is broken, FROM venv, as it is for a venv that isn't there (INTERNALS 7.6, 19.2).
    let home = home_with(&[("v2.toml", "[python]\nvenv = \".nope\"\n")]);
    let stdout = ok(run_in_home(&home.0, &["doctor"], &[])).0;
    let py = &doctor_rows(&stdout)["py"];
    assert_eq!((py[0].as_str(), py[3].as_str()), ("broken", "venv"), "{stdout}");
    needs!("py");
    let python = block_python();
    let made = Command::new(&python).args(["-m", "venv", "--without-pip"]).arg(home.0.join(".venv")).output().expect("run python -m venv");
    assert!(made.status.success(), "python -m venv: {}", String::from_utf8_lossy(&made.stderr));
    // Python 3.1 made it, says its pyvenv.cfg.
    let cfg = home.0.join(".venv").join("pyvenv.cfg");
    let text = std::fs::read_to_string(&cfg).unwrap();
    let older: String = text
        .lines()
        .map(|l| match l.split_once('=') {
            Some((key, _)) if key.trim().starts_with("version") => format!("{} = 3.1.0\n", key.trim()),
            _ => format!("{l}\n"),
        })
        .collect();
    assert!(older.contains("version = 3.1.0"), "{text}");
    std::fs::write(&cfg, older).unwrap();
    std::fs::write(home.0.join("v2.toml"), "[python]\nvenv = \".venv\"\n").unwrap();
    std::fs::write(home.0.join("m.v2"), "print(@py { 1 + 1 })\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["m.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(3), ""), "{stderr}");
    assert!(stderr.contains("LangNotFoundError: [python] venv '") && stderr.contains("' was made with Python 3.1 (its pyvenv.cfg says so), but its python now runs 3."), "{stderr}");
    assert!(stderr.contains(" (was Python upgraded?): make the venv again, ") && stderr.contains(" -m venv --clear "), "{stderr}");
    let (_, stdout, _) = run_in_home(&home.0, &["doctor"], &[]);
    let py = &doctor_rows(&stdout)["py"];
    assert_eq!((py[0].as_str(), py[3].as_str()), ("broken", "venv"), "{stdout}");
    assert!(stdout.contains("py: [python] venv '") && stdout.contains("' was made with Python 3.1 (its pyvenv.cfg says so)"), "{stdout}");
}

#[test]
fn an_activated_venv_whose_python_is_gone_is_named_by_doctor_and_the_hint() {
    // Round 19 (L4): VIRTUAL_ENV names a venv whose python links to an uninstalled Python (or is
    // missing), which the PATH search can't see: doctor's notes say so, and an ImportError's hint
    // says it instead of pip for the Python found on PATH (INTERNALS 13.5, 19.2).
    let home = TempHome::new();
    let venv = home.0.join("proj").join(".venv");
    std::fs::create_dir_all(venv.join("bin")).unwrap();
    std::fs::write(venv.join("pyvenv.cfg"), "home = /nonexistent\n").unwrap();
    std::os::unix::fs::symlink("/nonexistent/python3.99", venv.join("bin").join("python3")).unwrap();
    let env = [("VIRTUAL_ENV", venv.as_os_str())];
    let what = "has a python that links to /nonexistent/python3.99, which isn't there (was Python upgraded?)";
    let problem = format!("the activated venv {} (VIRTUAL_ENV) {what}, so V2 can't use it: make the venv again, ", venv.display());
    let stdout = ok(run_in_home(&home.0, &["doctor"], &env)).0;
    assert!(stdout.contains(&format!("\n  py: {problem}")), "{stdout}");
    needs!("py");
    std::fs::write(home.0.join("proj").join("m.v2"), "import py.nosuch_r19_pkg as p\nprint(p.x)\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["proj/m.v2"], &env);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains(&format!("hint: {problem}")), "{stderr}");
    assert!(!stderr.contains("pip") && !stderr.contains("which V2 isn't using"), "{stderr}");
}

#[test]
fn an_activated_venv_gets_its_own_install_line_until_its_python_stops_running() {
    // Round 19 review (P1, P2; INTERNALS 7.6, 7.7, 13.5): an activated venv (VIRTUAL_ENV, its
    // bin first on PATH) is the Python V2 uses, so a missing package gets that venv's own install
    // line. Once its python no longer runs, the search finds another Python, and doctor and the hint
    // say what is wrong with the venv, though the first run cached its python as usable.
    needs!("py");
    let python = block_python();
    let home = TempHome::new();
    let proj = home.0.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let venv = proj.join(".venv");
    let made = Command::new(&python).args(["-m", "venv", "--without-pip"]).arg(&venv).output().expect("run python -m venv");
    assert!(made.status.success(), "python -m venv: {}", String::from_utf8_lossy(&made.stderr));
    let bin = venv.join("bin");
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()))).unwrap();
    let env = [("VIRTUAL_ENV", venv.as_os_str()), ("PATH", path.as_os_str())];
    std::fs::write(proj.join("m.v2"), "import py.nosuch_r19_pkg as p\nprint(p.x)\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["proj/m.v2"], &env);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("hint: if 'nosuch_r19_pkg' isn't misspelled, install it for the Python V2 uses") && stderr.contains(&bin.display().to_string()), "{stderr}");
    assert!(!stderr.contains("which V2 isn't using"), "{stderr}");
    // Its python stops running: a program that fails in its place (the links to the system's Python
    // are removed first, never written through).
    for name in ["python3", "python"] {
        let p = bin.join(name);
        let _ = std::fs::remove_file(&p);
        std::fs::write(&p, "#!/bin/sh\necho \"No Python at '/nonexistent_r19/python3'\" >&2\nexit 103\n").unwrap();
        executable(&p);
    }
    // That program's own words follow.
    let problem = format!("the activated venv {} (VIRTUAL_ENV) has a python that doesn't run (", venv.display());
    let (code, _, stderr) = run_in_home(&home.0, &["proj/m.v2"], &env);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains(&format!("hint: {problem}")) && stderr.contains("nonexistent_r19") && stderr.contains("so V2 can't use it: "), "{stderr}");
    assert!(stderr.contains("so V2 can't use it: make the venv again, "), "{stderr}");
    assert!(!stderr.contains("pip") && !stderr.contains("which V2 isn't using"), "{stderr}");
    let stdout = ok(run_in_home(&home.0, &["doctor"], &env)).0;
    assert!(stdout.contains(&format!("\n  py: {problem}")), "{stdout}");
}

#[test]
fn a_package_imported_by_its_pip_name_gets_the_module_it_provides() {
    // Round 21 (L0, L9): a distribution the venv has, asked for by its pip name (normalized:
    // pyzzyaml for PyZzYAML, zz_opencv_python, or quoted with -), names its module before any
    // install line, as pip would only say it is installed; a my-helper.py of yours gets the rename.
    // Fake distributions like PyYAML's (top_level.txt) and opencv-python's (a RECORD only), and
    // each hint works when followed (INTERNALS 13.5). Review of round 21: like protobuf's, a
    // namespace package is named by its package (google.protobuf, never google); like
    // llama-cpp-python's, folders of data (bin, include, lib) are no modules; like
    // python-multipart's, the module closest to the distribution's name comes first; one with no
    // module gets no such hint; and py.myhelper is never offered my-helper.py. Second review: a
    // pip install -e of a flat layout (its RECORD lists only the .pth and setuptools' finder,
    // which resolves the module from the project), of a src layout (a .pth naming the folder) and
    // setup.py develop (an egg-info with SOURCES.txt, no RECORD) are named by their top_level.txt;
    // a namespace folder it names but has no file in (google-auth's scripts) is none, and an
    // editable install's own finder module is never named.
    needs!("py");
    let python = block_python();
    let home = TempHome::new();
    let venv = home.0.join(".venv");
    let made = Command::new(&python).args(["-m", "venv", "--without-pip"]).arg(&venv).output().expect("run python -m venv");
    assert!(made.status.success(), "python -m venv: {}", String::from_utf8_lossy(&made.stderr));
    let site = find_dir(&venv, "site-packages").expect("the venv's site-packages");
    write_files(&site, &[
        ("PyZzYAML-6.0.dist-info/METADATA", "Metadata-Version: 2.1\nName: PyZzYAML\nVersion: 6.0\n"),
        ("PyZzYAML-6.0.dist-info/top_level.txt", "_zzyaml\nzzyaml\n"),
        ("zzyaml/__init__.py", "x = \"zzyaml here\"\n"),
        ("zz_opencv_python-5.0.dist-info/METADATA", "Metadata-Version: 2.1\nName: zz-opencv-python\nVersion: 5.0\n"),
        ("zz_opencv_python-5.0.dist-info/RECORD", "zzcv2/__init__.py,,\nzz_opencv_python-5.0.dist-info/METADATA,,\nzz_opencv_python-5.0.dist-info/RECORD,,\n"),
        ("zzcv2/__init__.py", "y = 2\n"),
        ("zzprotobuf-4.0.dist-info/METADATA", "Metadata-Version: 2.1\nName: zzprotobuf\nVersion: 4.0\n"),
        ("zzprotobuf-4.0.dist-info/top_level.txt", "zzgoogle\nzzscripts\n"),
        ("zzscripts/notes.txt", ""),
        ("zzprotobuf-4.0.dist-info/RECORD", "zzgoogle/zzproto/__init__.py,,\nzzgoogle/zzproto/wire.py,,\nzzgoogle/_zzupb/_message.abi3.so,,\nzzprotobuf-4.0.dist-info/RECORD,,\n"),
        ("zzgoogle/zzproto/__init__.py", "z = 4\n"),
        ("zz_llama_python-0.3.dist-info/METADATA", "Metadata-Version: 2.1\nName: zz-llama-python\nVersion: 0.3\n"),
        ("zz_llama_python-0.3.dist-info/RECORD", "bin/zz-llama-cli,,\ninclude/zzllama.h,,\nlib/libzzllama.so,,\nzz_llama/__init__.py,,\nzz_llama/lib/libzzllama.so,,\nzz_llama_python-0.3.dist-info/RECORD,,\n"),
        ("zz_llama/__init__.py", "w = 5\n"),
        ("zz_python_multipart-0.0.20.dist-info/METADATA", "Metadata-Version: 2.1\nName: zz-python-multipart\nVersion: 0.0.20\n"),
        ("zz_python_multipart-0.0.20.dist-info/RECORD", "multizz/__init__.py,,\nzz_python_multipart/__init__.py,,\nzz_python_multipart-0.0.20.dist-info/RECORD,,\n"),
        ("zz_python_multipart/__init__.py", "v = 6\n"),
        ("zz_data_only-1.0.dist-info/METADATA", "Metadata-Version: 2.1\nName: zz-data-only\nVersion: 1.0\n"),
        ("zz_data_only-1.0.dist-info/RECORD", "share/zzdata/a.txt,,\nbin/zzdata,,\nzz_data_only-1.0.dist-info/RECORD,,\n"),
        // Python 3.12 and later list only the files of a RECORD that are there.
        ("multizz/__init__.py", ""),
        ("zzgoogle/zzproto/wire.py", ""),
        ("zzgoogle/_zzupb/_message.abi3.so", ""),
        ("bin/zz-llama-cli", ""),
        ("include/zzllama.h", ""),
        ("lib/libzzllama.so", ""),
        ("zz_llama/lib/libzzllama.so", ""),
        ("share/zzdata/a.txt", ""),
        ("bin/zzdata", ""),
    ]);
    let src = |dir: &str| home.0.join("editsrc").join(dir);
    let egg = src("eggproj");
    for (path, text) in [
        (src("flat").join("zzedithelper.py"), "e = 7\n"),
        (src("srcl").join("zzother_pkg").join("__init__.py"), "o = 8\n"),
        (egg.join("zz_egg.egg-info").join("PKG-INFO"), "Metadata-Version: 2.1\nName: zz-egg\nVersion: 1.0\n"),
        (egg.join("zz_egg.egg-info").join("top_level.txt"), "zzeggmod\n"),
        (egg.join("zz_egg.egg-info").join("SOURCES.txt"), "setup.py\nzzeggmod/__init__.py\ntests/__init__.py\nzz_egg.egg-info/PKG-INFO\n"),
        (egg.join("setup.py"), ""),
        (egg.join("zzeggmod").join("__init__.py"), "g = 9\n"),
        (egg.join("tests").join("__init__.py"), ""),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let finder = format!(
        "import sys\nfrom importlib.util import spec_from_file_location\n\nMAPPING = {{\"zzedithelper\": {:?}}}\n\n\nclass _EditableFinder:\n    @classmethod\n    \
         def find_spec(cls, fullname, path=None, target=None):\n        if fullname in MAPPING:\n            return spec_from_file_location(fullname, MAPPING[fullname])\n        \
         return None\n\n\ndef install():\n    if _EditableFinder not in sys.meta_path:\n        sys.meta_path.append(_EditableFinder)\n",
        src("flat").join("zzedithelper.py").display().to_string()
    );
    for (rel, text) in [
        ("__editable___zz_edit_helper_0_1_finder.py", finder),
        ("__editable__.zz_edit_helper-0.1.pth", "import __editable___zz_edit_helper_0_1_finder; __editable___zz_edit_helper_0_1_finder.install()\n".into()),
        ("zz_edit_helper-0.1.dist-info/METADATA", "Metadata-Version: 2.1\nName: zz-edit-helper\nVersion: 0.1\n".into()),
        ("zz_edit_helper-0.1.dist-info/top_level.txt", "zzedithelper\n".into()),
        ("zz_edit_helper-0.1.dist-info/RECORD", "__editable__.zz_edit_helper-0.1.pth,,\n__editable___zz_edit_helper_0_1_finder.py,,\nzz_edit_helper-0.1.dist-info/RECORD,,\n".into()),
        ("__editable__.zz_other_dist-0.1.pth", format!("{}\n", src("srcl").display())),
        ("zz_other_dist-0.1.dist-info/METADATA", "Metadata-Version: 2.1\nName: zz-other-dist\nVersion: 0.1\n".into()),
        ("zz_other_dist-0.1.dist-info/top_level.txt", "zzother_pkg\n".into()),
        ("zz_other_dist-0.1.dist-info/RECORD", "__editable__.zz_other_dist-0.1.pth,,\nzz_other_dist-0.1.dist-info/RECORD,,\n".into()),
        ("easy-install.pth", format!("{}\n", egg.display())),
        ("__editable__.zz_edit_bare-0.1.pth", "# its finder would be imported here\n".into()),
        ("__editable___zz_edit_bare_0_1_finder.py", "".into()),
        ("zz_edit_bare-0.1.dist-info/METADATA", "Metadata-Version: 2.1\nName: zz-edit-bare\nVersion: 0.1\n".into()),
        ("zz_edit_bare-0.1.dist-info/RECORD", "__editable__.zz_edit_bare-0.1.pth,,\n__editable___zz_edit_bare_0_1_finder.py,,\nzz_edit_bare-0.1.dist-info/RECORD,,\n".into()),
    ] {
        std::fs::create_dir_all(site.join(rel).parent().unwrap()).unwrap();
        std::fs::write(site.join(rel), text).unwrap();
    }
    std::fs::write(home.0.join("v2.toml"), "[python]\nvenv = \".venv\"\n").unwrap();
    std::fs::write(home.0.join("my-helper.py"), "def f():\n    return \"helper\"\n").unwrap();
    let imports = ["py.pyzzyaml as m", "py.PyZzYAML as m", "py.\"zz-opencv-python\" as m", "py.zz_opencv_python as m", "{ f } from py.\"my-helper\"", "{ f } from py.my_helper",
        "py.zzprotobuf as m", "py.zz_llama_python as m", "py.\"zz-python-multipart\" as m",
        "py.zz_edit_helper as m", "py.zz_other_dist as m", "py.zz_egg as m", "py.zz_data_only as m", "py.zz_edit_bare as m", "{ f } from py.myhelper"];
    let tries: String = imports.iter().map(|i| format!("try {{\n    import {i}\n}} catch e {{\n    print(e.message, \"|\", e.hint)\n}}\n")).collect();
    std::fs::write(home.0.join("m.v2"), tries).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["m.v2"], &[]);
    let yaml = "PyZzYAML is installed, and its module is named zzyaml: import py.zzyaml as zzyaml";
    let cv = "zz-opencv-python is installed, and its module is named zzcv2: import py.zzcv2 as zzcv2";
    let rename = "Python module names use _: rename my-helper.py to my_helper.py and import py.my_helper";
    let want = [
        format!("No module named 'pyzzyaml' | {yaml}"),
        format!("No module named 'PyZzYAML' | {yaml}"),
        format!("'zz-opencv-python' is not a valid Python module name | {cv}"),
        format!("No module named 'zz_opencv_python' | {cv}"),
        format!("'my-helper' is not a valid Python module name | {rename}"),
        format!("No module named 'my_helper' | {rename}"),
        "No module named 'zzprotobuf' | zzprotobuf is installed, and its module is named zzgoogle.zzproto: import py.zzgoogle.zzproto as zzproto".into(),
        "No module named 'zz_llama_python' | zz-llama-python is installed, and its module is named zz_llama: import py.zz_llama as zz_llama".into(),
        "'zz-python-multipart' is not a valid Python module name | zz-python-multipart is installed, and its modules are named zz_python_multipart and multizz: import py.zz_python_multipart as zz_python_multipart".into(),
        "No module named 'zz_edit_helper' | zz-edit-helper is installed, and its module is named zzedithelper: import py.zzedithelper as zzedithelper".into(),
        "No module named 'zz_other_dist' | zz-other-dist is installed, and its module is named zzother_pkg: import py.zzother_pkg as zzother_pkg".into(),
        "No module named 'zz_egg' | zz-egg is installed, and its module is named zzeggmod: import py.zzeggmod as zzeggmod".into(),
    ];
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!((code, &lines[..lines.len().min(want.len())]), (Some(0), &want.iter().map(String::as_str).collect::<Vec<_>>()[..]), "{stderr}");
    // No module to name, and no my-helper.py offered for py.myhelper: the install line.
    let rest = &lines[want.len()..];
    assert_eq!(rest.len(), 3, "{stdout}");
    for (line, name) in rest.iter().zip(["zz_data_only", "zz_edit_bare", "myhelper"]) {
        assert!(line.starts_with(&format!("No module named '{name}' | if '{name}' isn't misspelled, install it for the Python V2 uses")) && !line.contains("is installed"), "{line}");
    }
    // A block's own import, in its words.
    std::fs::write(home.0.join("b.v2"), "try { @py { import pyzzyaml } } catch e { print(e.hint) }\ntry { @py { import my_helper } } catch e { print(e.hint) }\n").unwrap();
    let hints = ok(run_in_home(&home.0, &["b.v2"], &[])).0;
    assert_eq!(hints, "PyZzYAML is installed, and its module is named zzyaml: import zzyaml\nPython module names use _: rename my-helper.py to my_helper.py and import my_helper\n");
    // Uncaught: the hint, and no install line.
    std::fs::write(home.0.join("m.v2"), "import py.pyzzyaml as m\nprint(m.x)\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["m.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("ImportError: No module named 'pyzzyaml'") && stderr.contains(&format!("\n  hint: {yaml}\n")) && !stderr.contains("pip"), "{stderr}");
    // Followed.
    std::fs::rename(home.0.join("my-helper.py"), home.0.join("my_helper.py")).unwrap();
    let follow = "import py.zzyaml as zzyaml\nimport py.zzcv2 as zzcv2\nimport { f } from py.my_helper\nimport py.zzgoogle.zzproto as zzproto\n\
        import py.zz_llama as zz_llama\nimport py.zz_python_multipart as zz_python_multipart\n\
        import py.zzedithelper as zzedithelper\nimport py.zzother_pkg as zzother_pkg\nimport py.zzeggmod as zzeggmod\n\
        print(zzyaml.x, zzcv2.y, f(), zzproto.z, zz_llama.w, zz_python_multipart.v, zzedithelper.e, zzother_pkg.o, zzeggmod.g)\n";
    std::fs::write(home.0.join("m.v2"), follow).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["m.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "zzyaml here 2 helper 4 5 6 7 8 9\n"), "{stderr}");
}

#[test]
fn startup_timeout_from_v2_toml_reaches_the_worker() {
    // DOCS 14, INTERNALS 8.4: a configured command that never says hello is stopped after the
    // project's startup_timeout, and the engine stays down for the rest of the run.
    needs!("py");
    let python = block_python();
    let slow = "import sys, time\nif sys.argv[1:] == [\"--version\"]:\n    print(\"Python %d.%d.%d\" % sys.version_info[:3])\n    sys.exit(0)\ntime.sleep(60)\n";
    let toml = format!("[lang.py]\nprogram = ['{python}', 'slow.py']\nstartup_timeout = 1\n");
    let main = "let t0 = time()\ntry {\n    @py { 1 }\n} catch e {\n    print(e.type, time() - t0 < 10)\n    print(e.message)\n}\ntry {\n    @py { 1 }\n} catch e {\n    print(e.type, e.message)\n}\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("slow.py", slow), ("v2.toml", &toml), ("main.v2", main)], &["main.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.first(), Some(&"TimeoutError true"), "{stdout}");
    assert!(lines[1].starts_with("language 'py' did not start within 1 s"), "{stdout}");
    assert!(lines[2].starts_with("LangCrashError language 'py' is not running (stopped earlier: did not start within 1 s)"), "{stdout}");
}

/// Kills, by pid, the processes a test left running on purpose, however the test ends.
struct Reap(Vec<u32>);

impl Drop for Reap {
    fn drop(&mut self) {
        for &pid in &self.0 {
            // SAFETY: a signal to a process this test started.
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

#[test]
fn children_of_blocks_end_with_the_run_unless_they_left() {
    // DOCS 16: what Python and JavaScript code started is stopped when V2 exits; one that detached
    // itself lives on.
    needs!("py", "js");
    let src = r#"@py {
    import subprocess, sys
    quiet = dict(stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    sleep = [sys.executable, "-c", "import time; time.sleep(60)"]
    plain = subprocess.Popen(sleep, **quiet)
    left = subprocess.Popen(sleep, **quiet, start_new_session=True).pid
    open("py.pids", "w").write(str(plain.pid) + " " + str(left))
}
@js {
    const { spawn } = require("child_process")
    const sleep = ["-e", "setTimeout(() => {}, 60000)"]
    const plain = spawn(process.execPath, sleep, { stdio: "ignore" })
    const left = spawn(process.execPath, sleep, { stdio: "ignore", detached: true })
    plain.unref()
    left.unref()
    require("fs").writeFileSync("js.pids", plain.pid + " " + left.pid)
}
"#;
    let (code, _stdout, stderr, home) = run_with_files(&[("kids.v2", src)], &["kids.v2"]);
    let pids = |f: &str| -> Vec<u32> {
        std::fs::read_to_string(home.0.join(f)).unwrap_or_default().split_whitespace().map(|p| p.parse().unwrap()).collect()
    };
    let (py, js) = (pids("py.pids"), pids("js.pids"));
    let _reap = Reap(py.iter().chain(&js).copied().collect());
    assert_eq!((code, py.len(), js.len()), (Some(0), 2, 2), "{stderr}");
    for pid in [py[0], js[0]] {
        assert!(wait_until(3, || !running(pid)), "the child {pid} outlived the run");
    }
    assert!(running(py[1]), "the Python child that left V2 ended with it");
    assert!(running(js[1]), "a detached Node child lives on");
}

// ---------------------------------------------------------------------------------------------
// The docs' examples (ROADMAP release gate)

/// The ```v2 examples of a Markdown file, each keyed by its last numbered heading and its place
/// under it (`3.6-1`), or `prefix-N` when a prefix is given.
fn doc_examples(text: &str, prefix: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut section = "0".to_string();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut fence: Option<Vec<&str>> = None;
    for line in text.lines() {
        if fence.is_some() {
            if line.starts_with("```") {
                let body = fence.take().unwrap_or_default();
                let n = counts.entry(section.clone()).or_insert(0);
                *n += 1;
                let key = if prefix.is_empty() { format!("{section}-{n}") } else { format!("{prefix}-{n}") };
                out.push((key, body.join("\n") + "\n"));
            } else if let Some(body) = fence.as_mut() {
                body.push(line);
            }
            continue;
        }
        if let Some(h) = line.strip_prefix("### ").or_else(|| line.strip_prefix("## ")) {
            let num: String = h.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
            let num = num.trim_end_matches('.');
            if num.starts_with(|c: char| c.is_ascii_digit()) {
                section = num.to_string();
            }
        }
        if line.starts_with("```v2") {
            fence = Some(Vec::new());
        }
    }
    out
}

const EXAMPLE_TAGS: [&str; 9] = ["py", "js", "ts", "c", "cpp", "rust", "zig", "go", "lua"];

/// Whether this machine has every language that `code`, a program of the docs or of `examples/`, uses.
fn runs_here(name: &str, code: &str, available: &HashMap<String, bool>) -> Result<bool, String> {
    // `@c` (not `@cpp`): a tag is followed by a space, a `{`, a `(` or a `.`.
    let tagged = |t: &str| code.match_indices(&format!("@{t}")).any(|(i, m)| code[i + m.len()..].starts_with([' ', '{', '(', '.']));
    let Some(t) = EXAMPLE_TAGS.into_iter().find(|t| !available[*t] && (tagged(t) || code.contains(&format!(" {t}.")))) else { return Ok(true) };
    if std::env::var("V2_TEST_REQUIRE").unwrap_or_default().split(',').any(|r| r.trim() == t) {
        return Err(format!("{name}: language {t} not available, and V2_TEST_REQUIRE requires it"));
    }
    let _ = writeln!(std::io::stderr(), "SKIP example {name} (language {t} not available)");
    Ok(false)
}

/// Every program in `examples/` is listed in the README there and ends with runs of it: `// $ v2 NAME.v2 ARGS`, then what that
/// prints, in comments. Each run prints just that (blanks at a line's end aside), or the program's that `v2 build` makes.
fn examples_do_what_they_show(built: bool) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    let index = std::fs::read_to_string(dir.join("README.md")).unwrap();
    let available = engine_availability(&EXAMPLE_TAGS.map(String::from)).unwrap_or_else(|e| panic!("{e}"));
    let mut failures = Vec::new();
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".v2") else { continue };
        assert!(index.contains(&format!("({name})")), "examples/README.md doesn't list {name}");
        let code = std::fs::read_to_string(entry.path()).unwrap();
        match runs_here(&name, &code, &available) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                failures.push(e);
                continue;
            }
        }
        let home = TempHome::new();
        std::fs::write(home.0.join(&name), &code).unwrap();
        std::fs::create_dir(home.0.join("data")).unwrap();
        for file in std::fs::read_dir(dir.join("data")).unwrap().flatten() {
            std::fs::copy(file.path(), home.0.join("data").join(file.file_name())).unwrap();
        }
        if built {
            let (code, _, err) = finish(v2_command(&home.0).args(["build", &name]).current_dir(&home.0));
            assert_eq!(code, Some(0), "{name}: {err}");
        }
        let (_, runs) = code.split_once("\n// $ ").unwrap_or_else(|| panic!("examples/{name} shows no run of itself at its end"));
        for run in runs.split("\n// $ ") {
            let mut lines = run.lines();
            let args: Vec<&str> = lines.next().unwrap().split(' ').collect();
            assert_eq!(args[..2], ["v2", &name]);
            let want: Vec<&str> = lines.map(|l| l.strip_prefix("// ").unwrap_or("")).collect();
            let mut cmd = if built { program_command(&home.0.join(stem), &home.0) } else { v2_command(&home.0) };
            let (code, out, err) = finish(cmd.args(&args[if built { 2 } else { 1 }..]).current_dir(&home.0));
            if code != Some(0) || !out.lines().map(str::trim_end).eq(want.iter().copied()) {
                failures.push(format!("{}: exit {code:?}\n--- want\n{}\n--- got\n{out}--- stderr\n{err}", args.join(" "), want.join("\n")));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn examples_print_what_they_show() {
    examples_do_what_they_show(false);
}

#[test]
fn built_examples_print_what_they_show() {
    examples_do_what_they_show(true);
}

#[test]
fn docs_examples_run_as_documented() {
    // ROADMAP release gate: every runnable example of DOCS.md, README.md and llms.txt runs and
    // prints what tests/docs/<key>.out says, written from the docs; tests/docs/skip.txt says why
    // the others don't. An example in neither, or a file there naming no example, fails, so they
    // can't drift.
    // Next to `<key>.out`: `.in` (its stdin), `.args` (one per line), `.before` (V2 code put
    // before the example), `.uses` (`file key`: another example written as that file), and
    // fixtures/<key>/ (files copied next to it).
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let dir = root.join("tests").join("docs");
    let mut examples = doc_examples(&std::fs::read_to_string(root.join("DOCS.md")).unwrap(), "");
    examples.extend(doc_examples(&std::fs::read_to_string(root.join("README.md")).unwrap(), "readme"));
    examples.extend(doc_examples(&std::fs::read_to_string(root.join("llms.txt")).unwrap(), "llms"));
    let code_of: HashMap<&str, &str> = examples.iter().map(|(k, c)| (k.as_str(), c.as_str())).collect();
    let skip_text = std::fs::read_to_string(dir.join("skip.txt")).unwrap();
    let skips: Vec<&str> = skip_text.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_whitespace().next()).collect();
    let available = engine_availability(&EXAMPLE_TAGS.map(String::from)).unwrap_or_else(|e| panic!("{e}"));
    let read = |name: String| std::fs::read_to_string(dir.join(name)).ok();
    let mut failures = Vec::new();
    let mut ran = 0;
    for (key, code) in &examples {
        if skips.contains(&key.as_str()) {
            continue;
        }
        let Some(want) = read(format!("{key}.out")) else {
            failures.push(format!("{key}: no tests/docs/{key}.out (write it from the docs) and not in skip.txt"));
            continue;
        };
        match runs_here(key, code, &available) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                failures.push(e);
                continue;
            }
        }
        let home = TempHome::new();
        std::fs::write(home.0.join("main.v2"), read(format!("{key}.before")).unwrap_or_default() + code).unwrap();
        for line in read(format!("{key}.uses")).unwrap_or_default().lines() {
            let (file, other) = line.split_once(' ').expect("`file key` lines");
            std::fs::write(home.0.join(file), code_of[other.trim()]).unwrap();
        }
        for entry in std::fs::read_dir(dir.join("fixtures").join(key)).into_iter().flatten().flatten() {
            std::fs::copy(entry.path(), home.0.join(entry.file_name())).unwrap();
        }
        let args: Vec<String> = read(format!("{key}.args")).unwrap_or_default().lines().map(str::to_string).collect();
        let mut cmd = v2_command(&home.0);
        cmd.arg("main.v2").args(&args).current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let input = read(format!("{key}.in")).unwrap_or_default().into_bytes();
        let out = wait_with_timeout(cmd.spawn().expect("start v2"), input, Duration::from_secs(300)).unwrap();
        let (code, stdout, stderr) = (out.status.code(), String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        if code != Some(0) || stdout != want {
            failures.push(format!("{key}: exit {code:?}\n--- want\n{want}--- got\n{stdout}--- stderr\n{stderr}"));
        }
        ran += 1;
    }
    let names_an_example = |key: &str| code_of.contains_key(key);
    for key in &skips {
        if !names_an_example(key) {
            failures.push(format!("tests/docs/skip.txt names no example: {key}"));
        }
    }
    let suffixes = [".out", ".in", ".args", ".before", ".uses"];
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "skip.txt" || name == "fixtures" {
            continue;
        }
        if !suffixes.iter().find_map(|s| name.strip_suffix(s)).is_some_and(names_an_example) {
            failures.push(format!("tests/docs/{name} names no example"));
        }
    }
    for entry in std::fs::read_dir(dir.join("fixtures")).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !names_an_example(&name) {
            failures.push(format!("tests/docs/fixtures/{name} names no example"));
        }
    }
    assert!(failures.is_empty(), "{} of {ran} docs examples:\n{}", failures.len(), failures.join("\n"));
}

// ---------------------------------------------------------------------------------------------
// Paths, files and processes (round 17)

fn run_capped(home: &Path, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    // A regression would read /dev/zero or `yes` until the memory runs out: 2 GiB ends it sooner.
    finish(with_limit(v2_command(home).args(args).envs(env.iter().copied()).current_dir(home), libc::RLIMIT_AS, 2 << 30))
}

#[test]
fn imports_of_pipes_devices_and_broken_links_are_import_errors() {
    // 6.4 step 1: an imported path that is a pipe or a device (a FIFO, a link to /dev/zero) is
    // refused as the entry FILE is (19.1), in a run and in `v2 check`, instead of a read that
    // never ends; a link that can't be followed says why; a name that isn't there is still
    // "cannot find".
    use std::os::unix::ffi::OsStringExt;
    let home = TempHome::new();
    let fifo = std::ffi::CString::new(home.0.join("fifo.v2").into_os_string().into_vec()).unwrap();
    // SAFETY: a NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "mkfifo");
    std::os::unix::fs::symlink("/dev/zero", home.0.join("zero.v2")).unwrap();
    std::os::unix::fs::symlink("loop.v2", home.0.join("loop.v2")).unwrap();
    std::os::unix::fs::symlink("gone.v2", home.0.join("dangling.v2")).unwrap();
    let names = ["fifo", "zero", "loop", "dangling", "nope"];
    let main: String = names.iter().map(|n| format!("try {{ import \"./{n}.v2\" as m }} catch e {{ print(e.type + \": \" + e.message + \" | \" + str(e.hint)) }}\n")).collect();
    std::fs::write(home.0.join("main.v2"), main).unwrap();
    std::fs::write(home.0.join("uncaught.v2"), "import \"./zero.v2\" as z\n").unwrap();
    // A link that leads nowhere or in a loop gets what fixes it, as one on the way does; where a
    // link to nothing points is absolute (the second review of round 19).
    let real = std::fs::canonicalize(&home.0).unwrap().to_string_lossy().into_owned();
    let gone = format!("{real}/gone.v2");
    let want = [
        ("ImportError: cannot import './fifo.v2': it is a pipe or a device, not a file".to_string(), None),
        ("ImportError: cannot import './zero.v2': it is a pipe or a device, not a file".to_string(), None),
        ("ImportError: cannot import './loop.v2': it is a link in a loop".to_string(), Some("remove the link (rm loop.v2), or point it somewhere else".to_string())),
        (format!("ImportError: cannot import './dangling.v2': it is a link to {gone}, which isn't there"), Some(format!("remove the link (rm dangling.v2), or make {gone}"))),
        ("ImportError: cannot find module './nope.v2' (looked for nope.v2)".to_string(), None),
    ];
    let (code, stdout, stderr) = run_capped(&home.0, &["main.v2"], &[]);
    let lines: Vec<String> = want.iter().map(|(m, h)| format!("{m} | {}", h.as_deref().unwrap_or("null"))).collect();
    assert_eq!((code, stdout), (Some(0), lines.join("\n") + "\n"), "{stderr}");
    let (code, stdout, stderr) = run_capped(&home.0, &["check", "main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 1 file, 5 errors\n"), "{stderr}");
    for (i, (w, hint)) in want.iter().enumerate() {
        assert!(stderr.contains(&format!("main.v2:{}:7: {w}\n", i + 1)), "{w}: {stderr}");
        if let Some(hint) = hint {
            assert!(stderr.contains(&format!("hint: {hint}\n")), "{hint}: {stderr}");
        }
    }
    let (code, _, stderr) = run_capped(&home.0, &["uncaught.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.starts_with("uncaught.v2:1:1: ImportError: cannot import './zero.v2': it is a pipe or a device, not a file\n"), "{stderr}");
}

#[test]
fn an_import_of_standard_input_from_a_pipe_is_a_pipe() {
    // 6.4 step 1 (round 17 review): /dev/stdin from a pipe is a link canonicalize can't follow
    // (Linux's /proc/self/fd/0 names "pipe:[N]"), yet the pipe is there: it is refused as a pipe,
    // not called a link to a file that isn't there.
    let home = TempHome::new();
    let mut names = vec!["/dev/stdin"];
    names.push("/proc/self/fd/0");
    let main: String = names.iter().map(|n| format!("try {{ import \"{n}\" as m }} catch e {{ print(e.type + \": \" + e.message) }}\n")).collect();
    std::fs::write(home.0.join("main.v2"), main).unwrap();
    let mut cmd = v2_command(&home.0);
    cmd.arg("main.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let out = wait_with_timeout(cmd.spawn().expect("start v2"), b"hi\n".to_vec(), Duration::from_secs(30)).unwrap();
    let want: String = names.iter().map(|n| format!("ImportError: cannot import '{n}': it is a pipe or a device, not a file\n")).collect();
    assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), want), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn a_v2_toml_path_with_control_characters_is_shown_escaped() {
    // 2.1 (round 17 review): the v2.toml path in a config error, in an engine's "(set by …)" and
    // on doctor's `config file:` line shows control characters escaped, as a script's name does.
    let home = TempHome::new();
    let dir = home.0.join("p\u{1b}[2Jq");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("v2.toml"), "[pythn]\n").unwrap();
    std::fs::write(dir.join("m.v2"), "print(1)\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["p\u{1b}[2Jq/m.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(2), ""), "{stderr:?}");
    assert!(stderr.contains("p\\u{1b}[2Jq/v2.toml: config error: unknown section [pythn]"), "{stderr:?}");
    assert!(!stderr.contains('\u{1b}'), "{stderr:?}");
    std::fs::write(dir.join("v2.toml"), "[lang.py]\nprogram = [\"nosuch-v2-test\"]\n").unwrap();
    let stdout = ok(run_in_home(&dir, &["doctor"], &[])).0;
    let toml = std::fs::canonicalize(&dir).unwrap().join("v2.toml").display().to_string().replace('\u{1b}', "\\u{1b}");
    assert!(stdout.contains(&format!("py: language 'py' program 'nosuch-v2-test' not found (set by {toml})")), "{stdout:?}");
    assert!(stdout.contains(&format!("\nconfig file: {toml}\n")), "{stdout:?}");
    assert!(!stdout.contains('\u{1b}'), "{stdout:?}");
    // The same folder in a program's or a venv's path: the message, doctor's COMMAND column and
    // its notes (round 17's second review).
    let real = std::fs::canonicalize(&dir).unwrap().display().to_string().replace('\u{1b}', "\\u{1b}");
    for toml_text in ["[lang.py]\nprogram = [\"./nosuch-python\"]\n", "[python]\nvenv = \".venv\"\n"] {
        std::fs::write(dir.join("v2.toml"), toml_text).unwrap();
        let (code, _, stderr) = run_in_home(&home.0, &["p\u{1b}[2Jq/m.v2"], &[]);
        assert!(!stderr.contains('\u{1b}'), "{toml_text}: {code:?} {stderr:?}");
        let (_, stdout, stderr) = run_in_home(&dir, &["doctor"], &[]);
        assert!(!stdout.contains('\u{1b}') && !stderr.contains('\u{1b}'), "{toml_text}: {stdout:?} {stderr:?}");
        assert!(stdout.contains(&real), "{toml_text}: {stdout:?}");
    }
}

#[test]
fn an_absolute_import_of_a_data_file_hints_read_file_with_that_path() {
    // 6.4 (round 17's second review): the read_file hint for an absolute path is that path, not
    // script_dir() glued before it.
    let home = home_with(&[("data.csv", "a,b\n")]);
    let abs = home.0.join("data.csv").display().to_string();
    std::fs::write(home.0.join("t.v2"), format!("try {{ import \"{abs}\" as m }} catch e {{ print(e.message) }}\n")).unwrap();
    let stdout = ok(run_in_home(&home.0, &["t.v2"], &[])).0;
    assert!(stdout.trim_end().ends_with(&format!("import loads .v2 files; read a data file with read_file(\"{abs}\")")), "{stdout}");
}

#[test]
fn control_characters_in_file_names_are_shown_escaped() {
    // 2.1, 19.1: a file name holding an escape sequence or a line break shows them escaped in the
    // listing of a folder's .v2 files, a did-you-mean, a diagnostic's header, `at` frames and
    // check's summary, so an unpacked archive's names can't drive the terminal or split a line.
    let home = home_with(&[("a\u{1b}[2Jb.v2", ""), ("new\nline.v2", "")]);
    let (code, _, stderr) = run_in_home(&home.0, &["nosuch.v2"], &[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("\nthe .v2 files there: a\\u{1b}[2Jb.v2, new\\nline.v2\n"), "{stderr:?}");
    let (_, _, stderr) = run_in_home(&home.0, &["a\u{1b}[2Jc.v2"], &[]);
    assert!(stderr.starts_with("v2: cannot find 'a\\u{1b}[2Jc.v2' in ") && stderr.contains("\ndid you mean 'a\\u{1b}[2Jb.v2'?\n"), "{stderr:?}");
    let name = "z\u{1b}[2Jz.v2";
    std::fs::write(home.0.join(name), "func f() { throw \"boom\" }\nf()\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &[name], &[]);
    assert_eq!(code, Some(1), "{stderr:?}");
    assert!(stderr.starts_with("z\\u{1b}[2Jz.v2:1:12: Error: boom\n"), "{stderr:?}");
    assert!(stderr.contains("\n  at f (z\\u{1b}[2Jz.v2:1)\n  at z\\u{1b}[2Jz.v2:2\n"), "{stderr:?}");
    let bad = "y\u{1b}[2Jy.v2";
    std::fs::write(home.0.join(bad), "let = 1\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["check", bad], &[]);
    assert_eq!(code, Some(1), "{stderr:?}");
    assert!(stderr.starts_with("y\\u{1b}[2Jy.v2:1:5: SyntaxError: "), "{stderr:?}");
    assert!(stdout.starts_with("check y\\u{1b}[2Jy.v2: 1 file, 1 error"), "{stdout:?}");
    for text in [&stdout, &stderr] {
        assert!(!text.contains('\u{1b}'), "{text:?}");
    }
    // What `v2 build` made or couldn't, and the folder `v2 cache clean` empties.
    let out = home.0.join("z\u{1b}[2Jz");
    let build = || run_in_home(&home.0, &["build", name], &[]);
    assert_eq!(ok(build()).0, "built z\\u{1b}[2Jz (1 file)\n");
    std::fs::remove_file(&out).unwrap();
    std::fs::create_dir(&out).unwrap();
    let (code, _, stderr) = build();
    assert!(code == Some(1) && stderr.starts_with("v2: cannot write z\\u{1b}[2Jz: "), "{stderr:?}");
    let stdout = ok(run_in_home(&home.0, &["cache", "clean"], &[("HOME", out.as_os_str())])).0;
    assert!(stdout.starts_with("v2: cache clean: removed 0 entries from ") && stdout.ends_with("/z\\u{1b}[2Jz/.v2/cache\n"), "{stdout:?}");
}

#[test]
fn bidi_characters_in_file_names_are_shown_escaped() {
    // 2.1, 2.4, DOCS 3.9 (round 20): a bidi override in a file's name (`rapor\u{202e}v2.exe`, which
    // a terminal would show reversed) prints as \u{202e} in a diagnostic's header and source line,
    // the CLI's listing and did-you-mean, and e.file. Windows names can hold it too.
    let home = TempHome::new();
    let name = "rapor\u{202e}lmth.v2";
    std::fs::write(home.0.join(name), "import \"./m\u{2066}x.v2\" as m\nlet x = nope // \u{202e} note\n").unwrap();
    std::fs::write(home.0.join("m\u{2066}x.v2"), "try { throw \"boom\" } catch e { print(e.file) }\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &[name], &[]);
    assert_eq!((code, stdout.as_str()), (Some(1), "m\\u{2066}x.v2\n"), "{stderr:?}");
    assert!(stderr.starts_with("rapor\\u{202e}lmth.v2:2:9: NameError: 'nope' is not declared\n    let x = nope // \\u{202e} note\n            ^\n"), "{stderr:?}");
    let (code, _, listing) = run_in_home(&home.0, &["rapor\u{202e}lmtx.v2"], &[]);
    assert_eq!(code, Some(2), "{listing:?}");
    assert!(listing.contains("\ndid you mean 'rapor\\u{202e}lmth.v2'?\n"), "{listing:?}");
    for text in [&stdout, &stderr, &listing] {
        assert!(!text.contains(['\u{202e}', '\u{2066}']), "{text:?}");
    }
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_MAX_READ cap exists in debug builds only")]
fn read_file_and_exec_stop_past_what_a_str_holds() {
    // 5.10: past 1 GiB, the most text `*` makes (here the debug builds' V2_TEST_MAX_READ,
    // 1000 bytes), read_file and exec raise IOError instead of using up the memory, and exec
    // stops the program there; what fits is read whole. read_file's hint shows blocks that read
    // a piece (round 23; tests/host/builtins/read_hints.v2 runs them).
    let main = "let v2 = args()[0]\n\
                for f in [\"fits.txt\", \"big.txt\"] {\n\
                \x20   try { print(len(read_file(f)), len(read_file(f, binary: true))) } catch e { print(e.type + \": \" + e.message); print(e.hint) }\n\
                }\n\
                print(len(exec([v2, \"fits.v2\"]).stdout))\n\
                for f in [\"one_more.v2\", \"more.v2\", \"more_err.v2\"] {\n\
                \x20   try { exec([v2, f]) } catch e { print(e.type + \": \" + e.message.replace(v2, \"v2\")) }\n\
                }\n";
    let fits = "a".repeat(1000);
    let big = "a".repeat(1001);
    let files = [
        ("main.v2", main),
        ("fits.txt", fits.as_str()),
        ("big.txt", big.as_str()),
        ("fits.v2", "print(\"x\" * 999)\n"),
        ("one_more.v2", "print(\"x\" * 1000)\n"),
        ("more.v2", "for i in 0..100 { print(\"x\" * 99) }\n"),
        ("more_err.v2", "for i in 0..100 { print(\"x\" * 99, stderr: true) }\n"),
    ];
    let (code, stdout, stderr, home) = run_with_files_env(&files, &["main.v2", BIN], &[("V2_TEST_MAX_READ", "1000")]);
    assert_eq!(code, Some(0), "{stderr}");
    let exec = "IOError: exec: 'v2' wrote more than 1 GiB of output: send it to a file in the command, or read it in pieces in a block";
    let hint = r#"for its first MiB: @py(path) { open(path, "rb").read(1 << 20) }; for its last: @py(path) { f = open(path, "rb"); f.seek(-(1 << 20), 2); f.read() }"#;
    let want = format!("1000 1000\nIOError: cannot read 'big.txt': it holds more than 1 GiB, the most V2 reads at once: read it in pieces in a block\n{hint}\n1000\n{exec}\n{exec}\n{exec}\n");
    assert_eq!(stdout, want);
    // And a built program.
    ok(run_in_home(&home.0, &["build", "main.v2"], &[]));
    let built = finish(program_command(&home.0.join("main"), &home.0).arg(BIN).env("V2_TEST_MAX_READ", "1000").current_dir(&home.0));
    assert_eq!(ok(built).0, want);
    // Sources that never end: a device, and a program that writes until it is stopped.
    let src = "for f in [() => read_file(\"/dev/zero\"), () => read_file(\"/dev/zero\", binary: true), () => exec([\"yes\"])] {\n    try { f() } catch e { print(e.message + \" | \" + str(e.hint)) }\n}\n";
    let home = home_with(&[("endless.v2", src)]);
    let stdout = ok(run_capped(&home.0, &["endless.v2"], &[("V2_TEST_MAX_READ", "100000")])).0;
    // A device has no end to seek from: the first MiB's block only (the review of round 23).
    let device = r#"cannot read '/dev/zero': it holds more than 1 GiB, the most V2 reads at once: read it in pieces in a block | for its first MiB: @py(path) { open(path, "rb").read(1 << 20) }"#;
    assert_eq!(stdout, format!("{device}\n{device}\n{} | null\n", exec.trim_start_matches("IOError: ").replace("'v2'", "'yes'")));
}

/// Each read of what doesn't say its size has room for 64 KB: of a packet (a socket's, a pipe's in packet mode) what a read
/// has no room for is lost, and a file like /proc/self/pagemap takes only reads of whole records (5.10).
#[test]
fn a_read_has_room_for_a_whole_packet() {
    use std::os::fd::{FromRawFd, OwnedFd};
    let records = "try { read_file(\"/proc/self/pagemap\") } catch e { print(e.message) }\n";
    // What a block leaves doesn't make the reads after it smaller (9.9).
    let turns = "let a = @py { import sys; len(sys.stdin.read(4)) }\nlet b = @py { import sys; len(sys.stdin.read(10)) }\nprint(a, b, len(input()))\n";
    let home = home_with(&[("count.v2", "print(len(read_file(\"/dev/stdin\")))\n"), ("turns.v2", turns), ("records.v2", records)]);
    for file in ["count.v2", "turns.v2", "records.v2"] {
        ok(run_in_home(&home.0, &["build", file], &[]));
    }
    for built in [false, true] {
        let program = |name: &str| {
            let mut cmd = program_command(&if built { home.0.join(name) } else { PathBuf::from(BIN) }, &home.0);
            cmd.args((!built).then(|| format!("{name}.v2"))).current_dir(&home.0);
            cmd
        };
        // (Of the longest both have the first 64 KB.)
        let sizes = [(false, 64, 1), (false, 4000, 60), (true, 100, 1), (true, 30_000, 20), (true, 65_537, 2)];
        let counts = sizes.map(|(socket, size, count)| ("count", socket, vec![size; count], format!("{}\n", size.min(65_536) * count)));
        let after_blocks = needs("py").then(|| ("turns", true, vec![5, 30_000, 30_000], "4 10 59991\n".to_string()));
        for (name, socket, sizes, want) in counts.into_iter().chain(after_blocks) {
            let mut fds = [0; 2];
            // SAFETY: each writes two descriptors, owned from here on.
            let (theirs, ours) = unsafe {
                let made = if socket { libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC, 0, fds.as_mut_ptr()) } else { libc::pipe2(fds.as_mut_ptr(), libc::O_DIRECT | libc::O_CLOEXEC) };
                assert_eq!(made, 0, "{}", std::io::Error::last_os_error());
                (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))
            };
            let mut cmd = program(name);
            let child = cmd.stdin(theirs).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("start the program");
            drop(cmd); // (Its end of the pair.)
            let mut packets = std::fs::File::from(ours);
            for size in sizes {
                packets.write_all(&vec![b'x'; size]).unwrap();
            }
            drop(packets);
            let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "built: {built}, socket: {socket}");
        }
        let out = finish(program("records").env("V2_TEST_MAX_READ", "600000"));
        assert_eq!(ok(out).0, "cannot read '/proc/self/pagemap': it holds more than 1 GiB, the most V2 reads at once: read it in pieces in a block\n", "built: {built}");
    }
}

#[test]
fn an_uncaught_error_starts_on_a_line_of_its_own() {
    // 2.4: with stdout and stderr one pipe or file (`2>&1`), the report of an error after
    // print("x", end: "") starts on the next line; so it does after such a write to stderr. A
    // finished line gets no blank line, and with stdout apart nothing is added.
    let home = home_with(&[("open.v2", "print(\"9 stdout\", end: \"\")\nthrow \"10 uncaught\"\n"), ("err.v2", "print(\"w\", stderr: true, end: \"\")\nthrow \"e\"\n"), ("ended.v2", "print(\"line\")\nthrow \"e\"\n")]);
    let one_pipe = |name: &str| {
        let (mut reader, writer) = std::io::pipe().expect("a pipe");
        let mut cmd = v2_command(&home.0);
        cmd.arg(name).current_dir(&home.0).stdin(Stdio::null()).stdout(writer.try_clone().unwrap()).stderr(writer);
        let child = cmd.spawn().expect("start v2");
        drop(cmd);
        let mut text = String::new();
        reader.read_to_string(&mut text).unwrap();
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
        assert_eq!(out.status.code(), Some(1), "{text}");
        text
    };
    let one_file = |name: &str| {
        let path = home.0.join("both.txt");
        let file = std::fs::File::create(&path).unwrap();
        let mut cmd = v2_command(&home.0);
        cmd.arg(name).current_dir(&home.0).stdin(Stdio::null()).stdout(file.try_clone().unwrap()).stderr(file);
        let out = wait_with_timeout(cmd.spawn().expect("start v2"), Vec::new(), Duration::from_secs(DEFAULT_TIMEOUT_SECS)).unwrap();
        assert_eq!(out.status.code(), Some(1));
        std::fs::read_to_string(&path).unwrap()
    };
    let joiners: [&dyn Fn(&str) -> String; 2] = [&one_pipe, &one_file];
    for joined in joiners {
        let text = joined("open.v2");
        assert!(text.starts_with("9 stdout\nopen.v2:2:1: Error: 10 uncaught\n"), "{text:?}");
        let text = joined("err.v2");
        assert!(text.starts_with("w\nerr.v2:2:1: Error: e\n"), "{text:?}");
        let text = joined("ended.v2");
        assert!(text.starts_with("line\nended.v2:2:1: Error: e\n"), "{text:?}");
    }
    let (code, stdout, stderr) = run_in_home(&home.0, &["open.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(1), "9 stdout"));
    assert!(stderr.starts_with("open.v2:2:1: Error: 10 uncaught\n"), "{stderr:?}");
    let (_, _, stderr) = run_in_home(&home.0, &["err.v2"], &[]);
    assert!(stderr.starts_with("w\nerr.v2:2:1: Error: e\n"), "{stderr:?}");
    // A compiled block's unfinished line too (C's stdout buffer, 16.7; 9.8's review), and its
    // finished one gets no blank line. Needs a C compiler.
    let has_cc = std::env::var_os("PATH").is_some_and(|p| std::env::split_paths(&p).any(|d| d.join("cc").is_file()));
    if has_cc || std::env::var("V2_TEST_REQUIRE").is_ok_and(|r| r.split(',').any(|e| e == "c")) {
        for (name, said) in [("c_open.v2", "partial"), ("c_ended.v2", "line\\n")] {
            let src = format!("@c out {{\n    #include <stdio.h>\n    void say(void) {{ printf(\"{said}\"); }}\n    @export {{ say }}\n}}\nimport {{ say }} from out\nsay()\nthrow \"e\"\n");
            std::fs::write(home.0.join(name), src).unwrap();
        }
        for joined in joiners {
            let text = joined("c_open.v2");
            assert!(text.starts_with("partial\nc_open.v2:8:1: Error: e\n"), "{text:?}");
            let text = joined("c_ended.v2");
            assert!(text.starts_with("line\nc_ended.v2:8:1: Error: e\n"), "{text:?}");
        }
    }
}

#[test]
fn links_on_the_way_that_lead_nowhere_or_in_a_loop_say_so() {
    // DOCS 3.10, 6.4, 19.1, 5.10 (round 19): a folder on a path that is a link to nothing, or in a
    // loop, is named in a run, in v2 check, for FILE and in the file builtins, with what fixes it
    // (an import's hint too): not "cannot find module", "there is no folder", or a make_dir hint
    // that would fail. The link is named as written, in the command the shell needs.
    let home = TempHome::new();
    let d = &home.0;
    std::fs::create_dir_all(d.join("sub").join("gone")).unwrap();
    std::os::unix::fs::symlink(d.join("sub").join("gone"), d.join("sub").join("broken")).unwrap();
    std::fs::remove_dir(d.join("sub").join("gone")).unwrap();
    std::os::unix::fs::symlink(d.join("loop2"), d.join("loop1")).unwrap();
    std::os::unix::fs::symlink(d.join("loop1"), d.join("loop2")).unwrap();
    let main = "try { import \"./sub/broken/lib.v2\" as a } catch e { print(e.message + \" | \" + e.hint) }\n\
                try { import \"./loop1/lib.v2\" as b } catch e { print(e.message + \" | \" + e.hint) }\n\
                try { import \"./sub/broken/\" as c } catch e { print(e.message + \" | \" + e.hint) }\n\
                for p in [\"sub/broken/new.txt\", \"loop1/x.txt\"] {\n    try { write_file(p, \"x\") } catch e { print(e.message + \" | \" + e.hint) }\n}\n\
                try { make_dir(\"sub/broken\") } catch e { print(e.message + \" | \" + e.hint) }\n";
    std::fs::write(d.join("main.v2"), main).unwrap();
    let run = |args: &[&str]| run_in_home(d, args, &[]);
    let gone = d.join("sub").join("gone").display().to_string();
    let to_gone = format!("is a link to {gone}, which isn't there");
    let fix = format!("remove the link (rm sub/broken), or make {gone}");
    let in_loop = "'loop1' is a link in a loop | remove the link (rm loop1), or point it somewhere else";
    let want = [
        format!("cannot import './sub/broken/lib.v2': 'sub/broken' {to_gone} | {fix}"),
        format!("cannot import './loop1/lib.v2': {in_loop}"),
        format!("cannot import './sub/broken/': 'sub/broken' {to_gone} | {fix}"),
        format!("cannot write 'sub/broken/new.txt': 'sub/broken' {to_gone} | {fix}"),
        format!("cannot write 'loop1/x.txt': {in_loop}"),
        format!("cannot create 'sub/broken': it {to_gone} | {fix}"),
    ];
    let (code, stdout, stderr) = run(&["main.v2"]);
    assert_eq!((code, stdout), (Some(0), want.join("\n") + "\n"), "{stderr}");
    let (code, stdout, stderr) = run(&["check", "main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check main.v2: 1 file, 3 errors\n"), "{stderr}");
    for (line, w) in want[..3].iter().enumerate() {
        let (message, hint) = w.split_once(" | ").unwrap();
        assert!(stderr.contains(&format!("main.v2:{}:7: ImportError: {message}\n", line + 1)), "{stderr}");
        assert!(stderr.contains(&format!("\n  hint: {hint}\n")), "{stderr}");
    }
    let lines = [("sub/broken/main.v2", format!("'sub/broken' {to_gone}: {fix}")), ("loop1/main.v2", in_loop.replace(" |", ":"))];
    for (file, line) in lines {
        let (code, _, stderr) = run(&[file]);
        assert_eq!((code, stderr), (Some(2), format!("v2: cannot find '{file}'\n{line}\n")));
    }
    // A relative symbolic link's target is from the link's folder, not the current one.
    std::fs::create_dir_all(d.join("rel")).unwrap();
    std::os::unix::fs::symlink("gone", d.join("rel").join("broken")).unwrap();
    let rel = "try { import \"./rel/broken/lib.v2\" as a } catch e { print(e.message + \" | \" + e.hint) }\n\
               try { write_file(\"rel/broken/x.txt\", \"x\") } catch e { print(e.message + \" | \" + e.hint) }\n";
    std::fs::write(d.join("rel.v2"), rel).unwrap();
    let gone = format!("{}/gone", real_path(&d.join("rel")));
    let problem = format!("'rel/broken' is a link to {gone}, which isn't there");
    let fix = format!("remove the link (rm rel/broken), or make {gone}");
    let want = format!("cannot import './rel/broken/lib.v2': {problem} | {fix}\ncannot write 'rel/broken/x.txt': {problem} | {fix}\n");
    let (code, stdout, stderr) = run(&["rel.v2"]);
    assert_eq!((code, stdout), (Some(0), want), "{stderr}");
    let (code, _, stderr) = run(&["rel/broken/main.v2"]);
    assert_eq!((code, stderr), (Some(2), format!("v2: cannot find 'rel/broken/main.v2'\n{problem}: {fix}\n")));
}

#[test]
fn remove_file_removes_a_link_not_the_folder_it_points_to() {
    // DOCS 3.11, 5.10 (round 23): as rm does, remove_file of a link to a folder takes the link and
    // leaves the folder; `live/` names the folder, refused as one, with no rmtree hint (given
    // `live/`, rmtree would empty the folder). A link that leads nowhere goes too.
    let home = TempHome::new();
    let d = &home.0;
    std::fs::create_dir_all(d.join("target")).unwrap();
    std::fs::write(d.join("target").join("keep.txt"), "kept").unwrap();
    std::os::unix::fs::symlink(d.join("target"), d.join("live")).unwrap();
    std::fs::create_dir_all(d.join("gone")).unwrap();
    std::os::unix::fs::symlink(d.join("gone"), d.join("dead")).unwrap();
    std::fs::remove_dir(d.join("gone")).unwrap();
    let src = "func show(f) {\n    try { f(); print(\"removed\") } catch e { print(e.message + \" | \" + e.hint) }\n}\n\
               print(exists(\"live\"), exists(\"dead\"))\n\
               show(() => remove_file(\"live/\"))\nshow(() => remove_file(\"live\"))\nshow(() => remove_file(\"dead\"))\n";
    std::fs::write(d.join("links.v2"), src).unwrap();
    let stdout = ok(run_in_home(d, &["links.v2"], &[])).0;
    let target = d.join("target").display().to_string();
    let folder = format!("cannot remove 'live/': it is a link to {target}, a folder, and remove_file removes files only | to remove the link alone, leave out the slash at its end: remove_file(\"live\")\n");
    // `exists` follows links (5.10).
    assert_eq!(stdout, format!("true false\n{folder}removed\nremoved\n"));
    for link in ["live", "dead"] {
        assert!(std::fs::symlink_metadata(d.join(link)).is_err(), "{link} is gone");
    }
    assert!(!d.join("gone").exists(), "a dead link's target isn't made");
    assert_eq!(std::fs::read_to_string(d.join("target").join("keep.txt")).unwrap(), "kept");
}

/// 6.4: a name in a path's place that node_modules has is an npm package's: the hint says only how
/// that one is imported, also for a file of it, and following it works.
#[test]
fn an_import_of_a_package_as_a_file_says_how_npms_is_imported() {
    needs!("js");
    let text = "for f in [() => { import \"tiny\" as tiny }, () => { import \"tiny/part\" as part }] {\n    try { f() } catch e { print(e.message, \"|\", e.hint) }\n}\n";
    let follow = "import js.tiny as tiny\nimport js.\"tiny/part\" as part\nprint(tiny.name, part.name)\n";
    let home = home_with(&[
        ("app/t.v2", text),
        ("app/follow.v2", follow),
        ("node_modules/tiny/index.js", "exports.name = 'whole';\n"),
        ("node_modules/tiny/part/index.js", "exports.name = 'part';\n"),
    ]);
    let (stdout, _) = ok(run_in_home(&home.0, &["app/t.v2"], &[]));
    assert_eq!(
        stdout,
        "cannot find module 'tiny' (looked for app/tiny) | an npm package is imported with import js.tiny as tiny\n\
         cannot find module 'tiny/part' (looked for app/tiny/part) | an npm package is imported with import js.\"tiny/part\" as part\n"
    );
    let (stdout, _) = ok(run_in_home(&home.0, &["app/follow.v2"], &[]));
    assert_eq!(stdout, "whole part\n");
}

/// Takes away reading `dir` (its mode), until the guard is dropped.
struct Unreadable(PathBuf);

impl Unreadable {
    fn new(dir: &Path, mode: u32) -> Unreadable {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
        Unreadable(dir.to_path_buf())
    }
}

impl Drop for Unreadable {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn a_folder_v2_may_not_read_says_so() {
    // 6.4, 19.1 (round 19): a .v2 file in a folder whose permissions deny reading is "cannot import
    // …: Permission denied", the OS's reason, not "cannot find module", in a run and in v2 check;
    // and a folder V2 can't list is not one without .v2 files. Root reads every folder, so the test
    // doesn't run as root.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        let _ = writeln!(std::io::stderr(), "SKIP a_folder_v2_may_not_read_says_so (root reads every folder)");
        return;
    }
    let home = TempHome::new();
    let d = &home.0;
    for f in ["noread/lib.v2", "nolist/main.v2"] {
        std::fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
        std::fs::write(d.join(f), "let x = 1\n").unwrap();
    }
    std::fs::write(d.join("t.v2"), "import \"./noread/lib.v2\" as l\n").unwrap();
    // A folder that can be looked into but not listed (--x) is the listing's case.
    let _a = Unreadable::new(&d.join("noread"), 0o000);
    let _b = Unreadable::new(&d.join("nolist"), 0o111);
    let why = "Permission denied";
    let error = format!("t.v2:1:1: ImportError: cannot import './noread/lib.v2': {why}\n");
    let (code, _, stderr) = run_in_home(d, &["t.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.starts_with(&error), "{stderr}");
    let (code, stdout, stderr) = run_in_home(d, &["check", "t.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(1), "check t.v2: 1 file, 1 error\n"), "{stderr}");
    assert!(stderr.starts_with(&error), "{stderr}");
    let (code, _, stderr) = run_in_home(d, &["nolist/nothere.v2"], &[]);
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.ends_with(&format!("\nV2 can't list that folder: {why} (check the name, or the folder's permissions)\n")), "{stderr}");
    for (command, what) in [(&["nolist"][..], "run"), (&["check", "nolist"][..], "check"), (&["build", "nolist"][..], "build")] {
        let (code, _, stderr) = run_in_home(d, command, &[]);
        let typed = command[..command.len() - 1].iter().map(|w| format!(" {w}")).collect::<String>();
        let want = format!("v2: 'nolist' is a folder, not a script, and V2 can't list it: {why}\n{what} a .v2 file in it by its name: v2{typed} nolist/FILE.v2\n");
        assert_eq!((code, stderr), (Some(2), want));
    }
}

/// 5.10: a program in a folder that V2 may not look into is refused by the OS, and exec says so,
/// not that there is no such file; a built program the same.
#[test]
fn exec_in_a_folder_it_may_not_look_into_says_so() {
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        let _ = writeln!(std::io::stderr(), "SKIP exec_in_a_folder_it_may_not_look_into_says_so (root looks into every folder)");
        return;
    }
    let text = "for p in [\"locked/tool\", \"open/tool\"] {\n    try { exec([p]) } catch e { print(e.message, e.hint) }\n}\n";
    let home = home_with(&[("t.v2", text), ("locked/tool", "#!/bin/sh\n"), ("open/other", "")]);
    executable(home.0.join("locked/tool"));
    let _locked = Unreadable::new(&home.0.join("locked"), 0o000);
    for (kind, mut cmd) in built_kinds(&home, "t") {
        let (code, stdout, stderr) = finish(&mut cmd);
        assert_eq!((code, stderr.as_str()), (Some(0), ""), "{kind}");
        assert_eq!(stdout, "exec: cannot start 'locked/tool': Permission denied null\nexec: cannot start 'open/tool': there is no such file null\n", "{kind}");
    }
}

#[test]
fn several_scripts_for_v2_check_get_the_docs_loop() {
    // 19.1 (round 19): `v2 check *.v2` that a shell expanded gives several files: v2 check takes one,
    // and DOCS 2's loop checks them all.
    let home = TempHome::new();
    let several = "v2: unexpected argument `b.v2` after `v2 check FILE`: it checks one file; to check several, loop in the shell: ok=0; for f in *.v2; do v2 check \"$f\" || ok=1; done\nrun `v2 --help` for usage\n";
    // Anything else after FILE is the plain usage error.
    let plain = "v2: unexpected argument `--all` after `v2 check FILE`\nrun `v2 --help` for usage\n";
    for (second, want) in [("b.v2", several), ("--all", plain)] {
        let (code, _, stderr) = run_in_home(&home.0, &["check", "a.v2", second], &[]);
        assert_eq!((code, stderr.as_str()), (Some(2), want));
    }
}

#[test]
fn a_new_file_that_got_a_deleted_modules_id_is_another_module() {
    // 6.4 (round 19): a module is looked up by its file's ID only while the loaded path still has
    // that ID. ext4 gives a deleted file's inode to the next new file, so two.v2, written after
    // one.v2 was imported and deleted, got one.v2's ID and its import returned one.v2's module.
    let home = TempHome::new();
    let main = "let d = script_dir() + \"/gen\"\nmake_dir(d)\n\
                write_file(d + \"/one.v2\", \"print(\\\"one.v2 loading\\\")\\nlet x = 1\\n\")\n\
                import \"./gen/one.v2\" as a\nprint(\"a.x =\", a.x)\nremove_file(d + \"/one.v2\")\n\
                write_file(d + \"/two.v2\", \"print(\\\"two.v2 loading\\\")\\nlet x = 2\\n\")\n\
                import \"./gen/two.v2\" as b\nprint(\"b.x =\", b.x)\n";
    std::fs::write(home.0.join("main.v2"), main).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "one.v2 loading\na.x = 1\ntwo.v2 loading\nb.x = 2\n"), "{stderr}");
}

#[test]
fn doctor_in_a_linked_folder_shows_the_v2_toml_a_run_there_uses() {
    // 18.1, DOCS 14 (round 19): doctor starts from the current folder with its links followed, as a
    // run of a script there starts from the script's real folder, so both name one v2.toml.
    let home = TempHome::new();
    let d = &home.0;
    std::fs::create_dir_all(d.join("A")).unwrap();
    std::fs::create_dir_all(d.join("B").join("sub")).unwrap();
    std::fs::write(d.join("A").join("v2.toml"), "[lang.js]\ncall_timeout = 1\n").unwrap();
    std::fs::write(d.join("B").join("v2.toml"), "[lang.js]\ncall_timeout = 2\n").unwrap();
    std::os::unix::fs::symlink(d.join("B").join("sub"), d.join("A").join("link")).unwrap();
    let (_, stdout, _) = finish(v2_command(d).arg("doctor").current_dir(d.join("A").join("link")));
    assert!(stdout.contains(&format!("\nconfig file: {}\n", real_path(&d.join("B").join("v2.toml")))), "{stdout}");
}

/// A minimal VEP/1 adapter (no caps): echoes `load`s, sums `call` args (INTERNALS 17.5, 17.6).
const FAKE_ADAPTER: &str = r#"import sys, os, json
inp = os.fdopen(os.dup(0), 'rb'); out = os.fdopen(os.dup(1), 'wb')
def send(f): out.write(json.dumps(f, separators=(',', ':')).encode() + b'\n'); out.flush()
send({"t": "hello", "vep": 1, "version": "0.1", "pid": os.getpid(), "caps": []})
for line in inp:
    m = json.loads(line)
    if m["t"] == "bye": sys.exit(0)
    if m["t"] == "init": send({"t": "ret", "id": m["id"], "value": None})
    elif m["t"] == "load":
        send({"t": "out", "stream": "stdout", "text": "load " + m["lang"] + "\n"})
        send({"t": "ret", "id": m["id"], "value": 42 if m["want_value"] else None, "exports": [{"name": n, "kind": "func"} for n in m["exports"]], "missing": []})
    elif m["t"] == "call": send({"t": "ret", "id": m["id"], "value": sum(m["args"])})
    else: send({"t": "err", "id": m["id"], "error": {"type": "ProtocolError", "message": "unknown", "foreign_type": None, "trace": []}})
"#;

#[test]
fn custom_bridged_engines_run_through_their_adapter() {
    // INTERNALS 17.1, 17.2, 17.5: a v2.toml table and a lang statement both start the adapter
    // named in `adapter`, relative to their own folder; without `reverse`, an inner @import is
    // refused.
    if Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let toml = "[lang.pyfake]\nadapter = [\"python3\", \"adapters/fake.py\"]\n";
    let src = "@pyfake {\n  @export { add }\n}\nimport { add } from @pyfake\nprint(add(2, 3))\nprint(@pyfake { x })\n\
               lang other { adapter: \"python3 ./adapters/fake.py\" }\nprint(@other { y })\n\
               try { lang pyfake { adapter: [\"x\"] } } catch e { print(e.message) }\n\
               func hi() { return 1 }\ntry { @pyfake {\n  @import { hi } from v2\n} } catch e { print(e.type) }\n";
    let files = [("v2.toml", toml), ("adapters/fake.py", FAKE_ADAPTER), ("t.v2", src)];
    let (code, stdout, stderr, _home) = run_with_files(&files, &["t.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let want = "load pyfake\n5\nload pyfake\n42\nload other\n42\nlang: language 'pyfake' is already declared (v2.toml)\nImportError\n";
    // Of the v2.toml's path only the end is compared.
    let shown: String = stdout
        .lines()
        .map(|l| match l.find("already declared (") {
            Some(i) if l.ends_with("v2.toml)") => format!("{}already declared (v2.toml)\n", &l[..i]),
            _ => format!("{l}\n"),
        })
        .collect();
    assert_eq!(shown, want);
    // A bad table is a configuration error (18.5).
    let (code, _, stderr, _home) = run_with_files(&[("v2.toml", "[lang.pyfake]\nadapter = [\"x\"]\nadapterr = [\"x\"]\n"), ("t.v2", "print(1)\n")], &["t.v2"]);
    assert_eq!(code, Some(2));
    assert!(stderr.contains("unknown key [lang.pyfake] adapterr (did you mean 'adapter'?)"), "{stderr}");
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_MAX_READ cap exists in debug builds only")]
fn a_run_engine_value_past_what_a_str_holds_is_an_io_error() {
    // 17.3 with 5.10's cap (the review of Phase 3): a block whose value would pass it is stopped,
    // and the error says V2 stopped it, not that the block failed; one that fits is whole.
    let src = "lang sh { run: [\"sh\", \"{file}\"] }\nprint(len(@sh { head -c 900 /dev/zero }))\ntry {\n    let v = @sh { head -c 5000 /dev/zero }\n} catch e {\n    print(e.type, e.message)\n}\n";
    let (code, stdout, stderr, _home) = run_with_files_env(&[("big.v2", src)], &["big.v2"], &[("V2_TEST_MAX_READ", "1000")]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(stdout, "900\nIOError @sh block wrote more than 1 GiB of output: send it to a file in the block, or read it in pieces\n");
}

#[test]
fn custom_engine_programs_their_overrides_and_messages() {
    // 7.4, 17.2, 18.4, 19.2 (the review of Phase 3): V2_LANG_<TAG> for a lang statement's tag is
    // read as at startup (trimmed, one pair of quotes off); a v2.toml engine keeps naming its
    // v2.toml when a variable sets its program; a missing program's message says both, with the
    // hint for a variable V2 doesn't expand; doctor's missing row has `-` in its other columns; a
    // file that can't run isn't available.
    let toml = "[lang.perl]\nrun = [\"perl\", \"{file}\"]\n";
    let src = "lang mine { run: \"sh {file}\" }\n@mine { echo mine ran }\n\
               try { lang perl { run: \"perl {file}\" } } catch e { print(e.message) }\n\
               try { @perl { 1 } } catch e { print(e.message) }\n\
               lang q { run: \"./noexec {file}\" }\nprint(has_lang(\"q\"))\n\
               lang h { run: \"$HOME/nope/perl {file}\" }\ntry { @h { 1 } } catch e { print(e.message.ends_with(\"V2 doesn't expand $HOME: write the path out\")) }\n";
    let files = [("v2.toml", toml), ("t.v2", src), ("noexec", "#!/bin/sh\necho no\n"), ("bin/fake", "#!/bin/sh\necho fake ran\n")];
    let home = TempHome::new();
    write_files(&home.0, &files);
    executable(home.0.join("bin/fake"));
    let run = |args: &[&str]| finish(v2_command(&home.0).args(args).current_dir(&home.0).env("V2_LANG_PERL", "/nonexistent/perl").env("V2_LANG_MINE", " \"bin/fake\" "));
    let stdout = ok(run(&["t.v2"])).0;
    let toml_path = home.0.join("v2.toml");
    let want = format!(
        "fake ran\nlang: language 'perl' is already declared ({0})\n'/nonexistent/perl' not found (set by V2_LANG_PERL, language declared in {0})\nfalse\ntrue\n",
        toml_path.display()
    );
    assert_eq!(stdout, want);
    let stdout = ok(run(&["doctor"])).0;
    let rows = doctor_rows(&stdout);
    assert_eq!(rows["perl"], ["missing", "-", "-", "-"], "{stdout}");
}

#[test]
fn a_custom_languages_own_script_that_isnt_marked_says_chmod() {
    // 7.4, 19.2: `run: "./tool.sh {file}"` with a tool.sh that lacks its x bit is there, not "not found"; the line of the hint
    // makes it run. Set by a variable, a script without a `#!` line gets no hint: no program can go before it there.
    let toml = "[lang.up]\nrun = \"tools/tool.sh {file}\"\n";
    let src = "lang my { run: \"./tools/tool.sh {file}\" }\nprint(has_lang(\"my\"))\n\
               lang other { run: \"sh {file}\" }\ntry { @other { x } } catch e { print(e.message) }\n@my { hello }\n";
    let home = home_with(&[("v2.toml", toml), ("t.v2", src), ("tools/tool.sh", "#!/bin/sh\ncat \"$1\"\n"), ("tools/plain.py", "import sys\n")]);
    let run = |args: &[&str]| finish(v2_command(&home.0).args(args).current_dir(&home.0).env("V2_LANG_OTHER", "tools/plain.py"));
    let tools = format!("{}/tools", real_path(&home.0));
    let (code, stdout, stderr) = run(&["t.v2"]);
    assert_eq!((code, stdout), (Some(3), format!("false\n'{tools}/plain.py' isn't marked as a program and has no #! line (set by V2_LANG_OTHER, language declared at t.v2:3)\n")), "{stderr}");
    let message = format!("t.v2:5:1: LangNotFoundError: '{tools}/tool.sh' isn't marked as a program (language declared at t.v2:1); mark it once with chmod +x {tools}/tool.sh\n");
    assert!(stderr.starts_with(&message), "{stderr}");
    let stdout = ok(run(&["doctor"])).0;
    assert_eq!(doctor_rows(&stdout)["up"], ["broken", &format!("{tools}/tool.sh"), "-", "v2.toml"], "{stdout}");
    executable(home.0.join("tools/tool.sh"));
    assert_eq!(doctor_rows(&ok(run(&["doctor"])).0)["up"][0], "ok");
    let (_, stdout, stderr) = run(&["t.v2"]);
    assert!(stdout.starts_with("true\n") && stdout.ends_with("hello\n"), "{stdout}{stderr}");
}

// ---------------------------------------------------------------------------------------------
// extern (INTERNALS 16.1, 16.2; ROADMAP 2.2)

#[test]
fn extern_lists_the_search_order_when_a_library_is_missing() {
    // R25: the `.v2` file's folder, then the system's search, each candidate in 16.2's order,
    // with the hint.
    let script = "try {\n    extern \"v2_no_such_lib\" { int f(void); }\n} catch e {\n    print(e.message)\n    print(e.hint)\n}\n";
    let (code, stdout, stderr, home) = run_with_files(&[("proj/main.v2", script)], &["proj/main.v2"]);
    assert_eq!(code, Some(0), "{stderr}");
    let dir = real_path(&home.0.join("proj"));
    let (local, system): (Vec<String>, Vec<String>) = (
        vec![format!("{dir}/libv2_no_such_lib.so: not found"), format!("{dir}/v2_no_such_lib.so: not found")],
        vec!["libv2_no_such_lib.so (system): ".into(), "v2_no_such_lib.so (system): ".into()],
    );
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines[0], "cannot load library 'v2_no_such_lib'", "{stdout}");
    assert_eq!(lines.len(), 1 + local.len() + system.len() + 1, "{stdout}");
    for (i, want) in local.iter().enumerate() {
        assert_eq!(lines[1 + i], format!("  {want}"), "{stdout}");
    }
    for (i, want) in system.iter().enumerate() {
        let got = lines[1 + local.len() + i];
        assert!(got.starts_with(&format!("  {want}")) && got.len() > want.len() + 2, "{stdout}");
    }
    assert_eq!(*lines.last().unwrap(), "put the library next to the script or give its path", "{stdout}");
}

#[test]
fn extern_keeps_a_broken_library_next_to_the_script_as_the_error() {
    // 16.2 step 1: the first candidate in the script's folder is loaded and the search stops, so a
    // file there that isn't a library is the error, never silently replaced by another.
    let name = "libv2bad.so";
    let script = "try {\n    extern \"v2bad\" { int f(void); }\n} catch e {\n    print(e.message)\n    print(e.hint)\n}\n";
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("proj")).unwrap();
    std::fs::write(home.0.join("proj").join("main.v2"), script).unwrap();
    std::fs::write(home.0.join("proj").join(name), "not a library\n".repeat(100)).unwrap();
    let stdout = ok(run_in_home(&home.0, &["proj/main.v2"], &[])).0;
    let path = format!("{}/{name}", real_path(&home.0.join("proj")));
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 3, "one attempt, then the hint (none): {stdout}");
    assert_eq!(lines[0], "cannot load library 'v2bad'");
    assert!(lines[1].starts_with(&format!("  {path}: ")), "{stdout}");
    assert_eq!(lines[2], "null", "found, so no hint about where to put it: {stdout}");
}

/// Build `source` into a shared library at `out` with the system C compiler; `false` when there
/// is none (the test then says so and passes).
fn build_library(source: &str, out: &Path) -> bool {
    let src = out.with_extension("c");
    std::fs::write(&src, source).unwrap();
    match Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(out).arg(&src).output() {
        Ok(o) if o.status.success() => true,
        Ok(o) => panic!("cc failed: {}", String::from_utf8_lossy(&o.stderr)),
        Err(_) => {
            let _ = writeln!(std::io::stderr(), "SKIP extern library tests: no cc");
            false
        }
    }
}

#[test]
fn extern_reaches_structs_pointers_callbacks_and_headers() {
    // DOCS 12.1-12.5 against a library of my own: structs by value with nested structs and
    // arrays, a pointer to one copied back, a typed pointer's fields written in place, a callback
    // the library keeps and calls in a later call, `...`, then the same through `#include` of its
    // header, a second run reading the header from the cache.
    const HEADER: &str = "typedef struct { double x, y; } point;
typedef struct { point corner; double size[2]; char name[16]; int tags[3]; } rect;
typedef int (*visit)(int i, const char* what);
double area(rect r);
rect grow(rect r, double by);
void move_by(rect* r, point by);
rect* kept_rect(void);
const char* name_of(const rect* r);
void keep(visit f);
int run_kept(int n);
long long total(int n, ...);
point mid(point a, point b);
#define SHAPES_VERSION 2
";
    const SOURCE: &str = r#"#include <stdarg.h>
#include <string.h>
#include "shapes.h"
double area(rect r) { return r.size[0] * r.size[1]; }
rect grow(rect r, double by) { r.size[0] += by; r.size[1] += by; strcat(r.name, "+"); r.tags[2] += 1; return r; }
void move_by(rect* r, point by) { r->corner.x += by.x; r->corner.y += by.y; }
static rect kept = {{1, 2}, {3, 4}, "kept", {7, 8, 9}};
rect* kept_rect(void) { return &kept; }
const char* name_of(const rect* r) { return r->name; }
static visit saved;
void keep(visit f) { saved = f; }
int run_kept(int n) { int t = 0; for (int i = 0; i < n; i++) t += saved(i, "tick"); return t; }
long long total(int n, ...) { va_list ap; va_start(ap, n); long long t = 0; for (int i = 0; i < n; i++) t += va_arg(ap, long long); va_end(ap); return t; }
point mid(point a, point b) { point m = {(a.x + b.x) / 2, (a.y + b.y) / 2}; return m; }
"#;
    const USE: &str = r#"let r = {corner: {x: 0.0, y: 0.0}, size: [2.0, 3.0], name: "box", tags: [1, 2, 3]}
print(sh.area(r))
let g = sh.grow(r, 1.0)
print(g.size, g.name, g.tags, r.size)
sh.move_by(r, {x: 1.5, y: -2.0})
print(r.corner)
let k = sh.kept_rect()
print(k.name, k.size, k.tags, k.corner.x)
k.name = "changed"
k.tags = [4, 5, 6]
print(sh.name_of(k), k.tags)
let log = []
sh.keep((i, what) => {
    log.push("${what} ${i}")
    return i * 10
})
print(sh.run_kept(3), log)
print(sh.total(3, 1, 2, 39), sh.mid({x: 0.0, y: 0.0}, {x: 4.0, y: 2.0}))
"#;
    const WANT: &str = "6.0
[3.0, 4.0] box+ [1, 2, 4] [2.0, 3.0]
{\"x\": 1.5, \"y\": -2.0}
kept [3.0, 4.0] [7, 8, 9] 1.0
changed [4, 5, 6]
30 [\"tick 0\", \"tick 1\", \"tick 2\"]
42 {\"x\": 2.0, \"y\": 1.0}
";
    let home = TempHome::new();
    std::fs::write(home.0.join("shapes.h"), HEADER).unwrap();
    if !build_library(SOURCE, &home.0.join("libshapes.so")) {
        return;
    }
    let decls: String = HEADER.lines().filter(|l| !l.starts_with('#')).map(|l| format!("    {l}\n")).collect();
    std::fs::write(home.0.join("body.v2"), format!("extern \"shapes\" as sh {{\n{decls}}}\n{USE}")).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["body.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), WANT), "{stderr}");
    std::fs::write(home.0.join("header.v2"), format!("extern \"shapes\" as sh {{\n    #include \"shapes.h\"\n}}\n{USE}")).unwrap();
    for run in ["first", "cached"] {
        let (code, stdout, stderr) = run_in_home(&home.0, &["header.v2"], &[]);
        assert_eq!((code, stdout.as_str()), (Some(0), WANT), "{run}: {stderr}");
    }
    let cached = std::fs::read_dir(home.0.join(".v2/cache/build/headers")).map(|d| d.count()).unwrap_or(0);
    assert_eq!(cached, 1, "the preprocessed header is kept");
    // The flags of `@c` blocks: a folder, a macro, and a library, which isn't read as C; with constants, run and built.
    write_files(&home.0, &[
        ("flags.v2", "extern \"shapes\" as sh {\n    #include <more.h>\n}\nprint(sh.TWICE, sh.WIDE, \"HIDDEN\" in sh, sh.area({corner: {x: 0, y: 0}, size: [2, 3], name: \"\", tags: [0, 0, 0]}))\n"),
        ("vendor/more.h", "#include \"shapes.h\"\n#define TWICE (SIDES * 2)\nenum { WIDE = 1 << SIDES };\n#ifndef SIDES\n#define HIDDEN 1\n#endif\n"),
        ("v2.toml", "[lang.c]\nflags = [\"-I./vendor\", \"-DSIDES=4\", \"-Werror\", \"./libshapes.so\"]\n"),
    ]);
    let constants = (Some(0), "8 16 false 6.0\n".to_string(), String::new());
    assert_eq!(run_in_home(&home.0, &["flags.v2"], &[]), constants);
    let (code, stdout, stderr) = build_in(&home.0, &home.0, &["flags.v2"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert_eq!(run_built(&home, "flags", &[]), constants);
    // A header that isn't there: the preprocessor's word for it, at the #include, with a hint.
    std::fs::write(home.0.join("missing.v2"), "extern \"shapes\" as sh {\n    #include <no_such_header_v2.h>\n}\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["missing.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("missing.v2:2:5: LibraryError: cannot read the headers: no_such_header_v2.h: No such file or directory"), "{stderr}");
    assert!(stderr.contains("hint: install the library's development files"), "{stderr}");
}

#[test]
fn rust_blocks_build_with_crates_through_cargo() {
    // DOCS 11.5, INTERNALS 15.6, 15.7: `// crate:` lines with a path crate of my own build a
    // library block and a program with cargo; the next run is the cache's; a change to a file of
    // the crate rebuilds; a crate line V2 can't read, and a crate cargo can't find, are
    // BuildErrors at the block.
    needs!("rust");
    let home = TempHome::new();
    let Some(cargo) = program_command(Path::new("cargo"), &home.0).arg("--version").output().ok().filter(|o| o.status.success()) else {
        let _ = writeln!(std::io::stderr(), "SKIP rust_blocks_build_with_crates_through_cargo (no cargo)");
        return;
    };
    let proj = home.0.join("proj");
    std::fs::create_dir_all(proj.join("mylib").join("src")).unwrap();
    std::fs::write(proj.join("mylib").join("Cargo.toml"), "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
    let lib_rs = proj.join("mylib").join("src").join("lib.rs");
    std::fs::write(&lib_rs, "pub fn triple(x: i64) -> i64 { x * 3 }\n").unwrap();
    let script = "@rust t {\n    // crate: mylib = { path = \"./mylib\" }\n    fn nine(x: i64) -> i64 { mylib::triple(mylib::triple(x)) }\n    @export { nine }\n}\nimport { nine } from t\nprint(nine(2))\n@rust {\n    // crate: mylib = { path = \"./mylib\" }\n    fn main() { println!(\"prog {}\", mylib::triple(5)); }\n}\n";
    std::fs::write(proj.join("main.v2"), script).unwrap();
    for (run, want) in [("first", "18\nprog 15\n"), ("cached", "18\nprog 15\n")] {
        let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
        assert_eq!((code, stdout.as_str()), (Some(0), want), "{run}: {stderr}");
    }
    let entries = || std::fs::read_dir(home.0.join(".v2/cache/build")).unwrap().flatten().filter(|e| e.file_name() != "cargo").count();
    assert_eq!(entries(), 2, "a library and a program");
    // Without the 4 MB of debug information that Rust's library has, which cargo leaves out from 1.77 on.
    let sizes = || files_under(&home.0.join(".v2/cache/build")).into_iter().filter(|(p, ..)| !p.starts_with(home.0.join(".v2/cache/build/cargo"))).map(|(_, size, _)| size);
    let version = String::from_utf8_lossy(&cargo.stdout).into_owned();
    let old = version.starts_with("cargo 1.") && version.split('.').nth(1).unwrap().parse::<u32>().unwrap() < 77;
    assert!(old || sizes().max().unwrap() < 1_000_000, "{version}{:?}", sizes().collect::<Vec<_>>());
    // Each entry holds the artifact and build.log only, not the copy of the path crate (15.6).
    for e in std::fs::read_dir(home.0.join(".v2/cache/build")).unwrap().flatten().filter(|e| e.file_name() != "cargo") {
        let mut names: Vec<String> = std::fs::read_dir(e.path()).unwrap().flatten().map(|f| f.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert!(names.len() == 2 && names[0] == "build.log", "{names:?}");
    }
    std::fs::write(&lib_rs, "pub fn triple(x: i64) -> i64 { x * 4 }\n").unwrap();
    // The folder that cargo keeps its builds in is used now, too (15.6).
    let cargo = std::fs::File::open(home.0.join(".v2/cache/build/cargo")).unwrap();
    cargo.set_modified(std::time::SystemTime::now() - Duration::from_secs(30 * 24 * 3600)).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    assert!(cargo.metadata().unwrap().modified().unwrap().elapsed().unwrap() < Duration::from_secs(24 * 3600));
    assert_eq!((code, stdout.as_str()), (Some(0), "32\nprog 20\n"), "{stderr}");
    assert_eq!(entries(), 4, "the crate's change made new entries");
    // A change whose file is dated before the last build (a tar, `cp -p`) rebuilds too: cargo
    // builds a copy, whatever the dates (15.7).
    std::fs::write(&lib_rs, "pub fn triple(x: i64) -> i64 { x * 5 }\n").unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options().write(true).open(&lib_rs).unwrap().set_modified(old).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "50\nprog 25\n"), "{stderr}");
    // A symlink loop in the crate's folder: hashed as a link, never followed (15.6).
    std::os::unix::fs::symlink(".", proj.join("mylib").join("src").join("again")).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "50\nprog 25\n"), "{stderr}");
    // A crate's own `Result` (DOCS 11.2): its error is a ForeignError.
    std::fs::write(&lib_rs, "#[derive(Debug)]\npub struct Error(i64);\npub type Result<T> = std::result::Result<T, Error>;\npub fn half(x: i64) -> Result<i64> { if x % 2 == 0 { Ok(x / 2) } else { Err(Error(x)) } }\n").unwrap();
    std::fs::write(proj.join("half.v2"), "@rust t {\n    // crate: mylib = { path = \"./mylib\" }\n    fn half(x: i64) -> mylib::Result<i64> { mylib::half(x) }\n    @export { half }\n}\nimport { half } from t\nprint(half(4))\ntry { half(3) } catch e { print(e.foreign_type, e.message) }\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/half.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "2\nmylib::Error Error(3)\n"), "{stderr}");
    std::fs::write(proj.join("bad.v2"), "@rust t {\n    // crate: mylib 0.1\n    fn f() -> i64 { 1 }\n    @export { f }\n}\nimport { f } from t\nprint(f())\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["proj/bad.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.starts_with("proj/bad.v2:2:5: BuildError: cannot read this crate line: "), "{stderr}");
    assert!(stderr.contains("— write it as in Cargo.toml's [dependencies], as in // crate: rand = \"0.8\""), "{stderr}");
    std::fs::write(proj.join("missing.v2"), "@rust t {\n    // crate: nosuch_v2 = { path = \"./nosuch\" }\n    fn f() -> i64 { 1 }\n    @export { f }\n}\nimport { f } from t\nprint(f())\n").unwrap();
    // cargo's `error:` lines are read in any terminal setting (CI sets CARGO_TERM_COLOR=always).
    let (code, _, stderr) = run_in_home(&home.0, &["proj/missing.v2"], &[("CARGO_TERM_COLOR", std::ffi::OsStr::new("always"))]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("BuildError: block 't' failed to compile: ") && stderr.contains("nosuch_v2"), "{stderr}");
    // An error in the crate itself is at its crate line, with the place in my file, not in the copy (15.7).
    std::fs::write(&lib_rs, "pub fn triple(x: i64) -> i64 {\n    x * nope\n}\n").unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    let place = format!("proj/main.v2:2:5: BuildError: block 't' failed to compile: {}:2:9: ", lib_rs.display());
    assert!(code == Some(1) && stderr.starts_with(&place) && !stderr.contains("crates/0"), "{stderr}");
}

#[test]
fn a_home_that_runs_no_programs_or_has_no_room() {
    // 15.5-15.8: V2 keeps what it builds in ~/.v2/cache/build. On a file system mounted noexec nothing runs or loads from there,
    // on a full one nothing can be written: the errors say so and what to do, and none that the language is missing.
    needs!("c");
    let home = TempHome::new();
    let show = "func show(f) {\n    try { f() } catch e { print(\"${e.type}: ${e.message}\\n${e.hint}\") }\n}\n";
    let programs = "lang cx { build: \"cc -x c {file} -o {out}\", ext: \"c\" }\nshow(() => { @c { return 0; } })\nshow(() => { @cx { int main(void) { return 0; } } })\n";
    let library = "show(() => {\n    @c lib {\n        volatile static char big[4000000] = \"x\";\n        int f(int x) { return big[x]; }\n        @export { f }\n    }\n})\n";
    let own = "lang cx { build: \"cc -x c {file} -o {out}\", ext: \"c\" }\nshow(() => {\n    @cx {\n        volatile char big[4000000] = \"x\";\n        int main(void) { return big[1]; }\n    }\n})\n";
    let files = home_with(&[("prog.v2", &format!("{show}{programs}")), ("lib.v2", &format!("{show}{library}")), ("own.v2", &format!("{show}{own}"))]);
    // HOME on a small file system of its own, in a namespace: that takes no root.
    let on = |options: &str, program: &Path, args: &[&str]| {
        let mut cmd = program_command(Path::new("unshare"), &home.0);
        cmd.args(["-Urm", "sh", "-c", "mount -t tmpfs -o \"$1\" none \"$HOME\" && shift && exec \"$@\"", "sh", options]).arg(program).args(args).current_dir(&files.0);
        cmd
    };
    if !on("size=1m", Path::new("true"), &[]).output().is_ok_and(|o| o.status.success()) {
        let _ = writeln!(std::io::stderr(), "SKIP a_home_that_runs_no_programs_or_has_no_room (no mounts without root here)");
        return;
    }
    let cache = home.0.join(".v2/cache/build").display().to_string();
    let noexec = format!("V2's cache folder {cache} doesn't let programs run (its file system is mounted noexec): set HOME to a folder that does\nnull\n");
    let want = format!("IOError: cannot run @c block at prog.v2:5: {noexec}IOError: cannot run @cx block at prog.v2:6: {noexec}");
    let v2 = Path::new(BIN);
    assert_eq!(ok(finish(&mut on("noexec", v2, &["prog.v2"]))).0, want);
    ok(build_in(&files.0, &files.0, &["prog.v2"]));
    assert_eq!(ok(finish(&mut on("noexec", &files.0.join("prog"), &[]))).0, want, "built");
    assert_eq!(ok(finish(&mut on("noexec", v2, &["lib.v2"]))).0, format!("LibraryError: cannot load the library of block 'lib': {noexec}"));
    // Without a home folder it builds in the temp folder.
    let there = home.0.display().to_string();
    let out = ok(finish(&mut on("noexec", Path::new("env"), &["-u", "HOME", &format!("TMPDIR={there}"), BIN, "lib.v2"]))).0;
    assert_eq!(out, format!("LibraryError: cannot load the library of block 'lib': the temp folder {there} doesn't let programs run (its file system is mounted noexec): set TMPDIR to a folder that does\nnull\n"));
    let room = format!("\nfree some space on the disk of V2's cache folder {cache} (v2 cache clean empties it)");
    let temp = std::env::temp_dir().display().to_string();
    let or = format!("No space left on device{room}, or on that of the temp folder {}\n", temp.trim_end_matches('/'));
    for (file, block) in [("lib.v2", "block 'lib'"), ("own.v2", "@cx block at own.v2:6")] {
        let out = ok(finish(&mut on("size=2m", v2, &[file]))).0;
        assert!(out.starts_with(&format!("BuildError: {block} failed to compile: ")) && out.ends_with(&or), "{out}");
    }
    let out = ok(finish(&mut on("size=4k", v2, &["lib.v2"]))).0;
    assert_eq!(out, format!("IOError: cannot build the block: cannot write its source: No space left on device{room}\n"));
}

#[test]
fn extern_follows_c_through_tricky_declarations() {
    // The 5.5 review's cases against a library of my own, its header read with the current folder
    // elsewhere (where a decoy header of the same name is): functions in a struct's field and in
    // a list as the run's first callbacks, read back as themselves; lists of lists copied back in
    // place; one C pointer per V2 function across declarations; a list walked through a struct
    // that points at itself; const through a typedef; an array parameter of pointers; an enum
    // past 32 bits; a header's own `typedef long LONG`; `__extension__ typedef`; an `__asm__`
    // label on a second declaration.
    const HEADER: &str = "struct ops { int (*twice)(int); int base; };
int run_ops(struct ops o, int x);
int run_all(int (**fs)(int), int n, int x);
int sum_rows(int** rows, int n, int m);
void fill_rows(int** rows, int n, int m);
void add_listener(void (*f)(int));
int remove_listener(void (*f)(int));
void fire(int e);
struct node { int v; struct node* next; };
struct node* head(void);
int sum_list(const struct node* n);
typedef const double cdouble;
double sum_d(cdouble* xs, int n);
void get_names(const char* out[], int n);
enum big { BIG_A = 0, BIG_B = 0x100000000 };
struct brec { char c; enum big b; };
struct brec mk_brec(void);
typedef long LONG;
LONG big_long(void);
__extension__ typedef struct { long long quot; long long rem; } pair_t;
pair_t make_pair(long long a, long long b);
int second(void);
int second(void) __asm__(\"second_impl\");
";
    const SOURCE: &str = r#"#include "tricky.h"
int run_ops(struct ops o, int x) { return o.twice(x) + o.base; }
int run_all(int (**fs)(int), int n, int x) { int t = 0; for (int i = 0; i < n; i++) t += fs[i](x); return t; }
int sum_rows(int** rows, int n, int m) { int s = 0; for (int i = 0; i < n; i++) for (int j = 0; j < m; j++) s += rows[i][j]; return s; }
void fill_rows(int** rows, int n, int m) { for (int i = 0; i < n; i++) for (int j = 0; j < m; j++) rows[i][j] = i; }
static void (*listeners[8])(int);
static int n_listeners;
void add_listener(void (*f)(int)) { listeners[n_listeners++] = f; }
int remove_listener(void (*f)(int)) { for (int i = 0; i < n_listeners; i++) if (listeners[i] == f) { listeners[i] = listeners[--n_listeners]; return 1; } return 0; }
void fire(int e) { for (int i = 0; i < n_listeners; i++) listeners[i](e); }
static struct node n3 = {3, 0}, n2 = {2, &n3}, n1 = {1, &n2};
struct node* head(void) { return &n1; }
int sum_list(const struct node* n) { int t = 0; for (; n; n = n->next) t += n->v; return t; }
double sum_d(cdouble* xs, int n) { double s = 0; for (int i = 0; i < n; i++) s += xs[i]; return s; }
void get_names(const char* out[], int n) { const char* names[] = {"ada", "grace"}; for (int i = 0; i < n && i < 2; i++) out[i] = names[i]; }
struct brec mk_brec(void) { struct brec r = {'c', BIG_B}; return r; }
LONG big_long(void) { return 1099511627776L; }
pair_t make_pair(long long a, long long b) { pair_t p = {a, b}; return p; }
int second(void) { return 2; }
"#;
    const USE: &str = r#"extern "tricky" as t {
    #include "tricky.h"
}
print(t.run_ops({twice: x => x * 2, base: 10}, 50))
let fs = [x => x + 1, x => x * 3]
print(t.run_all(fs, 2, 5), fs[0](1))
let rows = [[1, 2], [3, 4]]
print(t.sum_rows(rows, 2, 2), rows)
print(t.sum_rows(rows, 2, 2))
t.fill_rows(rows, 2, 2)
print(rows)
extern "tricky" as again {
    void add_listener(void (*listener)(int));
}
let heard = []
let on = e => { heard.push(e) }
again.add_listener(on)
t.fire(1)
print(t.remove_listener(on))
t.fire(2)
print(heard)
let n = t.head()
let total = 0
while n != null {
    total += n.v
    n = n.next
}
print(total, t.sum_list({v: 1, next: {v: 2, next: null}}))
let xs = [1, 2]
print(t.sum_d(xs, 2), xs)
let names = [null, null]
t.get_names(names, 2)
print(names)
print(t.mk_brec(), t.big_long(), t.make_pair(3, 4), t.second())
"#;
    const WANT: &str = "110
21 2
10 [[1, 2], [3, 4]]
10
[[0, 0], [1, 1]]
1
[1]
6 3
3.0 [1, 2]
[\"ada\", \"grace\"]
{\"c\": 99, \"b\": 4294967296} 1099511627776 {\"quot\": 3, \"rem\": 4} 2
";
    let home = TempHome::new();
    let proj = home.0.join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("tricky.h"), HEADER).unwrap();
    if !build_library(SOURCE, &proj.join("libtricky.so")) {
        return;
    }
    // The current folder (the home) has its own tricky.h: the script's folder's is the one read.
    std::fs::write(home.0.join("tricky.h"), "int decoy(void);\n").unwrap();
    std::fs::write(proj.join("main.v2"), USE).unwrap();
    for run in ["first", "cached"] {
        let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
        assert_eq!((code, stdout.as_str()), (Some(0), WANT), "{run}: {stderr}");
    }
}

#[test]
fn extern_finds_libraries_next_to_the_script_and_by_path() {
    // 16.2: a bare name in the script's folder (with the cwd elsewhere), a path relative to the
    // script, and on Linux the highest-versioned file when only versioned ones are there. Also
    // 16.1: under `as`, a C function named like a dict method wins (`t.keys()`).
    let home = TempHome::new();
    let proj = home.0.join("proj");
    std::fs::create_dir_all(proj.join("sub")).unwrap();
    let lib = proj.join("libv2t.so");
    if !build_library("int v2_twice(int x) { return 2 * x; }\nint keys(void) { return 7; }\n", &lib) {
        return;
    }
    std::fs::copy(&lib, proj.join("sub").join("libv2t.so")).unwrap();
    let script = "extern \"v2t\" as t {\n    int v2_twice(int x);\n    int keys(void);\n}\nprint(t.v2_twice(21), t.keys())\nextern \"./sub/libv2t.so\" as s {\n    int v2_twice(int x);\n}\nprint(s.v2_twice(4))\nextern \"./sub/../libv2t.so\" as u {\n    int v2_twice(int x);\n}\nprint(t.v2_twice == u.v2_twice, t.v2_twice == s.v2_twice)\n";
    std::fs::write(proj.join("main.v2"), script).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    // One library named two ways has one function of each symbol (5.2); the copy in sub/ is
    // another library.
    assert_eq!((code, stdout.as_str()), (Some(0), "42 7\n8\ntrue false\n"), "{stderr}");
    // Only versioned files: the highest version wins (1.10 over 1.2).
    std::fs::remove_file(&lib).unwrap();
    assert!(build_library("int v2_twice(int x) { return 2 * x; }\nint keys(void) { return 12; }\n", &proj.join("libv2t.so.1.2")));
    assert!(build_library("int v2_twice(int x) { return 2 * x; }\nint keys(void) { return 110; }\n", &proj.join("libv2t.so.1.10")));
    std::fs::write(proj.join("main.v2"), "extern \"v2t\" as t {\n    int keys(void);\n}\nprint(t.keys())\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "110\n"), "{stderr}");
}

#[test]
fn an_interrupt_still_writes_what_extern_code_printed() {
    // The review of 2.2: what C's stdio still buffers (stdout a pipe, so fully buffered) reaches
    // the output when the run is interrupted, as V2's own output does (DOCS 15's 130 row, 16.7).
    let src = "extern \"c\" {\n    int puts(const char* s);\n}\nprint(\"1 v2\")\nputs(\"2 c\")\nwrite_file(\"ready\", \"\")\nwhile true { }\n";
    let home = home_with(&[("main.v2", src)]);
    let mut cmd = v2_command(&home.0);
    cmd.arg("main.v2").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn().expect("start v2");
    assert!(wait_until(30, || home.0.join("ready").exists()), "the script never got to its loop");
    interrupt(&child);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("v2 ended after the interrupt");
    assert_interrupted(&out.status, libc::SIGINT, &String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1 v2\n2 c\n");
}

#[test]
fn extern_output_to_a_reader_that_went_away_stops_the_run() {
    // The review of 2.2: a failed flush of C's stdout is stdout's failure, as a print's is (6.5):
    // with the reader gone, a flush on the way (here, sleep) stops the run with 141, and a loop
    // that prints only from C finds out too (a flush every 256 native calls).
    for (name, src) in [
        ("sleeps.v2", "extern \"c\" {\n    int puts(const char* s);\n}\nfor i in 0..300 {\n    puts(\"c line ${i}\")\n    sleep(0.01)\n}\nwrite_file(\"ran_to_end\", \"yes\")\n"),
        ("loops.v2", "extern \"c\" {\n    int puts(const char* s);\n}\nlet n = 0\nwhile n < 100000000 {\n    puts(\"c line\")\n    n += 1\n}\nwrite_file(\"ran_to_end\", \"yes\")\n"),
    ] {
        let home = TempHome::new();
        std::fs::write(home.0.join(name), src).unwrap();
        let mut cmd = v2_command(&home.0);
        cmd.arg(name).current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("start v2");
        let mut stdout = child.stdout.take().unwrap();
        let mut first = [0u8; 6];
        stdout.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"c line", "{name}");
        drop(stdout);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(out.status.code(), Some(141), "{name}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(!home.0.join("ran_to_end").exists(), "{name}: the rest of the script ran");
    }
}

#[test]
fn extern_output_to_a_full_disk_is_reported() {
    // The review of 2.2: C's output that can't be written is said, as V2's own is (6.5).
    let home = home_with(&[("main.v2", "extern \"c\" {\n    int puts(const char* s);\n}\nputs(\"lost to a full disk\")\n")]);
    let (code, stderr) = on_a_full_disk(v2_command(&home.0).arg("main.v2").current_dir(&home.0));
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("v2: cannot write to stdout: No space left on device"), "{stderr}");
}

// ---------------------------------------------------------------------------------------------
// C blocks (INTERNALS ch. 15; ROADMAP 2.3)

/// Every file under `dir`, with its size and modification time.
fn files_under(dir: &Path) -> Vec<(PathBuf, u64, std::time::SystemTime)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let m = e.metadata().unwrap();
            if m.is_dir() {
                stack.push(e.path());
            } else {
                out.push((e.path(), m.len(), m.modified().unwrap()));
            }
        }
    }
    out.sort();
    out
}

const HYPOT3: &str = "@c fastmath {\n    #include <math.h>\n    double hypot3(double x, double y, double z) {\n        return sqrt(x * x + y * y + z * z);\n    }\n    @export { hypot3 }\n}\nimport { hypot3 } from fastmath\nprint(hypot3(1, 2, 2))\n";

#[test]
fn a_cached_c_block_needs_no_compiler_and_a_damaged_one_is_rebuilt() {
    // R20 (INTERNALS 22.3, 15.6, 15.8): DOCS 11.1's hypot3 prints 3.0; a second run (same HOME)
    // changes nothing under ~/.v2/cache/build, and a run with no compiler on PATH still works;
    // a cached library overwritten by 4096 zero bytes is evicted, rebuilt, and works again.
    needs!("c");
    let home = TempHome::new();
    std::fs::write(home.0.join("main.v2"), HYPOT3).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "{stderr}");
    let build = home.0.join(".v2").join("cache").join("build");
    let before = files_under(&build);
    let names: Vec<String> = before.iter().map(|(p, _, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
    assert_eq!(names.len(), 2, "one entry: its library and build.log: {names:?}");
    assert!(names.iter().any(|n| n == "build.log") && names.iter().any(|n| n.starts_with("v2_") && n.ends_with(".so")), "{names:?}");
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "{stderr}");
    assert_eq!(files_under(&build), before, "a cache hit changes nothing");
    let empty = home.0.join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[("PATH", empty.as_os_str())]);
    assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "no compiler, served from the cache: {stderr}");
    let lib = before.iter().map(|(p, _, _)| p).find(|p| p.extension().is_some_and(|e| e == "so")).unwrap();
    std::fs::write(lib, vec![0u8; 4096]).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "rebuilt: {stderr}");
    assert_ne!(std::fs::read(lib).unwrap(), vec![0u8; 4096], "the damaged library was replaced");
    // The review of 2.3: other damage is rebuilt too. A library cut short (dlopen says `cannot
    // read file data`, or maps past the end and dies of SIGBUS); one that loads but lacks V2's
    // symbols (rebuilt and loaded fresh, not the stale image dlopen keeps for that path); an
    // entry whose library is gone, build.log left.
    let good = std::fs::read(lib).unwrap();
    for cut in [0usize, 100, 4000] {
        std::fs::write(lib, &good[..cut]).unwrap();
        let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
        assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "cut to {cut} bytes: {stderr}");
    }
    std::fs::write(home.0.join("other.c"), "int unrelated(void) { return 1; }\n").unwrap();
    let built = Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(lib).arg(home.0.join("other.c")).output().unwrap();
    assert!(built.status.success());
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "no V2 symbols: {stderr}");
    std::fs::remove_file(lib).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "library gone: {stderr}");
    assert!(lib.is_file(), "the entry has its library again");
    std::fs::write(home.0.join("prog.v2"), "print(@c { printf(\"%d\", 6 * 7); })\n").unwrap();
    let (_, stdout, _) = run_in_home(&home.0, &["prog.v2"], &[]);
    assert_eq!(stdout, "42\n");
    let prog = files_under(&build).into_iter().map(|(p, _, _)| p).find(|p| p.file_name().is_some_and(|n| n == "prog")).unwrap();
    std::fs::remove_file(&prog).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["prog.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "42\n"), "program gone: {stderr}");
    // Emptied, execvp would run it as an empty script of /bin/sh: no output, exit 0. One of zeros can't start.
    let damaged = |file: &Path, works: &dyn Fn(&str)| {
        let good = std::fs::read(file).unwrap();
        for (what, bad) in [("emptied", &[][..]), ("cut short", &good[..4000]), ("zeroed", &vec![0; good.len()])] {
            std::fs::write(file, bad).unwrap();
            works(&format!("{} {what}", file.display()));
        }
    };
    damaged(&prog, &|what| assert_eq!(run_in_home(&home.0, &["prog.v2"], &[]), (Some(0), "42\n".into(), String::new()), "{what}"));
    // The program of a `build:` language.
    std::fs::write(home.0.join("own.v2"), "lang own { build: \"cc -x c {file} -o {out}\", ext: \"c\" }\nprint(@own { int puts(const char*); int main(void) { puts(\"43\"); } })\n").unwrap();
    let had = files_under(&build);
    let own = || run_in_home(&home.0, &["own.v2"], &[]);
    assert_eq!(own(), (Some(0), "43\n".into(), String::new()));
    let file = files_under(&build).into_iter().map(|(p, _, _)| p).find(|p| p.ends_with("prog") && had.iter().all(|h| h.0 != *p)).unwrap();
    damaged(&file, &|what| assert_eq!(own(), (Some(0), "43\n".into(), String::new()), "{what}"));
    // An object of `v2 build`'s runtime: the C compiler failed on it at every build. And the block's program, which the
    // built one puts there.
    let built = || build_in(&home.0, &home.0, &["prog.v2"]);
    assert_eq!(built().0, Some(0));
    let other = TempHome::new();
    let run = || run_packed(&home.0.join("prog"), Some(&other.0), &[], &[]);
    assert_eq!(run(), (Some(0), "42\n".into(), String::new()));
    let file = files_under(&other.0.join(".v2/cache/build")).into_iter().map(|(p, _, _)| p).find(|p| p.ends_with("prog")).unwrap();
    damaged(&file, &|what| assert_eq!(run(), (Some(0), "42\n".into(), String::new()), "{what}"));
    let object = files_under(&build).into_iter().map(|(p, _, _)| p).find(|p| p.ends_with("value.o")).unwrap();
    damaged(&object, &|what| {
        let (code, stdout, stderr) = built();
        assert_eq!((code, stdout.as_str()), (Some(0), "built prog (1 file)\n"), "{what}: {stderr}");
    });
}

#[test]
fn a_c_library_builds_in_a_folder_with_a_comma() {
    // The review of 2.3: the rpath to the .v2 folder reaches the linker whole (`-Xlinker`, not
    // `-Wl,`, which splits at commas).
    needs!("c");
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("a,b")).unwrap();
    std::fs::write(home.0.join("a,b").join("main.v2"), HYPOT3).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["a,b/main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "3.0\n"), "{stderr}");
}

#[test]
fn c_blocks_find_files_next_to_the_script_and_the_v2_toml() {
    // R56 (INTERNALS 22.3, 15.6-15.8, 18.1): with the cwd elsewhere, `#include "helper.h"` finds
    // the header beside the .v2 file; `flags = ["-I./inc"]` finds inc/ beside the v2.toml; a block
    // linked through flags against a library built into the .v2 folder loads; after helper.h
    // changes, the next run (same HOME) rebuilds and prints the new value.
    needs!("c");
    let home = TempHome::new();
    let proj = home.0.join("proj");
    std::fs::create_dir_all(proj.join("inc")).unwrap();
    std::fs::write(proj.join("helper.h"), "#define HELPER_VALUE 41\n").unwrap();
    std::fs::write(proj.join("inc").join("extra.h"), "#define EXTRA 1\n").unwrap();
    std::fs::write(proj.join("v2.toml"), "[lang.c]\nflags = [\"-I./inc\", \"-L./\", \"-lv2dep\"]\n").unwrap();
    std::fs::write(proj.join("dep.c"), "int dep_value(void) { return 100; }\n").unwrap();
    let built = Command::new("cc").args(["-shared", "-fPIC", "-o", "libv2dep.so", "dep.c"]).current_dir(&proj).output().unwrap();
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    let script = "@c local {\n    #include \"helper.h\"\n    #include \"extra.h\"\n    int dep_value(void);\n    int value(void) { return HELPER_VALUE + EXTRA + dep_value(); }\n    @export { value }\n}\nimport { value } from local\nprint(value())\n";
    std::fs::write(proj.join("main.v2"), script).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "142\n"), "{stderr}");
    std::fs::write(proj.join("helper.h"), "#define HELPER_VALUE 51\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "152\n"), "a changed local header rebuilds: {stderr}");
    // 15.8: a dependency that's gone is LibraryError with the system's text, not a rebuild.
    std::fs::remove_file(proj.join("libv2dep.so")).unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["proj/main.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("LibraryError: cannot load the library of block 'local': ") && stderr.contains("libv2dep.so"), "{stderr}");
}

/// The .v2 folder is an include directory (DOCS 11.1), but a program in it, as `v2 build string.v2` makes one, isn't the
/// C++ header <string>. The folder's own headers are found, and an error in one names its file.
#[test]
fn a_program_beside_a_cpp_block_isnt_taken_for_a_header() {
    needs!("cpp");
    let src = "@cpp {\n    #include <string>\n    #include <by_name.h>\n    #include \"by_path.h\"\n    #include \"include/one.h\"\n    #include \"../common/far.h\"\n    \
               int size(const std::string& s) { return s.size() + HUNDRED + TEN + ONE + FAR; }\n    const char* where() { return HERE; }\n    @export { size, where }\n}\n\
               import { size, where } from @cpp\ntry { print(size(\"abc\"), where()) } catch e { print(e.data[\"output\"]) }\n";
    // `include/one.h` isn't the one beside the script, and what lies above the folder is found from it, not from V2's.
    let files = [
        ("p/a.v2", src),
        ("p/by_name.h", "#define HUNDRED 100\n"),
        ("p/by_path.h", "#include \"sub/ten.h\"\n#include \"../common/far.h\"\ninline const char* here() { return __FILE__; }\n#define HERE here()\n"),
        ("p/sub/ten.h", "#include \"../by_name.h\"\n#define TEN 10\n"),
        ("p/one.h", "#define ONE 9\n"),
        ("p/include/one.h", "#define ONE 1\n"),
        ("common/far.h", "#pragma once\n#define FAR 1000\n"),
    ];
    let home = home_with(&files);
    let p = home.0.join("p");
    std::fs::copy("/bin/true", p.join("string")).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["p/a.v2"], &[]);
    assert_eq!((code, stdout), (Some(0), format!("1114 {}/by_path.h\n", p.display())), "{stderr}");
    std::fs::write(p.join("by_path.h"), "#error no good\n").unwrap();
    let (_, stdout, stderr) = run_in_home(&home.0, &["p/a.v2"], &[]);
    assert!(stdout.contains(&format!("{}/by_path.h:1:2: error: #error no good\n", p.display())), "{stdout}{stderr}");
}

#[test]
fn the_python_adapter_runs_its_code_from_the_cache() {
    // INTERNALS 14.1 (6.6): py.py's code, compiled at a first start and kept in the owner-only
    // ~/.v2/cache/adapters, runs the later starts; a damaged file there is compiled again and
    // replaced; a cache V2 can't write only costs the compile; `v2 cache clean` takes it.
    use std::os::unix::fs::PermissionsExt;
    needs!("py");
    let src = "@py w {\n    def boom():\n        raise ValueError('x')\n    @export { boom }\n}\nimport { boom } from w\nprint(@py { 1 + 1 })\ntry {\n    boom()\n} catch e {\n    print(e.trace)\n}\n";
    let want = "2\n[\"boom (a.v2:3, in @py w)\", \"a.v2:9\"]\n";
    let (code, stdout, stderr, home) = run_with_files(&[("a.v2", src)], &["a.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), want), "{stderr}");
    let dir = home.0.join(".v2").join("cache").join("adapters");
    let files = || -> Vec<PathBuf> { std::fs::read_dir(&dir).map(|d| d.flatten().map(|e| e.path()).collect()).unwrap_or_default() };
    let found = files();
    assert_eq!(found.len(), 1, "{found:?}");
    let file = found[0].clone();
    let name = file.file_name().unwrap().to_string_lossy().to_string();
    assert!(name.starts_with("py-") && name.ends_with(".code"), "{name}");
    assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    let first = std::fs::read(&file).unwrap();
    // Read back by the next start, which leaves it as it is; its frames name the new run's file.
    let (code, stdout, stderr) = run_in_home(&home.0, &["a.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), want), "{stderr}");
    assert_eq!(std::fs::read(&file).unwrap(), first);
    // Damaged (not marshal data; marshal data that isn't code): compiled again and replaced.
    for damage in [&b"not code"[..], b"i\x05\x00\x00\x00"] {
        std::fs::write(&file, damage).unwrap();
        let (code, stdout, stderr) = run_in_home(&home.0, &["a.v2"], &[]);
        assert_eq!((code, stdout.as_str()), (Some(0), want), "{stderr}");
        let now = std::fs::read(&file).unwrap();
        assert!(now != damage && now.len() > 10_000, "replaced: {} bytes", now.len());
    }
    // A start killed before its rename left its .tmp file: a miss removes it once it is a day
    // old; a younger one may be another start's, still being written.
    let old = dir.join(format!("{name}.1.tmp"));
    let young = dir.join(format!("{name}.2.tmp"));
    std::fs::write(&old, "part").unwrap();
    std::fs::write(&young, "part").unwrap();
    let aged = std::time::SystemTime::now() - Duration::from_secs(2 * 86_400);
    std::fs::File::options().write(true).open(&old).unwrap().set_modified(aged).unwrap();
    std::fs::remove_file(&file).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["a.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), want), "{stderr}");
    assert!(file.exists() && !old.exists() && young.exists(), "{:?}", files());
    std::fs::remove_file(&young).unwrap();
    // A cache it can't write: compiled at each start, nothing written, the run the same.
    std::fs::remove_file(&file).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["a.v2"], &[]);
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!((code, stdout.as_str()), (Some(0), want), "{stderr}");
    assert_eq!(files(), Vec::<PathBuf>::new());
    // `v2 cache clean` takes the folder with the rest.
    ok(run_in_home(&home.0, &["a.v2"], &[]));
    ok(run_in_home(&home.0, &["cache", "clean"], &[]));
    assert!(!dir.exists(), "the adapters folder goes");
}

#[test]
fn the_python_adapters_cache_follows_each_run() {
    // INTERNALS 14.1 (6.6's review): a cached file per optimization level and column ranges; its
    // name in boot.py's text (escaped, whatever the home is called), never in the environment;
    // nothing cached with no usable home; __file__ as Python made it.
    needs!("py");
    let base = TempHome::new();
    let home = base.0.join("h\"o\\me");
    std::fs::create_dir(&home).unwrap();
    // Each start runs the code its own flags make, whichever run filled the cache first:
    // docstrings gone only under -OO, columns only without -X no_debug_ranges. (Python takes
    // the columns out of code it loads without them, so a run without them goes first.)
    let flags = "print(@py {\n    import sys, __main__\n    def flat(code):\n        p = getattr(code, \"co_positions\", None)\n        return bool(p) and all(x[2] is None for x in p())\n    own = [v.__code__ for v in vars(__main__).values() if getattr(getattr(v, \"__code__\", None), \"co_filename\", None) == __main__.__file__]\n    [sys.flags.optimize, (V2Error.__doc__ is None) == (sys.flags.optimize >= 2), len(own) > 10 and flat(own[0]) == flat((lambda: 0).__code__)]\n})\n";
    std::fs::write(home.join("flags.v2"), flags).unwrap();
    let runs = [(Some(("PYTHONNODEBUGRANGES", "1")), "[0, true, true]\n"), (None, "[0, true, true]\n"), (Some(("PYTHONOPTIMIZE", "2")), "[2, true, true]\n"), (None, "[0, true, true]\n")];
    for (var, want) in runs {
        let env: Vec<(&str, &std::ffi::OsStr)> = var.iter().map(|(k, v)| (*k, std::ffi::OsStr::new(v))).collect();
        let (code, stdout, stderr) = run_in_home(&home, &["flags.v2"], &env);
        assert_eq!((code, stdout.as_str()), (Some(0), want), "{var:?}: {stderr}");
    }
    let names: Vec<String> = std::fs::read_dir(home.join(".v2/cache/adapters")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    assert!(names.iter().any(|n| n.ends_with("-opt2.code")), "{names:?}");
    assert!(names.iter().any(|n| n.starts_with("py-") && !n.contains("-opt") && !n.contains("-noranges")), "{names:?}");
    // Code that runs before boot.py (sitecustomize) sees no name, and a V2_PY_CODE of the
    // user's own reaches the blocks as it is.
    let sc = base.0.join("sc");
    std::fs::create_dir(&sc).unwrap();
    std::fs::write(sc.join("sitecustomize.py"), "import os\nSAW = os.environ.get(\"V2_PY_CODE\")\n").unwrap();
    std::fs::write(home.join("env.v2"), "print(@py {\n    import os, sitecustomize\n    [sitecustomize.SAW, os.environ.get(\"V2_PY_CODE\")]\n})\n").unwrap();
    let path = ("PYTHONPATH", sc.as_os_str());
    let (code, stdout, stderr) = run_in_home(&home, &["env.v2"], &[path]);
    assert_eq!((code, stdout.as_str()), (Some(0), "[null, null]\n"), "{stderr}");
    let mine = ("V2_PY_CODE", std::ffi::OsStr::new("mine"));
    let (code, stdout, stderr) = run_in_home(&home, &["env.v2"], &[path, mine]);
    assert_eq!((code, stdout.as_str()), (Some(0), "[\"mine\", \"mine\"]\n"), "{stderr}");
    // No usable home: nothing cached, and nothing written where the run is.
    let not_a_folder = base.0.join("file");
    std::fs::write(&not_a_folder, "").unwrap();
    let no_home = ("HOME", not_a_folder.as_os_str());
    let listing = || -> Vec<PathBuf> { std::fs::read_dir(&home).unwrap().flatten().map(|e| e.path()).collect() };
    let before = listing();
    let (code, stdout, stderr) = run_in_home(&home, &["env.v2"], &[path, mine, no_home]);
    assert_eq!((code, stdout.as_str()), (Some(0), "[\"mine\", \"mine\"]\n"), "{stderr}");
    assert_eq!(listing(), before);
    // A temp path through a link and "..": py.py is where the kernel finds it, both compiled
    // (no home) and from the cache.
    let real = base.0.join("real");
    std::fs::create_dir_all(real.join("sub")).unwrap();
    std::fs::create_dir_all(real.join("tmp")).unwrap();
    std::os::unix::fs::symlink(real.join("sub"), base.0.join("link")).unwrap();
    let tmp = base.0.join("link").join("..").join("tmp");
    std::fs::write(home.join("file.v2"), "print(@py {\n    import os, __main__\n    [os.path.exists(__main__.__file__), \"/link/../tmp/\" in __main__.__file__]\n})\n").unwrap();
    for env in [vec![("TMPDIR", tmp.as_os_str()), no_home], vec![("TMPDIR", tmp.as_os_str())]] {
        let (code, stdout, stderr) = run_in_home(&home, &["file.v2"], &env);
        assert_eq!((code, stdout.as_str()), (Some(0), "[true, true]\n"), "{env:?}: {stderr}");
    }
}

#[test]
fn cache_clean_empties_the_cache() {
    // INTERNALS 19.4: everything under ~/.v2/cache goes, entry by entry; exit 0; without a home
    // folder, exit 2.
    let home = TempHome::new();
    let cache = home.0.join(".v2").join("cache");
    std::fs::create_dir_all(cache.join("build").join("0123abcd")).unwrap();
    std::fs::write(cache.join("build").join("0123abcd").join("build.log"), "x").unwrap();
    std::fs::write(cache.join("toolchains.json"), "{}").unwrap();
    let stdout = ok(run_in_home(&home.0, &["cache", "clean"], &[])).0;
    assert_eq!(stdout, format!("v2: cache clean: removed 2 entries from {}\n", cache.display()));
    assert_eq!(names_in(&cache), Vec::<String>::new(), "nothing left");
    let (code, _, stderr) = run_in_home(&home.0, &["cache", "clean"], &[("HOME", std::ffi::OsStr::new(""))]);
    assert_eq!(code, Some(2), "{stderr}");
}

// ---------------------------------------------------------------------------------------------
// Rust blocks (INTERNALS ch. 15; ROADMAP 2.5)

const RUST_ONE: &str = "@rust one {\n    fn one() -> i32 { 1 }\n    @export { one }\n}\nimport { one } from one\nprint(one())\n";

#[test]
fn a_rust_command_with_more_words_builds_with_the_rustc_it_picks() {
    // The review of 2.5: `[lang.rust] program` may be a launcher with words of its own
    // (`env rustc`, `rustup run stable rustc`, `rustc +stable`); a build asks it for the sysroot
    // and compiles with that toolchain's rustc alone (7.6).
    needs!("rust");
    let toml = "[lang.rust]\nprogram = [\"/usr/bin/env\", \"rustc\"]\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("v2.toml", toml), ("main.v2", RUST_ONE)], &["main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "1\n"), "{stderr}");
}

#[test]
fn a_project_module_named_like_one_of_pythons_stays_the_projects() {
    // What V2 loads for an error's text (INTERNALS 14.3) is Python's own, and a block's later import is the project's.
    needs!("py");
    let script = "try { @py { totl } } catch e { print(e.message) }\n@py { import token, textwrap, linecache; print(token.WHOSE, textwrap.WHOSE, linecache.WHOSE) }\ntry { @py { totl } } catch e { print(e.message) }\n";
    let own = "print('loaded')\nWHOSE = 'mine'\n";
    let (code, stdout, stderr, _home) = run_with_files(&[("main.v2", script), ("token.py", own), ("textwrap.py", own), ("linecache.py", own)], &["main.v2"]);
    assert_eq!((code, &*stdout), (Some(0), "name 'totl' is not defined\nloaded\nloaded\nloaded\nmine mine mine\nname 'totl' is not defined\n"), "{stderr}");
    // Those that a block imported before the first error stand aside while V2 loads Python's.
    let said = |import: &str| format!("func said() {{ try {{ @py {{ \"a\".uper() }} }} catch e {{ return e.message }} }}\n@py {{ {import} }}\nlet first = said()\n@py {{ import token, textwrap, traceback; print(token.WHOSE, textwrap.WHOSE, traceback.WHOSE) }}\nprint(first)\nprint(said() == first)\n");
    let files = [("none.v2", &*said("pass")), ("all.v2", &said("import token, traceback")), ("token.py", own), ("textwrap.py", own), ("traceback.py", own)];
    let mut told = Vec::new();
    for script in ["none.v2", "all.v2"] {
        let (code, stdout, stderr, _home) = run_with_files(&files, &[script]);
        assert_eq!(code, Some(0), "{stderr}");
        told.push(stdout);
    }
    assert_eq!(told[0], told[1]);
    assert!(told[0].starts_with("loaded\nloaded\nloaded\nmine mine mine\n'str' object has no attribute 'uper'") && told[0].ends_with("\ntrue\n"), "{}", told[0]);
}

#[test]
fn what_star_leaves_out_is_known_from_the_cache_too() {
    // 15.4: the library holds the names that only its compiler refused; a later start compiles nothing and says the same.
    needs!("cpp", "rust");
    let refused = "@cpp c {\n    struct Once { int v; explicit Once(const Once&) = default; };\n    int given(Once o) { return o.v; }\n    @export { * }\n}\n@rust r {\n    #[test]\n    fn given() {}\n    @export { * }\n}\n";
    let home = home_with(&[("a.v2", &format!("{refused}for block in [1, 2] {{\n    try {{\n        if block == 1 {{ import {{ given }} from c }} else {{ import {{ given }} from r }}\n    }} catch e {{ print(e.message) }}\n}}\n"))]);
    let first = ok(run_in_home(&home.0, &["a.v2"], &[])).0;
    assert_eq!(first.matches("in its generated wrapper").count(), 2, "{first}");
    let build = home.0.join(".v2/cache/build");
    let before = files_under(&build);
    assert_eq!(ok(run_in_home(&home.0, &["a.v2"], &[])).0, first);
    assert_eq!(files_under(&build), before, "a cache hit changes nothing");
}

#[test]
fn a_rust_edition_in_the_flags_is_the_only_one() {
    // 15.7: rustc takes one `--edition`, and with crates it is Cargo.toml's. A trait object without `dyn` needs one before
    // 2021; `Future` is in the prelude of 2024, which also wants V2's own attributes `unsafe` (15.4). An integer wraps,
    // unless a flag says otherwise (DOCS 11.7).
    needs!("rust");
    let home = TempHome::new();
    let ok = |program: &str, args: &[&str]| program_command(Path::new(program), &home.0).args(args).output().is_ok_and(|o| o.status.success());
    let with_crates = ok("cargo", &["--version"]);
    let run = |flags: &str, body: &str| {
        let toml = format!("[lang.rust]\nflags = [{flags}]\n");
        let of = |line: &str| format!("try {{\n    @rust e {{\n        {line}\n        {body}\n        fn twice(x: i32) -> Vec<i32> {{ vec![x * 2] }}\n        @export {{ twice }}\n    }}\n    import {{ twice }} from e\n    print(twice(1), twice(2_000_000_000))\n}} catch e {{\n    print(e.type, e.line, e.message)\n}}\n");
        let files = [("v2.toml", &*toml), ("one.v2", &of("")), ("two.v2", &of("// crate: mylib = { path = \"./mylib\" }")), ("mylib/Cargo.toml", "[package]\nname = \"mylib\"\nversion = \"0.1.0\"\n"), ("mylib/src/lib.rs", "")];
        let mut out = Vec::new();
        for script in if with_crates { &["one.v2", "two.v2"][..] } else { &["one.v2"] } {
            let (code, stdout, stderr, _home) = run_with_files(&files, &[script]);
            assert_eq!(code, Some(0), "{flags} {script}: {stderr}");
            out.push(stdout);
        }
        out.dedup();
        out.join("and ")
    };
    let old = "fn _shown(x: &std::fmt::Display) -> String { x.to_string() }";
    assert!(run("", old).starts_with("BuildError "), "it needs an older edition");
    assert_eq!(run("\"--edition=2018\"", old), "[2] [-294967296]\n");
    assert_eq!(run("\"--edition\", \"2018\", \"-C\", \"overflow-checks=on\"", old), "ForeignError 5 attempt to multiply with overflow\n");
    if ok("rustc", &["--edition=2024", "--print=sysroot"]) {
        assert_eq!(run("\"--edition=2024\"", "fn _wait<F: Future>(_: F) {}"), "[2] [-294967296]\n");
    }
    // cargo's reason stands below its error.
    let none = run("\"--edition=2020\"", "");
    assert!(none.starts_with("BuildError ") && (!with_crates || none.contains("Cargo.toml`: ") && none.contains("2020")), "{none}");
}

#[test]
fn a_rust_toolchain_the_folder_picks_is_judged_by_its_own_target() {
    // The review of 2.5 (7.6): rustup's proxy answers for whatever toolchain a folder picks, so
    // it isn't probe-cached; a folder whose rust-toolchain.toml picks a toolchain for another
    // target is LangNotFoundError, also after a run elsewhere found rustc usable.
    needs!("rust");
    let proxy = Command::new("rustup").arg("--version").output();
    if !proxy.is_ok_and(|o| o.status.success()) {
        let _ = writeln!(std::io::stderr(), "SKIP a_rust_toolchain_the_folder_picks_is_judged_by_its_own_target (no rustup)");
        return;
    }
    let home = TempHome::new();
    let fake = home.0.join("faketc");
    std::fs::create_dir_all(fake.join("bin")).unwrap();
    let script = "#!/bin/sh\ncase \"$*\" in\n  *-vV*) printf 'rustc 1.80.0 (fake)\\nbinary: rustc\\nhost: i686-unknown-linux-gnu\\nrelease: 1.80.0\\n' ;;\n  *sysroot*) cd \"$(dirname \"$0\")/..\" && pwd ;;\n  *) echo 'the fake rustc built something' >&2; exit 1 ;;\nesac\n";
    std::fs::write(fake.join("bin").join("rustc"), script).unwrap();
    executable(fake.join("bin").join("rustc"));
    std::fs::create_dir_all(home.0.join("pinned")).unwrap();
    std::fs::write(home.0.join("pinned").join("rust-toolchain.toml"), format!("[toolchain]\npath = \"{}\"\n", fake.display())).unwrap();
    std::fs::write(home.0.join("a.v2"), RUST_ONE).unwrap();
    std::fs::write(home.0.join("pinned").join("b.v2"), RUST_ONE.replace("1 }", "2 }")).unwrap();
    // cargo, run through rustup, sets RUSTUP_TOOLCHAIN, which would win over the folder's file.
    let (code, stdout, stderr) = finish(v2_command(&home.0).arg("a.v2").current_dir(&home.0).env_remove("RUSTUP_TOOLCHAIN"));
    assert_eq!((code, stdout.as_str()), (Some(0), "1\n"), "{stderr}");
    let (code, _, stderr) = finish(v2_command(&home.0).arg("b.v2").current_dir(home.0.join("pinned")).env_remove("RUSTUP_TOOLCHAIN"));
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("targets i686-unknown-linux-gnu but V2 is "), "{stderr}");
    assert!(!stderr.contains("the fake rustc built something"), "{stderr}");
}

#[test]
fn compiled_output_to_a_reader_that_went_away_stops_the_run() {
    // The review of 2.5: a Rust export's println! into a closed pipe (it panics, as V2 ignores
    // SIGPIPE) and a C export's printf there stop the run quietly with 141, as V2's own print does.
    // The review of the native call path (2026-12-03): so does a C++ export writing through a
    // std::cout unsynced from C's stdout, whose failure only its badbit shows (15.4's
    // `int __v2_flush`), and Go, whose writes there fail with EPIPE (6.3's review), says nothing.
    for (tag, src) in [
        ("cpp", "@cpp out {\n    #include <iostream>\n    void unsync() { std::ios::sync_with_stdio(false); }\n    void line(long long i) { std::cout << \"compiled line \" << i << \"\\n\"; }\n    @export { unsync, line }\n}\nimport { unsync, line } from out\nunsync()\nfor i in range(2000000) {\n    line(i)\n}\nwrite_file(\"ran_to_end\", \"yes\")\n"),
        ("rust", "@rust out {\n    fn line(i: i64) { println!(\"compiled line {}\", i); }\n    @export { line }\n}\nimport { line } from out\nfor i in range(200000) {\n    line(i)\n}\nwrite_file(\"ran_to_end\", \"yes\")\n"),
        ("c", "@c out {\n    void line(long long i) { printf(\"compiled line %lld\\n\", i); }\n    @export { line }\n}\nimport { line } from out\nfor i in range(200000) {\n    line(i)\n}\nwrite_file(\"ran_to_end\", \"yes\")\n"),
        ("go", "@go out {\n    import \"fmt\"\n    func line(i int) { fmt.Println(\"compiled line\", i) }\n    @export { line }\n}\nimport { line } from out\nfor i in range(200000) {\n    line(i)\n}\nwrite_file(\"ran_to_end\", \"yes\")\n"),
    ] {
        if !needs(tag) {
            continue;
        }
        let home = TempHome::new();
        std::fs::write(home.0.join("main.v2"), src).unwrap();
        let mut cmd = v2_command(&home.0);
        cmd.arg("main.v2").current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("start v2");
        let mut stdout = child.stdout.take().unwrap();
        let mut first = [0u8; 13];
        stdout.read_exact(&mut first).unwrap();
        assert_eq!(&first, b"compiled line", "{tag}");
        drop(stdout);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap_or_else(|e| panic!("{tag}: {e}"));
        assert_eq!(out.status.code(), Some(141), "{tag}: {}", String::from_utf8_lossy(&out.stderr));
        assert!(tag != "go" || out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
        assert!(!home.0.join("ran_to_end").exists(), "{tag}: the rest of the script ran");
    }
}

#[test]
fn doctor_names_rust_when_rustc_is_broken() {
    // The review of 2.5: a rustc on PATH that doesn't run gets a fix line about Rust (19.2).
    let home = TempHome::new();
    let bin = home.0.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("rustc"), "#!/bin/sh\necho 'rustc: error while loading shared libraries: libLLVM.so.99: cannot open shared object file' >&2\nexit 127\n").unwrap();
    executable(bin.join("rustc"));
    let path = bin.clone().into_os_string();
    let stdout = ok(run_in_home(&home.0, &["doctor"], &[("PATH", path.as_os_str())])).0;
    let line = stdout.lines().find(|l| l.trim_start().starts_with("rust: fix: ")).unwrap_or_else(|| panic!("{stdout}"));
    assert!(!line.contains("Node.js"), "{line}");
}

// ---------------------------------------------------------------------------------------------
// Phase 2's sweep (ROADMAP 2.7): ch. 21's compiled and native rows not covered above

#[test]
fn a_c_block_with_no_compiler_on_a_cache_miss_is_engine_not_found() {
    // ch. 21, Setup: no usable toolchain when the cache has no entry is LangNotFoundError, exit 3
    // when uncaught (7.4, 7.8, 15.1).
    needs!("c");
    let home = TempHome::new();
    let empty = home.0.join("empty-path");
    std::fs::create_dir_all(&empty).unwrap();
    std::fs::write(home.0.join("caught.v2"), "try {\n    @c k {\n        int one(void) { return 1; }\n        @export { one }\n    }\n} catch e {\n    print(e.type)\n}\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["caught.v2"], &[("PATH", empty.as_os_str())]);
    assert_eq!((code, stdout.as_str()), (Some(0), "LangNotFoundError\n"), "{stderr}");
    std::fs::write(home.0.join("main.v2"), HYPOT3).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[("PATH", empty.as_os_str())]);
    assert_eq!((code, stdout.as_str()), (Some(3), ""), "{stderr}");
    assert!(stderr.contains("LangNotFoundError: language 'c' (C)"), "{stderr}");
    assert!(!home.0.join(".v2").join("cache").join("build").exists() || files_under(&home.0.join(".v2").join("cache").join("build")).is_empty(), "nothing cached");
}

#[test]
fn native_code_calling_exit_ends_v2_and_its_workers() {
    // ch. 21, Calls and values: native code calling exit() ends the process without V2's
    // shutdown, with that code, and the workers stop with it (16.7, 8.3).
    needs!("c", "py");
    let src = "@py {\n    import os\n    print(os.getpid(), flush=True)\n}\n@c k {\n    #include <stdlib.h>\n    void quit(void) { exit(7); }\n    @export { quit }\n}\nimport { quit } from k\ntry {\n    quit()\n} finally {\n    print(\"finally ran\")\n}\n";
    let home = home_with(&[("main.v2", src)]);
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!(code, Some(7), "{stdout}{stderr}");
    assert!(!stdout.contains("finally ran"), "{stdout}");
    let pid: u32 = stdout.trim().parse().unwrap_or_else(|_| panic!("the worker's pid: {stdout}"));
    assert!(wait_until(5, || !running(pid)), "the Python worker {pid} outlived v2");
}

#[test]
fn a_compiled_program_past_its_call_timeout_is_stopped_with_its_tree() {
    // ch. 21, Calls and values: a compiled program past [lang.c] call_timeout is
    // TimeoutError, and its process tree is killed (8.5, 17.3).
    needs!("c");
    let src = "try {\n    @c {\n        #include <unistd.h>\n        if (fork() == 0) {\n            FILE* f = fopen(\"child.pid\", \"w\");\n            fprintf(f, \"%d\", getpid());\n            fclose(f);\n            sleep(60);\n            return 0;\n        }\n        sleep(60);\n    }\n} catch e {\n    print(e.type)\n}\n";
    let start = Instant::now();
    let (code, stdout, stderr, home) = run_with_files(&[("v2.toml", "[lang.c]\ncall_timeout = 2\n"), ("main.v2", src)], &["main.v2"]);
    assert_eq!((code, stdout.as_str()), (Some(0), "TimeoutError\n"), "{stderr}");
    assert!(start.elapsed() < Duration::from_secs(40), "stopped at its timeout, not after the sleep");
    let pid: u32 = std::fs::read_to_string(home.0.join("child.pid")).expect("the program's child wrote its pid").trim().parse().unwrap();
    assert!(wait_until(5, || !running(pid)), "the program's child {pid} outlived the timeout");
}

#[test]
fn a_cached_library_missing_a_dependency_fails_at_once_without_a_rebuild() {
    // ch. 21, Build: a cached library that can't load for another cause than damage (a library
    // it links to is gone) is LibraryError at once; the entry stays, and works again once the
    // dependency is back (15.8).
    needs!("c");
    let home = home_with(&[("dep.c", "int dep_value(void) { return 41; }\n")]);
    let dep = home.0.join("libv2dep.so");
    let built = Command::new("cc").args(["-shared", "-fPIC", "-o"]).arg(&dep).arg(home.0.join("dep.c")).output().unwrap();
    assert!(built.status.success(), "{}", String::from_utf8_lossy(&built.stderr));
    std::fs::write(home.0.join("v2.toml"), "[lang.c]\nflags = [\"-L./\", \"-lv2dep\"]\n").unwrap();
    std::fs::write(home.0.join("main.v2"), "@c k {\n    int dep_value(void);\n    int next(void) { return dep_value() + 1; }\n    @export { next }\n}\nimport { next } from k\nprint(next())\n").unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "42\n"), "{stderr}");
    let build = home.0.join(".v2").join("cache").join("build");
    let before = files_under(&build);
    let kept = home.0.join("kept.so");
    std::fs::rename(&dep, &kept).unwrap();
    let (code, _, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("LibraryError: cannot load the library of block 'k'") && stderr.contains("libv2dep.so"), "{stderr}");
    assert_eq!(files_under(&build), before, "not evicted, not rebuilt");
    std::fs::rename(&kept, &dep).unwrap();
    let (code, stdout, stderr) = run_in_home(&home.0, &["main.v2"], &[]);
    assert_eq!((code, stdout.as_str()), (Some(0), "42\n"), "{stderr}");
}

#[test]
fn an_uncaught_build_error_lists_its_other_diagnostics_once() {
    // INTERNALS 2.4 and 15.7: the message gives the first error; the list after the excerpt has
    // the rest (here gcc's note), never the first again.
    needs!("c");
    let src = "@c fast {\n    double hyp(double x, double y) {\n        return x * x + y * yy;\n    }\n    @export { hyp }\n}\nimport { hyp } from fast\nprint(hyp(3, 4))\n";
    let (code, _, stderr, _home) = run_with_files(&[("main.v2", src)], &["main.v2"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.starts_with("main.v2:3:28: BuildError: block 'fast' failed to compile: 'yy' undeclared"), "{stderr}");
    assert_eq!(stderr.matches("'yy' undeclared").count(), 1, "{stderr}");
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_VM_DUMP and V2_TEST_NO_JIT switches exist in debug builds only")]
fn functions_run_as_machine_code() {
    // INTERNALS 5.13: every function gets machine code (the debug dump says so), whether its ops
    // have fast paths (ints, calls, builtins) or are the VM's own code (methods, f-strings), and
    // V2_TEST_NO_JIT makes none; the results are the same.
    let src = "func sq(x) {\n    return x * x\n}\nfunc sum(n) {\n    let s = 0\n    for i in 0..n {\n        s += sq(i) % 7\n    }\n    return s\n}\nfunc words(n) {\n    let s = 0\n    for i in 0..n {\n        s += len(\"ab\")\n    }\n    return s\n}\nfunc shout(n) {\n    let out = \"\"\n    for i in 0..n {\n        out = \"${out.trim()}${\"ab\".upper()}\".lower()\n    }\n    return out\n}\nprint(sum(10), words(3), shout(2))\n";
    let heads = |err: &str| -> Vec<(String, bool)> {
        err.lines().filter_map(|l| l.strip_prefix("vm: ")).map(|l| (l.split(' ').next().unwrap().to_string(), l.ends_with(", machine code"))).collect()
    };
    let named = |v: &[(&str, bool)]| -> Vec<(String, bool)> { v.iter().map(|&(n, m)| (n.to_string(), m)).collect() };
    let (code, out, err, _h) = run_with_files_env(&[("m.v2", src)], &["m.v2"], &[("V2_TEST_VM_DUMP", "1")]);
    assert_eq!((code, out.as_str()), (Some(0), "19 6 abab\n"), "{err}");
    assert_eq!(heads(&err), named(&[("sum", true), ("sq", true), ("words", true), ("shout", true)]), "{err}");
    let (code, out, err, _h) = run_with_files_env(&[("m.v2", src)], &["m.v2"], &[("V2_TEST_VM_DUMP", "1"), ("V2_TEST_NO_JIT", "1")]);
    assert_eq!((code, out.as_str()), (Some(0), "19 6 abab\n"), "{err}");
    assert_eq!(heads(&err), named(&[("sum", false), ("sq", false), ("words", false), ("shout", false)]), "{err}");
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_JIT_ALL switch exists in debug builds only")]
fn every_code_as_machine_code_does_what_the_vm_does() {
    // INTERNALS 5.13: whatever its ops weigh, code run as machine code (V2_TEST_JIT_ALL) runs each
    // op the VM's way, its own stencil or the VM's code for it: the machine code tests' output.
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/host/functions");
    for name in ["machine_code", "machine_calls", "machine_values", "machine_data", "machine_fields", "machine_text", "closure_names"] {
        let out = Command::new(BIN).arg(format!("{name}.v2")).current_dir(&dir).env("V2_TEST_JIT_ALL", "1").output().expect("v2 runs");
        let want = std::fs::read_to_string(dir.join(format!("{name}.out"))).expect("the test's output");
        assert_eq!((out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned()), (Some(0), want), "{name}: {}", String::from_utf8_lossy(&out.stderr));
    }
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_NO_VM, V2_TEST_NO_JIT and V2_TEST_JIT_ALL switches exist in debug builds only")]
fn the_recursion_limit_is_the_same_however_the_code_runs() {
    // INTERNALS 5.9: the walker, the VM and machine code stop at the same call. (The walker's calls use V2's own stack,
    // which a debug build fills after some 4,000 of them.)
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/host/recursion_limit");
    for (switch, tests) in [("V2_TEST_NO_VM", &["one", "fifty"][..]), ("V2_TEST_NO_JIT", &["one", "fifty", "hundred_thousand"]), ("V2_TEST_JIT_ALL", &["one", "fifty", "hundred_thousand"])] {
        for name in tests {
            let dir = dir.join(name);
            let (code, stdout, stderr) = finish(Command::new(BIN).arg(format!("{name}.v2")).current_dir(&dir).env(switch, "1"));
            let want = std::fs::read_to_string(dir.join(format!("{name}.out"))).expect("the test's output");
            assert_eq!((code, stdout), (Some(0), want), "{switch} {name}: {stderr}");
        }
    }
}

#[test]
#[cfg_attr(not(debug_assertions), ignore = "the V2_TEST_PANIC_STEP trigger exists in debug builds only")]
fn a_panic_under_machine_code_exits_101() {
    // INTERNALS 6.5: a panic is one line and exit 101, never an abort, also when it happens in a
    // Rust helper machine code called (5.13), which it can't unwind through: the helper keeps it
    // and it is resumed once machine code has left. Here the VM's code for `[s]` panics.
    let src = "func f(n) {\n    let s = 0\n    for i in 0..n {\n        s += i\n    }\n    return [s]\n}\nprint(f(3))\n";
    let (code, out, err, _h) = run_with_files_env(&[("m.v2", src)], &["m.v2"], &[("V2_TEST_PANIC_STEP", "1")]);
    assert_eq!((code, out.as_str()), (Some(101), ""), "{err}");
    assert!(err.starts_with("v2: internal error: V2_TEST_PANIC_STEP is set (") && err.lines().count() == 1, "{err:?}");
    // A panic in a helper whose slow path is the VM's code for the op (a call's preparation) leaves
    // machine code at once too: the op doesn't run again, nor does anything after it.
    let src = "func g(n) { return n }\nfunc f(n) {\n    let s = 0\n    for i in 0..n {\n        s += g(i)\n    }\n    print(\"after\")\n    return s\n}\nprint(f(3))\n";
    let (code, out, err, _h) = run_with_files_env(&[("m.v2", src)], &["m.v2"], &[("V2_TEST_PANIC_STEP", "prep")]);
    assert_eq!((code, out.as_str()), (Some(101), ""), "{err}");
    assert!(err.starts_with("v2: internal error: V2_TEST_PANIC_STEP is set (") && err.lines().count() == 1, "{err:?}");
}

// ---------------------------------------------------------------------------------------------
// `v2 build` (DOCS 15.1, INTERNALS 19.5, ch. 23)

/// A program written to `path` by a process of its own. One that this process wrote can't always be
/// started: what another test starts meanwhile has the file open for writing too, until its
/// `exec`, and the kernel runs no such file ("Text file busy").
fn write_program(path: &Path, bytes: &[u8]) {
    let mut sh = Command::new("sh").args(["-c", "cat > \"$0\" && chmod 755 \"$0\""]).arg(path).stdin(Stdio::piped()).spawn().unwrap();
    sh.stdin.take().unwrap().write_all(bytes).unwrap();
    assert!(sh.wait().unwrap().success(), "write {}", path.display());
}

/// The program `v2 build` made in `home`, run there: exit code, stdout, stderr.
#[track_caller]
fn run_built(home: &TempHome, program: &str, args: &[&str]) -> (Option<i32>, String, String) {
    finish(program_command(&home.0.join(program), &home.0).args(args).current_dir(&home.0))
}

/// 18.1: a relative HOME is read from the current folder, once: the build cache's paths reach a C
/// compiler and a linker that run in other folders (9.6's review found `v2 build` exiting 101).
#[test]
fn a_relative_home_is_read_from_the_current_folder() {
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("rel")).unwrap();
    std::fs::write(home.0.join("hello.v2"), "print(\"hi\")\n").unwrap();
    ok(run_in_home(&home.0, &["build", "hello.v2"], &[("HOME", "rel".as_ref())]));
    assert!(home.0.join("rel/.v2/cache/build").is_dir());
    assert_eq!(run_built(&home, "hello", &[]), (Some(0), "hi\n".to_string(), String::new()));
}

/// A built program's streams as the run's (6.5, 5.10): a failed write to stdout is the print's
/// IOError, one to stderr too; held output reaches a pipe once 100 ms old while the program
/// computes; a stop signal ignored when it starts stays ignored.
#[test]
fn built_programs_keep_the_runs_streams() {
    let full = || std::fs::OpenOptions::new().write(true).open("/dev/full").expect("/dev/full");
    let src = "try {\n    for i in 0..20000 { print(\"line\", i) }\n} catch e { print(e.message, stderr: true) }\ntry { print(\"x\", stderr: true) } catch e { print(e.type, e.message) }\nprint(\"after\", stderr: true)\n";
    let (code, _, err, home) = run_with_files(&[("p.v2", src)], &["build", "p.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let run = |mut cmd: Command, out: std::fs::File, err: std::fs::File| {
        cmd.current_dir(&home.0).stdin(Stdio::null()).stdout(out).stderr(err);
        let mut child = cmd.spawn().unwrap();
        child.wait().unwrap().code()
    };
    // stdout full: the loop's print raises, the message goes to stderr.
    let (out_b, out_r) = (home.0.join("built.err"), home.0.join("ran.err"));
    let mut ran = v2_command(&home.0);
    ran.arg("p.v2");
    let built_code = run(program_command(&home.0.join("p"), &home.0), full(), std::fs::File::create(&out_b).unwrap());
    let ran_code = run(ran, full(), std::fs::File::create(&out_r).unwrap());
    let (b, r) = (std::fs::read_to_string(&out_b).unwrap(), std::fs::read_to_string(&out_r).unwrap());
    assert_eq!((built_code, b.as_str()), (Some(0), "cannot write to stdout: No space left on device\nx\nafter\n"), "{r}");
    assert_eq!((built_code, &b), (ran_code, &r));
    // stderr full: print(stderr: true) raises, caught, said on stdout.
    let (so_b, so_r) = (home.0.join("built.out"), home.0.join("ran.out"));
    let mut ran = v2_command(&home.0);
    ran.arg("p.v2");
    let built_code = run(program_command(&home.0.join("p"), &home.0), std::fs::File::create(&so_b).unwrap(), full());
    let ran_code = run(ran, std::fs::File::create(&so_r).unwrap(), full());
    let (b, r) = (std::fs::read_to_string(&so_b).unwrap(), std::fs::read_to_string(&so_r).unwrap());
    assert!(b.ends_with("IOError cannot write to stderr: No space left on device\n"), "{b:?}");
    assert_eq!((built_code, &b), (ran_code, &r));
    // Held output reaches a pipe while the program computes.
    let src = "print(\"a\")\nprint(\"b\")\nlet t = time()\nwhile time() - t < 1.5 { }\nprint(\"c\")\n";
    let (code, _, err, home) = run_with_files(&[("q.v2", src)], &["build", "q.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let mut cmd = program_command(&home.0.join("q"), &home.0);
    cmd.current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut pipe = child.stdout.take().unwrap();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let reader = {
        let seen = seen.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 256];
            while let Ok(n) = pipe.read(&mut buf) {
                if n == 0 {
                    break;
                }
                seen.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        })
    };
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(String::from_utf8_lossy(&seen.lock().unwrap()), "a\nb\n");
    child.wait().unwrap();
    reader.join().unwrap();
    assert_eq!(String::from_utf8_lossy(&seen.lock().unwrap()), "a\nb\nc\n");
    // SIGINT ignored when the program starts (nohup, a shell's background job) stays ignored.
    let src = "let t = time()\nwhile time() - t < 1.5 { }\nprint(\"survived\")\n";
    let (code, _, err, home) = run_with_files(&[("i.v2", src)], &["build", "i.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let child = start(program_command(Path::new("sh"), &home.0).args(["-c", "trap '' INT; exec ./i"]).current_dir(&home.0));
    std::thread::sleep(Duration::from_millis(500));
    signal(child.id(), libc::SIGINT);
    let o = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap();
    assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned()), (Some(0), "survived\n".to_string()));
}

/// A built program's standard streams when they start closed or broken (the review of 8.3): a
/// closed one reads and writes /dev/null, as Rust's runtime makes it, and V2's own report to a
/// stderr whose reader is gone is no reason to exit 141; Ctrl+C while stdout's reader has
/// stopped reading ends the run at once, the held output written once.
#[test]
fn built_programs_take_closed_and_stalled_streams() {
    use std::os::unix::process::CommandExt;
    let src = "print(input(\"? \"))\nprint(exec([\"cat\"], \"hello\").stdout, exec([\"cat\"]).code)\nprint([read_file(\"/dev/stdin\")])\nlet x = 1 / 0\n";
    let (code, _, err, home) = run_with_files(&[("p.v2", src)], &["build", "p.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let both = |prepare: &dyn Fn(&mut Command)| {
        let mut built = program_command(&home.0.join("p"), &home.0);
        let mut ran = v2_command(&home.0);
        ran.arg("p.v2");
        let mut outs = Vec::new();
        for cmd in [&mut built, &mut ran] {
            cmd.current_dir(&home.0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
            prepare(cmd);
            let o = wait_with_timeout(cmd.spawn().unwrap(), Vec::new(), Duration::from_secs(60)).unwrap();
            outs.push((o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned()));
        }
        outs
    };
    // stdin closed: input() gives null, exec's programs get no input, /dev/stdin reads nothing.
    let outs = both(&|cmd: &mut Command| {
        // SAFETY: close() in the child before exec.
        unsafe {
            cmd.pre_exec(|| {
                libc::close(0);
                Ok(())
            });
        }
    });
    assert_eq!(outs[0].1, "? null\nhello 0\n[\"\"]\n", "{:?}", outs[0]);
    assert_eq!(outs[0], outs[1]);
    // stderr a pipe whose reader is gone: the uncaught error's report fails quietly, exit 1.
    let outs = both(&|cmd: &mut Command| {
        let mut fds = [0; 2];
        // SAFETY: a pipe of this process; its read end closed at once.
        unsafe {
            libc::pipe(fds.as_mut_ptr());
            libc::close(fds[0]);
        }
        // SAFETY: the write end, owned from here on.
        cmd.stderr(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fds[1]) });
    });
    assert_eq!((outs[0].0, outs[1].0), (Some(1), Some(1)), "{outs:?}");
    // Ctrl+C with stdout a pipe nobody reads.
    let (code, _, err, home) = run_with_files(&[("f.v2", "let i = 0\nwhile true {\n    print(\"line\", i)\n    i += 1\n}\n")], &["build", "f.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let mut fds = [0; 2];
    // SAFETY: a pipe of this test, read only after the program ends.
    unsafe { libc::pipe(fds.as_mut_ptr()) };
    let mut cmd = program_command(&home.0.join("f"), &home.0);
    // SAFETY: the write end, owned by the child's stdout from here on.
    cmd.current_dir(&home.0).stdin(Stdio::null()).stdout(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fds[1]) }).stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    drop(cmd);
    std::thread::sleep(Duration::from_millis(800));
    signal(child.id(), libc::SIGINT);
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            panic!("still running 5 s after Ctrl+C");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(libc::SIGINT));
    // SAFETY: the read end, owned from here on.
    let mut pipe = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(fds[0]) };
    let mut got = Vec::new();
    pipe.read_to_end(&mut got).unwrap();
    let text = String::from_utf8_lossy(&got);
    assert_eq!(text.matches("line 0\n").count(), 1, "{} bytes", got.len());
}

/// `name`.v2 in `home` built, each kind as the command that runs it: the built program, then the
/// run itself (`v2 name.v2`), to compare with.
fn built_kinds(home: &TempHome, name: &str) -> [(&'static str, Command); 2] {
    let file = format!("{name}.v2");
    ok(build_in(&home.0, &home.0, &[&file]));
    let (mut built, mut ran) = (program_command(&home.0.join(name), &home.0), v2_command(&home.0));
    built.current_dir(&home.0);
    ran.arg(file).current_dir(&home.0);
    [("native", built), ("run", ran)]
}

/// Ctrl+C during `parallel` (DOCS 3.11, INTERNALS 5.15) ends the run as it ends one without it
/// (6.5): by the signal, with nothing more printed, and every copy stops with the programs it
/// started; built programs the same.
#[test]
fn ctrl_c_stops_the_copies_of_parallel_and_what_they_started() {
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let home = home_with(&[("slow.v2", "func f(x) {\n    exec([\"sh\", \"-c\", \"echo $$ > pid\" + str(x) + \".tmp && mv pid\" + str(x) + \".tmp pid\" + str(x) + \" && exec sleep 30\"])\n    return x\n}\nprint(\"start\")\nparallel(range(3), f)\nprint(\"not reached\")\n")]);
    for (kind, mut cmd) in built_kinds(&home, "slow") {
        for k in 0..3 {
            let _ = std::fs::remove_file(home.0.join(format!("pid{k}")));
        }
        let child = start(cmd.process_group(0));
        let group = child.id() as i32;
        assert!(wait_until(60, || (0..3).all(|k| home.0.join(format!("pid{k}")).exists())), "{kind}: the copies' programs didn't start");
        let pids = [0, 1, 2].map(|k| pid_in(&home.0.join(format!("pid{k}"))));
        // SAFETY: a signal to the group the run leads.
        unsafe { libc::killpg(group, libc::SIGINT) };
        let o = wait_with_timeout(child, Vec::new(), Duration::from_secs(30)).unwrap();
        assert_eq!(o.status.signal(), Some(libc::SIGINT), "{kind}: {o:?}");
        assert_eq!(String::from_utf8_lossy(&o.stdout), "start\n", "{kind}");
        // SAFETY: signal 0 only asks whether the process is there.
        let alive = |p: u32| unsafe { libc::kill(p as libc::pid_t, 0) } == 0;
        assert!(wait_until(3, || !pids.iter().any(|&p| alive(p))), "{kind}: a copy's program outlived the run: {pids:?}");
    }
}

/// Ctrl+C on `producer | v2 x.v2` stops the producer too, whose end of the pipe closes: that isn't
/// the input's end, so nothing after the read runs (6.5), in a built program either, with blocks
/// (a runtime of its own reads there) or without; nor what a program does after it, V2's own or one that a block started.
#[test]
fn ctrl_c_during_a_read_of_a_pipe_isnt_the_end_of_the_input() {
    needs!("py");
    let block = "if false { @py { pass } }\n";
    let line = "let n = 0\nprint(\"reading\", stderr: true)\nwhile input() != null { n += 1 }\nprint(\"all read:\", n)\n";
    let whole = "print(\"reading\", stderr: true)\nlet text = read_file(\"/dev/stdin\")\nprint(\"all read:\", len(text))\n";
    let count = "echo reading >&2; n=0; while read -r l; do n=$((n+1)); done; echo \\\"all read: $n\\\"";
    let program = format!("lang sh {{ run: \"sh {{file}}\" }}\n@sh {{\n    {}\n}}\n", count.replace("\\\"", "\""));
    let after = program.replace("@sh", "input()\n@sh"); // which V2 gives what it holds, then the rest
    let below = format!("@py {{ import subprocess; subprocess.run([\"sh\", \"-c\", \"{count}\"]) }}\n");
    let home = home_with(&[
        ("line.v2", line), ("whole.v2", whole), ("line_b.v2", &format!("{block}{line}")), ("whole_b.v2", &format!("{block}{whole}")),
        ("program.v2", &program), ("after.v2", &after), ("below.v2", &below),
    ]);
    for name in ["line", "whole", "line_b", "whole_b", "program", "after", "below"] {
        for (kind, mut cmd) in built_kinds(&home, name) {
            for _ in 0..3 {
                let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
                let mut stdin = child.stdin.take().unwrap();
                stdin.write_all(b"one\ntwo\n").unwrap();
                let mut said = [0; 8];
                child.stderr.as_mut().unwrap().read_exact(&mut said).unwrap();
                std::thread::sleep(Duration::from_millis(100));
                interrupt(&child);
                if ["program", "after", "below"].contains(&name) {
                    std::thread::sleep(Duration::from_millis(20)); // (the producer's own end takes a moment, and less than V2's tick)
                }
                drop(stdin);
                let o = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap();
                // (What a program of a block prints goes to stderr.)
                assert_eq!([&o.stdout, &o.stderr].map(|s| String::from_utf8_lossy(s)), ["", ""], "{name}, {kind}");
                assert_interrupted(&o.status, libc::SIGINT, &format!("{name}, {kind}: {o:?}"));
            }
        }
    }
}

/// What was printed before `parallel` goes out as before a child starts (5.15, 6.5): a stdout
/// that can't take it (a full disk) raises nothing at the call, the program goes on, and the end
/// of the run reports it, as a loop's run would; no copy prints it again.
#[test]
fn a_full_stdout_before_parallel_waits_for_the_end_of_the_run() {
    let home = home_with(&[("full.v2", "print(\"before\")\nlet r = parallel([1, 2], x => x * 2)\nwrite_file(\"after.txt\", str(r))\n")]);
    for (kind, mut cmd) in built_kinds(&home, "full") {
        let _ = std::fs::remove_file(home.0.join("after.txt"));
        let got = on_a_full_disk(&mut cmd);
        assert_eq!(got, (Some(1), "v2: cannot write to stdout: No space left on device\n".to_string()), "{kind}");
        assert_eq!(std::fs::read_to_string(home.0.join("after.txt")).unwrap(), "[2, 4]", "{kind}");
    }
}

/// A program that catches a failed write's IOError has handled that output, an unfinished line
/// (`input`'s prompt, `end: ""`) too: the end of the run doesn't report it again (6.5). A stdout
/// that isn't open for writing takes everything and fails nothing.
#[test]
fn a_caught_failed_write_isnt_reported_again() {
    let home = TempHome::new();
    let programs = [
        ("prompt", "try {\n    input(\"p> \")\n} catch e {\n    print(e.type, stderr: true)\n}\n"),
        ("part", "try {\n    print(\"in\", end: \"\")\n    input(\"p> \")\n} catch e {\n    print(e.type, stderr: true)\n}\n"),
        // Not caught by anything: the end reports it.
        ("lost", "print(\"in\", end: \"\")\nprint(\"IOError\", stderr: true)\n"),
    ];
    for (name, text) in programs {
        std::fs::write(home.0.join(format!("{name}.v2")), text).unwrap();
        for (kind, mut cmd) in built_kinds(&home, name) {
            let mut run = |out: Stdio| {
                let o = wait_with_timeout(cmd.stdin(Stdio::null()).stdout(out).stderr(Stdio::piped()).spawn().unwrap(), Vec::new(), Duration::from_secs(60)).unwrap();
                (o.status.code(), String::from_utf8_lossy(&o.stderr).into_owned())
            };
            let full = run(failing_stdout());
            let expected = if name == "lost" { (Some(1), "IOError\nv2: cannot write to stdout: No space left on device\n") } else { (Some(0), "IOError\n") };
            assert_eq!((full.0, full.1.as_str()), expected, "{name} ({kind})");
            let unwritable = run(std::fs::File::open("/dev/null").unwrap().into());
            assert_eq!(unwritable, (Some(0), if name == "lost" { "IOError\n" } else { "" }.to_string()), "{name} ({kind})");
        }
    }
}

/// A standard input that isn't open for reading gives nothing, and a stderr that isn't open for writing takes everything
/// (bash gives a command such a stderr when it has none itself): in a built program as in a run.
#[test]
fn standard_streams_open_the_wrong_way_give_and_take_nothing() {
    let home = home_with(&[("w.v2", "print([input(\"? \")], [read_file(\"/dev/stdin\")])\nprint(\"lost\", stderr: true)\nwrite_file(\"/dev/stderr\", \"lost\")\nprint(\"end\")\n")]);
    for (kind, mut cmd) in built_kinds(&home, "w") {
        let only_written = std::fs::OpenOptions::new().write(true).open("/dev/null").unwrap();
        cmd.stdin(only_written).stdout(Stdio::piped()).stderr(std::fs::File::open("/dev/null").unwrap());
        let o = wait_with_timeout(cmd.spawn().unwrap(), Vec::new(), Duration::from_secs(60)).unwrap();
        assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).as_ref()), (Some(0), "? [null] [\"\"]\nend\n"), "{kind}");
    }
}

/// Ctrl+C in a built program gives the terminal back as the run does (6.5; the review of 8.4):
/// the settings it had when the program started, echo turned off by `input(echo: false)`
/// included, and the cursor shown.
#[test]
fn built_programs_give_the_terminal_back() {
    let home = home_with(&[("pw.v2", "let s = input(\"pw: \", echo: false)\nprint(\"got\", s)\n"), ("hide.v2", "print(\"\\x1b[?25l\", end: \"\")\nprint(\"ready\")\nwhile true {\n    sleep(0.05)\n}\n")]);
    for (name, ready) in [("pw", "pw: "), ("hide", "ready")] {
        for (kind, mut cmd) in built_kinds(&home, name) {
            let what = format!("{name} ({kind})");
            let mut pty = Pty::open(80, 24);
            let before = pty.flags();
            pty.attach(&mut cmd);
            let mut child = cmd.spawn().expect("start the program");
            let mut seen = Vec::new();
            let mut ready_now = pty.read_until(&mut seen, Instant::now() + Duration::from_secs(30), |s| find(s, ready.as_bytes()).is_some());
            // input() turns echo off once its prompt is out.
            let deadline = Instant::now() + Duration::from_secs(10);
            while ready_now && name == "pw" && pty.flags()[3] & libc::ECHO != 0 {
                ready_now = Instant::now() < deadline;
                std::thread::sleep(Duration::from_millis(10));
            }
            if !ready_now {
                pty.reap(&mut child, &mut seen);
                panic!("{what}: the program never got ready: {}", String::from_utf8_lossy(&seen).escape_debug());
            }
            pty.master.write_all(b"\x03").unwrap();
            let Some(status) = pty.wait(&mut child, &mut seen, Instant::now() + Duration::from_secs(10)) else {
                panic!("{what}: the program didn't stop on Ctrl+C");
            };
            let at = find(&seen, ready.as_bytes()).unwrap() + ready.len();
            pty.read_until(&mut seen, Instant::now() + Duration::from_secs(2), |s| find(&s[at..], b"\x1b[?25h").is_some());
            let shown = String::from_utf8_lossy(&seen).escape_debug().to_string();
            assert_interrupted(&status, libc::SIGINT, &format!("{what}: {shown}"));
            assert!(find(&seen[at..], b"\x1b[?25h").is_some(), "{what}: the cursor wasn't shown again: {shown}");
            assert_eq!(pty.flags(), before, "{what}: the terminal's settings weren't put back: {shown}");
        }
    }
}

/// 6.5: a container's first process, which no signal's default action ends, ends on Ctrl+C all the same.
#[test]
fn ctrl_c_ends_a_containers_first_process() {
    let home = home_with(&[("ask.v2", "print(\"Name?\")\nprint(\"got\", input())\n")]);
    for (kind, program) in built_kinds(&home, "ask") {
        let first = |args: &mut dyn Iterator<Item = &std::ffi::OsStr>| {
            let mut cmd = program_command(Path::new("unshare"), &home.0);
            // (An older unshare, as Ubuntu 22.04's, starts its program with SIGINT ignored, which V2 would keep.)
            cmd.args(["-Urpf", "--kill-child", "env", "--default-signal=INT"]).args(args).current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped());
            cmd.spawn().unwrap()
        };
        if !first(&mut ["true".as_ref()].into_iter()).wait().unwrap().success() {
            let _ = writeln!(std::io::stderr(), "SKIP ctrl_c_ends_a_containers_first_process (no namespaces without root here)");
            return;
        }
        let mut child = first(&mut [program.get_program()].into_iter().chain(program.get_args()));
        read_to(child.stdout.as_mut().unwrap(), &mut String::new(), "Name?\n");
        signal(children(child.id())[0], libc::SIGINT);
        let ended = wait_until(20, || !running(child.id()));
        if !ended {
            let _ = child.kill();
        }
        assert!(ended && child.wait().unwrap().code() == Some(130), "{kind}: ended: {ended}");
    }
}

/// A stop signal while `exec` runs ends a built program as it ends the run (6.5, 7.x; the review of
/// 8.4): nothing printed after it, not even the result of the exec it cut short, and every process
/// of exec's session gone, those in a process group of their own (`set -m`) too.
#[test]
fn built_programs_stop_what_exec_started() {
    let home = home_with(&[("s.v2", "print(\"start\")\nlet r = exec([\"sh\", \"-c\", \"set -m; sleep 60 & sleep 60; echo done\"])\nprint(r)\n")]);
    // The processes of session `sid`.
    let in_session = |sid: libc::pid_t| -> Vec<libc::pid_t> {
        std::fs::read_dir("/proc").unwrap().flatten().filter_map(|e| e.file_name().to_str()?.parse().ok())
            // SAFETY: getsid only reads a process's session id.
            .filter(|&p| unsafe { libc::getsid(p) } == sid)
            .collect()
    };
    // The session `pid`'s child heads (exec's), once it has `n` processes.
    let exec_session = |pid: libc::pid_t| -> Option<libc::pid_t> {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            let tasks = std::fs::read_dir(format!("/proc/{pid}/task")).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>()).unwrap_or_default();
            for t in tasks {
                let kids = std::fs::read_to_string(t.join("children")).unwrap_or_default();
                for k in kids.split_whitespace().filter_map(|k| k.parse::<libc::pid_t>().ok()) {
                    // SAFETY: as above.
                    let sid = unsafe { libc::getsid(k) };
                    if sid == k && in_session(sid).len() >= 3 {
                        return Some(sid);
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    };
    // V2_TEST_EXEC_PAUSE (debug v2rt): the program waits after the fork, where it learned of the
    // child only once its program had started its own: a stop there left them running (CI, 10.6).
    for (kind, mut cmd) in built_kinds(&home, "s") {
        for (sig, pause) in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP].into_iter().flat_map(|s| [(s, false), (s, true)]) {
            let what = format!("{kind}, signal {sig}, paused {pause}");
            if pause { cmd.env("V2_TEST_EXEC_PAUSE", "1") } else { cmd.env_remove("V2_TEST_EXEC_PAUSE") };
            let child = start(&mut cmd);
            let pid = child.id() as libc::pid_t;
            let Some(sid) = exec_session(pid) else {
                let o = wait_with_timeout(child, Vec::new(), Duration::from_secs(90)).unwrap();
                panic!("{what}: exec's processes never started: {o:?}");
            };
            signal(child.id(), sig);
            let o = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).unwrap_or_else(|e| panic!("{what}: {e}"));
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut left = in_session(sid);
            while !left.is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
                left = in_session(sid);
            }
            left.iter().for_each(|&p| signal(p as u32, libc::SIGKILL));
            let status = std::os::unix::process::ExitStatusExt::signal(&o.status);
            assert_eq!((status, String::from_utf8_lossy(&o.stdout).into_owned()), (Some(sig), "start\n".to_string()), "{what}: {}", String::from_utf8_lossy(&o.stderr));
            assert!(left.is_empty(), "{what}: exec's processes {left:?} outlived the program");
        }
    }
}

/// `exec`'s programs get the environment the run gives them (12.x, the review of 8.4): the
/// program's own, each name once and in name order, with PYTHONIOENCODING=utf-8 when it has none.
#[test]
fn built_programs_give_exec_the_runs_environment() {
    let home = home_with(&[("e.v2", "print(exec([\"env\"]).stdout, end: \"\")\n")]);
    let home_var = format!("HOME={}", home.0.display());
    let want = ["AA=2", &home_var, "MM=3", "PATH=/usr/bin:/bin", "PYTHONIOENCODING=utf-8", "ZZ=1"];
    for (kind, cmd) in built_kinds(&home, "e") {
        let clean = ["-i", "ZZ=1", &home_var, "AA=2", "PATH=/usr/bin:/bin", "MM=3"];
        let (code, out, err) = finish(Command::new("env").args(clean).arg(cmd.get_program()).args(cmd.get_args()).current_dir(&home.0));
        assert_eq!((code, out.lines().collect::<Vec<_>>()), (Some(0), want.to_vec()), "{kind}: {err}");
    }
}

/// `v2 build` of a link writes the program next to the link, as named (DOCS 15.1; the review of
/// 8.3); a C compiler out of memory is the machine's limit, not an internal error.
#[test]
fn build_writes_next_to_the_name_given() {
    let home = TempHome::new();
    std::fs::create_dir_all(home.0.join("real")).unwrap();
    std::fs::create_dir_all(home.0.join("lnk")).unwrap();
    std::fs::write(home.0.join("real/main.v2"), "print(\"hi\")\n").unwrap();
    std::os::unix::fs::symlink("../real/main.v2", home.0.join("lnk/entry.v2")).unwrap();
    let (code, out, err) = build_in(&home.0, &home.0, &["lnk/entry.v2"]);
    assert_eq!((code, out.as_str()), (Some(0), "built entry (1 file)\n"), "{err}");
    assert!(home.0.join("lnk/entry").is_file() && !home.0.join("real/main").exists());
    // cc, except that prog.c runs it out of memory
    let fake = home.0.join("fakecc");
    std::fs::write(&fake, "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = prog.c ] && { echo 'cc1: out of memory allocating 65536 bytes after a total of 1900000000 bytes' >&2; exit 1; }; done\nexec cc \"$@\"\n").unwrap();
    executable(&fake);
    let (code, _, err) = run_in_home(&home.0, &["build", "real/main.v2"], &[("V2_LANG_C", fake.as_os_str())]);
    assert_eq!(code, Some(1), "{err}");
    assert!(err.contains("v2: the C compiler ran out of memory on the generated code (1 MB of C): split the script into smaller files"), "{err}");
}

/// A built program prints what the run prints, where 8.4 checked it: floats in JSON,
/// `script_dir()` (the program's folder), the OS's text for an argument list too long, and a
/// missing folder.
#[test]
fn a_built_program_prints_the_runs_texts() {
    let src = "print(to_json([0.1, 1e21, -0.0]), script_dir() == args()[0])\ntry { exec([\"echo\", \"x\" * 300000]) } catch e { print(e.message) }\ntry { read_file(\"nope/x\") } catch e { print(e.message) }\n";
    let home = TempHome::new();
    let dir = home.0.join("sub");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("app.v2"), src).unwrap();
    let folder = dir.to_string_lossy().into_owned();
    assert_eq!(build_in(&dir, &home.0, &["app.v2"]).1, "built app (1 file)\n");
    let built = finish(program_command(&dir.join("app"), &home.0).arg(&folder).current_dir(&dir));
    assert_eq!(built.1, "[0.1,1e+21,-0.0] true\nexec: cannot start 'echo': Argument list too long\ncannot read 'nope/x': there is no folder 'nope'\n", "{built:?}");
    assert_eq!(built, finish(v2_command(&home.0).args(["app.v2", &folder]).current_dir(&dir)));
}

/// A runtime the C compiler refuses leaves no temp folder in the cache (23.3; a killed build's
/// are swept a day later).
#[test]
fn build_leaves_no_temp_folder_when_the_compiler_fails() {
    let home = home_with(&[("p.v2", "print(1)\n")]);
    // cc, except for the runtime's value.c
    let fake = home.0.join("fakecc");
    std::fs::write(&fake, "#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = value.c ] && { echo 'value.c:1:1: error: refused' >&2; exit 1; }; done\nexec cc \"$@\"\n").unwrap();
    executable(&fake);
    let (code, _, err) = run_in_home(&home.0, &["build", "p.v2"], &[("V2_LANG_C", fake.as_os_str())]);
    assert_ne!(code, Some(0), "{err}");
    let root = home.0.join(".v2").join("cache").join("build");
    let left: Vec<String> = std::fs::read_dir(&root).map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
    assert!(left.iter().all(|n| !n.starts_with(".tmp-")), "{left:?}");
}

/// What the machine is short of isn't V2's mistake (15.1): a line of its own and exit code 1, not 101.
#[test]
fn build_knows_a_full_disk_and_an_incomplete_compiler_from_its_own_mistakes() {
    let home = home_with(&[("p.v2", "print(1)\n")]);
    let fake = home.0.join("fakecc");
    // cc, except that it says `words` of the runtime's value.c.
    let build = |words: &str| {
        std::fs::write(&fake, format!("#!/bin/sh\nfor a in \"$@\"; do [ \"$a\" = value.c ] && {{ echo \"{words}\" >&2; exit 1; }}; done\nexec cc \"$@\"\n")).unwrap();
        executable(&fake);
        let (code, out, err) = run_in_home(&home.0, &["build", "p.v2"], &[("V2_LANG_C", fake.as_os_str())]);
        assert!(out.is_empty() && err.starts_with(&format!("{words}\n")), "{out}{err}");
        (code, err.lines().last().unwrap().to_string())
    };
    // What the assembler, gcc and clang say.
    assert_eq!(build("Fatal error: can't write 32 bytes to section .text of value.o: 'No space left on device'"), (Some(1), "v2: the C compiler ran out of disk space".into()));
    for words in [
        "v2rt.h:23:10: fatal error: stdlib.h: No such file or directory",
        "v2rt.h:23:10: fatal error: 'stdlib.h' file not found",
        "cc: fatal error: cannot execute 'cc1': posix_spawnp: No such file or directory",
        "gcc: error trying to exec 'as': execvp: No such file or directory",
        "collect2: fatal error: cannot find 'ld'",
    ] {
        let (code, line) = build(words);
        assert!(code == Some(1) && line.starts_with("v2: a part of the C compiler or of the C library is missing; install them: "), "{code:?} {line}");
    }
    assert_eq!(build("value.c:1:1: error: refused"), (Some(101), "v2: internal error: the C compiler refused the generated code".into()));
    // One that fails without a word, in a block (15.7).
    std::fs::write(&fake, "#!/bin/sh\ncase \"$*\" in *unit.c*) exit 3;; esac\nexec cc \"$@\"\n").unwrap();
    std::fs::write(home.0.join("b.v2"), "@c { puts(\"hi\"); }\n").unwrap();
    let (code, out, err) = run_in_home(&home.0, &["b.v2"], &[("V2_LANG_C", fake.as_os_str())]);
    assert!(code == Some(1) && out.is_empty() && err.starts_with("b.v2:1:1: BuildError: @c block at b.v2:1 failed to compile: the compiler failed (exit code 3)\n"), "{code:?} {out}{err}");
}

/// An import that found no file, one that doesn't parse or the program itself fails in the program (15.1), and the
/// build says so: each statement, those of imported files too, also one whose error the program catches.
#[test]
fn build_names_the_imports_that_will_fail() {
    let home = home_with(&[
        ("app.v2", "try { import \"./bad.v2\" as b } catch e { print(e.type) }\nimport \"./good.v2\" as g\nprint(g.x)\n"),
        ("bad.v2", "func f() {\n    return 1 +\n}\n"),
        ("good.v2", "let x = 5\nfunc later() {\n    import \"./gone.v2\" as gone\n    import \"./app.v2\" as app\n}\n"),
    ]);
    let (code, out, err) = run_in_home(&home.0, &["build", "app.v2"], &[]);
    let want = "app.v2:1:7: this import will fail in the program: bad.v2:3:1: SyntaxError: expected an expression, found `}`\n\
                good.v2:3:5: this import will fail in the program: cannot find module './gone.v2' (looked for gone.v2)\n\
                good.v2:4:5: this import will fail in the program: circular import: app.v2 is the program itself\n";
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "built app (2 files)\n", want));
    assert_eq!(run_built(&home, "app", &[]), (Some(0), "ImportError\n5\n".into(), String::new()));
}

#[test]
fn build_makes_a_program_that_does_what_the_script_does() {
    // 15.1: next to the script, named without .v2; its output, errors, traces and exit codes are
    // the run's.
    let src = "func check(n) {\n    if n > 2 { throw error(\"ValueError\", \"too big: ${n}\") }\n    return n\n}\nprint(\"args\", args())\nprint(check(int(args().get(0, \"1\"))))\n";
    let (code, out, err, home) = run_with_files(&[("app.v2", src)], &["build", "app.v2"]);
    assert_eq!((code, out.as_str()), (Some(0), "built app (1 file)\n"), "{err}");
    let ran = |args: &[&str]| finish(v2_command(&home.0).arg("app.v2").args(args).current_dir(&home.0));
    for args in [&[][..], &["2"][..], &["5", "x"][..]] {
        assert_eq!(run_built(&home, "app", args), ran(args), "args {args:?}");
    }
    let (code, _, err) = run_built(&home, "app", &["7"]);
    assert_eq!(code, Some(1));
    assert!(err.starts_with("app.v2:2:16: ValueError: too big: 7\n") && err.contains("  at check (app.v2:2)\n  at app.v2:6\n"), "{err}");
    // A name without .v2 gets .bin, so the script stays.
    let (code, out, _, home) = run_with_files(&[("tool", "print(1)\n")], &["build", "tool"]);
    assert_eq!((code, out.as_str()), (Some(0), "built tool.bin (1 file)\n"));
    assert_eq!(std::fs::read_to_string(home.0.join("tool")).unwrap(), "print(1)\n");
    assert_eq!(run_built(&home, "tool.bin", &[]).1, "1\n");
}

#[test]
fn build_refuses_what_a_built_program_cannot_hold_yet() {
    // 23.1: the first in source order, with where it is and what to do instead. Blocks, imports
    // from blocks or packages, `extern`, `has_lang`, `lang` and parallel() build (23.6); a `lang`
    // value that V2 code computes doesn't yet.
    let toml = "[lang.ml]\nbuild = \"ocamlfind ocamlopt {file} -o {out}\"\next = \"ml\"\n";
    let cases = [
        ("let x = 1\nlang r { run: env(\"R\") + \"/Rscript {file}\", ext: \"R\" }\n", "app.v2:2:15: v2 build can't build a lang statement's value that isn't a literal: run the script with v2 app.v2\n"),
        // Which one the program reaches decides how its blocks compile.
        ("if len(args()) > 0 {\n    lang cx { build: \"cc -DM=1 -x c {file} -o {out}\", ext: \"c\" }\n} else {\n    lang cx { run: \"sh {file}\" }\n}\n", "app.v2:4:5: v2 build can't build a second lang statement for 'cx', a build: language: run the script with v2 app.v2\n"),
    ];
    for (src, want) in cases {
        let (code, out, err, home) = run_with_files(&[("app.v2", src), ("v2.toml", toml)], &["build", "app.v2"]);
        assert_eq!((code, out.as_str(), err.as_str()), (Some(1), "", want), "{src}");
        assert!(!home.0.join("app").exists());
    }
    // parallel() builds, with blocks too (the runtime the program carries makes the copies).
    for src in ["print(parallel([1, 2], x => x * 2))\n", "@sh { true }\nprint(parallel([1, 2], x => x * 2))\n", "let parallel = [2, 4]\n@sh { true }\nprint(parallel)\n"] {
        let (code, _, err, home) = run_with_files(&[("app.v2", src), ("v2.toml", "[lang.sh]\nrun = \"bash {file}\"\next = \"sh\"\n")], &["build", "app.v2"]);
        assert_eq!(code, Some(0), "{src}: {err}");
        assert_eq!(run_built(&home, "app", &[]), (Some(0), "[2, 4]\n".to_string(), String::new()), "{src}");
    }
}

/// 23.6 (12.1.3): `v2 build` compiles the compiled blocks and the blocks of `build:` languages
/// (`build:` beside `run:` too, which `v2 FILE` runs) and reads an `extern`'s headers; the built
/// program uses what it made with no toolchain on PATH, and gets C's values back in the list it
/// gave (12.2). A block's library loads as itself, though the program's own code was loaded from
/// a memfd before it (dlopen knows a library by its path). A block that doesn't compile stops
/// `v2 build` with the error a run gets.
#[test]
fn a_built_program_needs_no_toolchain() {
    let src = "@c {\n    #include <stdio.h>\n    int main(void) { printf(\"program\\n\"); return 0; }\n}\n@c lib {\n    @export { add }\n    int add(int a, int b) { return a + b; }\n}\nimport { add } from lib\nprint(add(2, 3))\nextern \"libc.so.6\" as c {\n    #include <stdlib.h>\n}\nlet end = [null]\nprint(c.strtol(\"42 apples\", end, 10), end[0])\nlang cx { run: [\"sh\", \"-c\", \"echo interpreted\", \"x\", \"{file}\"], build: \"cc -x c {file} -o {out}\", ext: \"c\" }\nprint(has_lang(\"c\"), has_lang(\"cx\"), has_lang(\"nope\"))\n@cx(name: \"Ada\") {\n    #include <stdio.h>\n    #include <stdlib.h>\n    int main(void) { printf(\"hi %s\\n\", getenv(\"V2_ARG_name\")); return 0; }\n}\n";
    let (code, out, err, home) = run_with_files(&[("app.v2", src)], &["app.v2"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "program\n5\n42  apples\ntrue true false\ninterpreted\n", ""));
    ok(build_in(&home.0, &home.0, &["app.v2"]));
    let (code, out, err) = finish(program_command(&home.0.join("app"), &home.0).current_dir(&home.0).env("PATH", "/nonexistent"));
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "program\n5\n42  apples\ntrue true false\nhi Ada\n", ""));
    let bad = "try {\n    @c bad {\n        @export { f }\n        int f(void) { return nope; }\n    }\n} catch e {\n    print(e.type)\n}\n";
    let (code, out, err, home) = run_with_files(&[("app.v2", bad)], &["build", "app.v2"]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(err.starts_with("app.v2:4:30: BuildError: block 'bad' failed to compile: 'nope' undeclared"), "{err}");
    assert!(!home.0.join("app").exists());
}

/// 23.6: a program with 4 files allowed has one left to load its own code by. From a memfd that takes two, so
/// it goes through a file, once the memfd is closed.
#[test]
fn a_built_program_starts_with_one_descriptor_left() {
    let home = home_with(&[("e.v2", "extern \"m\" { double sqrt(double x); }\nprint(sqrt(4.0))\n")]);
    ok(build_in(&home.0, &home.0, &["e.v2"]));
    let got = finish(with_limit(program_command(&home.0.join("e"), &home.0).current_dir(&home.0), libc::RLIMIT_NOFILE, 4));
    assert_eq!(got, (Some(0), "2.0\n".to_string(), String::new()));
}

/// 23.6 (12.1.3's review): a compiled language whose compiler `v2 build` doesn't find isn't
/// built, and doesn't stop the build: `has_lang` is false for it, and its block raises where it is
/// reached, as the run on that machine does. A built program's own programs go where a run keeps
/// the programs it builds, the build cache (a temp folder may forbid running programs).
#[test]
fn a_built_program_without_a_compiler_for_its_blocks() {
    let toml = "[lang.zig]\nprogram = \"/nonexistent/zig\"\n";
    let src = "if has_lang(\"zig\") {\n    @zig { const std = @import(\"std\"); std.debug.print(\"zig\\n\", .{}); }\n} else {\n    print(\"slow path\")\n}\nprint(@c {\n    #include <stdio.h>\n    int main(void) { printf(\"c\"); return 0; }\n})\n@zig { }\n";
    let (code, out, err, home) = run_with_files(&[("app.v2", src), ("v2.toml", toml)], &["app.v2"]);
    let want = err.clone();
    assert_eq!((code, out.as_str()), (Some(3), "slow path\nc\n"), "{err}");
    assert!(err.starts_with("app.v2:10:1: LangNotFoundError: "), "{err}");
    let progs = |home: &TempHome| std::fs::read_dir(home.0.join(".v2/cache/build")).map(|d| d.flatten().filter(|e| e.path().join("prog").is_file()).count()).unwrap_or(0);
    ok(build_in(&home.0, &home.0, &["app.v2"]));
    let before = progs(&home);
    let ran = run_built(&home, "app", &[]);
    // The run's message, from the build, with this run's place and frames.
    assert_eq!(ran, (Some(3), "slow path\nc\n".to_string(), want));
    assert_eq!(progs(&home), before + 1);
}

/// DOCS 4.6, INTERNALS 16.7 and 23.6 (12.1.4's review): what a compiled block left in C's stdout
/// buffer goes out before V2's next write, not at every call: with stdout and stderr one pipe, its
/// stderr text (unbuffered) comes first, as in the run; and on a full disk the print that writes
/// it gets the IOError, not a call of something else in between.
#[test]
fn a_built_program_flushes_a_blocks_output_where_the_run_does() {
    needs!("c");
    let lib = "@c lib {\n    #include <stdio.h>\n    void say(const char *s) {\n        printf(\"%s\\n\", s);\n    }\n    void err(const char *s) {\n        fprintf(stderr, \"%s\\n\", s);\n    }\n    @export { say, err }\n}\nimport { say, err } from lib\n";
    let order = format!("{lib}say(\"C\")\nerr(\"D\")\nprint(\"E\")\n");
    let full = format!("{lib}say(\"A\")\nlet h = has_lang(\"py\")\ntry {{\n    print(\"x\")\n}} catch e {{\n    print(\"caught\", e.message, stderr: true)\n}}\n");
    let home = TempHome::new();
    for (name, src) in [("order", &order), ("full", &full)] {
        std::fs::write(home.0.join(format!("{name}.v2")), src).unwrap();
        let (code, _, err) = build_in(&home.0, &home.0, &[&format!("{name}.v2")]);
        assert_eq!(code, Some(0), "{name}: {err}");
    }
    for run in [true, false] {
        let command = |name: &str| {
            let mut cmd = if run { v2_command(&home.0) } else { program_command(&home.0.join(name), &home.0) };
            if run {
                cmd.arg(format!("{name}.v2"));
            }
            cmd.current_dir(&home.0).stdin(Stdio::null());
            cmd
        };
        // One pipe for both: the order the two streams were written in.
        let (mut reader, writer) = std::io::pipe().unwrap();
        let mut cmd = command("order");
        cmd.stdout(writer.try_clone().unwrap()).stderr(writer);
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        let mut both = String::new();
        reader.read_to_string(&mut both).unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(both, "D\nC\nE\n", "run: {run}");
        let got = on_a_full_disk(&mut command("full"));
        assert_eq!(got, (Some(0), "caught cannot write to stdout: No space left on device\n".to_string()), "run: {run}");
    }
}

/// 5.10, 6.5 and 23.6 (12.1.4's review): output a block printed and output V2 printed, both lost
/// on a full disk: one `cannot write to stdout` at the end, exit 1, as in the run (the compiled
/// code's end of output and the runtime's end each reported theirs). Python starts slowly here
/// (0.3 s): the block's output is written then, and V2's print just after it is held as in a run,
/// whose one `Out` counts 100 ms from that write (the compiled code counted from before the block,
/// wrote at once and raised).
#[test]
fn a_built_program_reports_lost_output_once() {
    needs!("py");
    let home = home_with(&[("app.v2", "@py {\n    print(\"from py\")\n}\nprint(\"from v2\")\n"), ("v2.toml", "[lang.py]\nprogram = \"./slowpy\"\n"), ("slowpy", "#!/bin/sh\nsleep 0.3\nexec python3 \"$@\"\n")]);
    executable(home.0.join("slowpy"));
    for (kind, mut cmd) in built_kinds(&home, "app") {
        let got = on_a_full_disk(&mut cmd);
        assert_eq!(got, (Some(1), "v2: cannot write to stdout: No space left on device\n".to_string()), "{kind}");
    }
}

/// 6.5 and 23.6 (12.1.4): a built program with blocks stops as the run does. An interrupt writes
/// what its compiled code still holds for stdout; after one no finally runs, no file builtin and
/// no stderr text or diagnostic; Ctrl+Z stops the program `exec` runs, as the run's watchdog stops
/// its children.
#[test]
fn a_built_program_with_blocks_stops_as_the_run_does() {
    use std::os::unix::process::CommandExt;
    needs!("py");
    let held = "@py {\n    pass\n}\nprint(\"before\")\nwrite_file(\"ready\", \"1\")\nlet n = 0\nwhile true { n += 1 }\n";
    let finally = "@py {\n    pass\n}\ntry {\n    write_file(\"ready\", \"1\")\n    input()\n} finally {\n    print(\"finally ran\")\n}\n";
    let exec = "@py {\n    pass\n}\nexec([\"sh\", \"-c\", \"echo $$ > child.pid; exec sleep 30\"])\n";
    let wait = "@py {\n    pass\n}\nwrite_file(\"ready\", \"1\")\ninput()\n";
    let file = format!("{wait}write_file(\"after\", \"1\")\n");
    let stderr = format!("{wait}print(\"late\", stderr: true)\n");
    let report = format!("{wait}throw error(\"ValueError\", \"late\")\n");
    // A print is no stop: what follows a try shows whether its end stopped the program.
    let ready = "@py {\n    pass\n}\nwrite_file(\"ready\", \"1\")\n";
    let try_end = format!("{ready}try {{\n    input()\n}} catch e {{\n}}\nprint(\"after the try\")\n");
    let returned = format!("{ready}func f() {{\n    try {{\n        input()\n        return 1\n    }} catch e {{\n    }}\n}}\nf()\nprint(\"after the return\")\n");
    let broke = format!("{ready}for i in 0..2 {{\n    try {{\n        input()\n        break\n    }} catch e {{\n    }}\n}}\nprint(\"after the break\")\n");
    let home = TempHome::new();
    for (name, src) in [("held", held), ("finally", finally), ("exec", exec), ("file", file.as_str()), ("stderr", stderr.as_str()), ("report", report.as_str()), ("try_end", try_end.as_str()), ("returned", returned.as_str()), ("broke", broke.as_str())] {
        std::fs::write(home.0.join(format!("{name}.v2")), src).unwrap();
        let (code, _, err) = build_in(&home.0, &home.0, &[&format!("{name}.v2")]);
        assert_eq!(code, Some(0), "{name}: {err}");
    }
    let start = |name: &str| {
        let _ = std::fs::remove_file(home.0.join("ready"));
        let mut cmd = program_command(&home.0.join(name), &home.0);
        cmd.current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let child = cmd.spawn().expect("start the built program");
        let deadline = Instant::now() + Duration::from_secs(30);
        while !home.0.join("ready").exists() {
            assert!(Instant::now() < deadline, "{name}: the program never got ready");
            std::thread::sleep(Duration::from_millis(1));
        }
        child
    };
    // Printed into a pipe and held (up to 100 ms), then interrupted at once: still written. Each
    // try loses it nine times in ten without the interrupt path's write.
    for _ in 0..3 {
        let child = start("held");
        interrupt(&child);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("ended after the interrupt");
        assert_interrupted(&out.status, libc::SIGINT, &String::from_utf8_lossy(&out.stderr));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "before\n");
    }
    // input() returns after the interrupt: no finally runs, nothing after a try's end (reached,
    // returned or broken out of), no file is written, no stderr text or diagnostic is printed.
    for name in ["finally", "file", "stderr", "report", "try_end", "returned", "broke"] {
        let mut child = start(name);
        std::thread::sleep(Duration::from_millis(50));
        interrupt(&child);
        std::thread::sleep(Duration::from_millis(10));
        let mut stdin = child.stdin.take().unwrap();
        let _ = stdin.write_all(b"x\n");
        drop(stdin);
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("ended after the interrupt");
        assert_interrupted(&out.status, libc::SIGINT, &String::from_utf8_lossy(&out.stderr));
        assert_eq!((String::from_utf8_lossy(&out.stdout).as_ref(), String::from_utf8_lossy(&out.stderr).as_ref()), ("", ""), "{name}");
        assert!(!home.0.join("after").exists(), "{name}: a file was written after the interrupt");
    }
    // Ctrl+Z stops the program exec runs (in a session of its own), and an interrupt ends it.
    let child = self::start(program_command(&home.0.join("exec"), &home.0).current_dir(&home.0).process_group(0));
    let v2 = child.id() as libc::pid_t;
    let pid = pid_in(&home.0.join("child.pid")) as libc::pid_t;
    let state = |pid: libc::pid_t| String::from_utf8_lossy(&Command::new("ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap().stdout).trim().to_string();
    signal(child.id(), libc::SIGTSTP);
    assert!(wait_until(5, || state(v2).starts_with('T') && state(pid).starts_with('T')), "the program ({}) and exec's ({}) weren't both stopped", state(v2), state(pid));
    signal(child.id(), libc::SIGCONT);
    interrupt(&child);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(10)).expect("ended after the interrupt");
    assert_interrupted(&out.status, libc::SIGINT, &String::from_utf8_lossy(&out.stderr));
    assert!(wait_until(2, || !running(pid as u32)), "exec's program {pid} outlived the run");
}

/// 18.1 (12.1.3's review): the paths of a `build:` beside `run:` are rewritten only for `v2 build`,
/// whose problem with them is a configuration error; `v2 FILE` runs `run:` as before.
#[test]
fn a_build_command_beside_run_is_read_only_by_v2_build() {
    let toml = "[lang.cx]\nrun = \"sh {file}\"\nbuild = \"~/bin/cc {file} -o {out}\"\next = \"sh\"\n";
    let src = "@cx { echo hi }\n";
    let (code, out, err, home) = run_with_files_env(&[("app.v2", src), ("v2.toml", toml)], &["app.v2"], &[("HOME", "")]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "hi\n", ""));
    let (code, _, err) = run_in_home(&home.0, &["build", "app.v2"], &[("HOME", "".as_ref())]);
    assert_eq!(code, Some(2), "{err}");
    assert!(err.contains("config error: [lang.cx] build: '~/bin/cc' starts with ~"), "{err}");
}

/// 23.6 (12.1.1): a program with a block is this `v2`, then what `v2 build` added, then a
/// trailer; started, it runs the program, every argument the program's, its languages from its
/// own folder's v2.toml. A program without blocks is a plain program, with no `v2` in it.
#[test]
fn a_built_program_with_blocks_carries_the_runtime() {
    let toml = "[lang.sh]\nrun = \"bash {file}\"\next = \"sh\"\n";
    let src = "print(args())\nfunc shout(s) { return s.upper() }\nlet out = @sh(name: shout(\"v2\")) { printf 'hello %s' \"$V2_ARG_name\" }\nprint(out)\ntry {\n    @sh { exit 3 }\n} catch e {\n    print(e.type, e.data.status, e.line)\n}\nexit(len(args()))\n";
    let (code, out, err, home) = run_with_files(&[("app.v2", src), ("plain.v2", "print(args())\n"), ("v2.toml", toml)], &["build", "app.v2"]);
    assert_eq!((code, out.as_str()), (Some(0), "built app (1 file)\n"), "{err}");
    // Words that `v2` itself would read as its own.
    let args = ["--version", "build", "x.v2", "check"];
    let built = run_built(&home, "app", &args);
    assert_eq!(built, (Some(4), "[\"--version\", \"build\", \"x.v2\", \"check\"]\nhello V2\nExitError 3 6\n".to_string(), String::new()));
    let (code, out, err, _) = run_with_files(&[("app.v2", src), ("v2.toml", toml)], &[&["app.v2"][..], &args[..]].concat());
    assert_eq!((code, out, err), built, "the run does the same");
    // The file: this v2's bytes, the payload, and the trailer that says where the payload is,
    // what its bytes sum to, and the recursion limit.
    let (v2, app) = (std::fs::read(BIN).unwrap(), std::fs::read(home.0.join("app")).unwrap());
    assert!(app.len() > v2.len() + 40 && app[..v2.len()] == v2[..], "the program starts with this v2");
    let tail = &app[app.len() - 40..];
    let field = |i: usize| u64::from_le_bytes(tail[i..i + 8].try_into().unwrap());
    let (offset, len) = (field(0), field(8));
    assert_eq!((offset, offset + len + 40, field(24), &tail[32..]), (v2.len() as u64, app.len() as u64, 10_000, &b"V2CARRY1"[..]));
    let payload = &app[offset as usize..(offset + len) as usize];
    assert_eq!(field(16), payload_sum(payload));
    let has = |needle: &[u8]| payload.windows(needle.len()).any(|w| w == needle);
    assert!(has(b"prog.so") && has(b"entry") && has(b"src/0") && has(b"app.v2\0app.v2\0print(args())"), "the code and the source are in it");
    // Moved to a folder without the v2.toml, the language isn't known there: the run's error.
    let other = TempHome::new();
    write_program(&other.0.join("app"), &app);
    let (code, out, err) = run_built(&other, "app", &[]);
    assert_eq!((code, out.as_str()), (Some(1), "[]\n"), "{err}");
    assert!(err.starts_with("app.v2:3:11: UnknownLangError: unknown language '@sh'"), "{err}");
    // No block: a plain program, a fraction of this v2's size, which reads no v2.toml.
    let b = v2_command(&home.0).args(["build", "plain.v2"]).current_dir(&home.0).stdin(Stdio::null()).output().unwrap();
    assert_eq!(b.status.code(), Some(0), "{}", String::from_utf8_lossy(&b.stderr));
    let plain = std::fs::read(home.0.join("plain")).unwrap();
    assert!(plain.len() < v2.len() / 2 && &plain[plain.len() - 8..] != b"V2CARRY1", "{} bytes", plain.len());
    std::fs::write(home.0.join("v2.toml"), "not toml [").unwrap();
    assert_eq!(run_built(&home, "plain", &["a"]), (Some(0), "[\"a\"]\n".to_string(), String::new()));
    // The program with a block reads it, as a script there would: a configuration error, exit 2.
    let (code, out, err) = run_built(&home, "app", &[]);
    assert_eq!((code, out.as_str()), (Some(2), ""), "{err}");
    assert!(err.contains("v2.toml"), "{err}");
}

/// 13.5: a built program without a .py file of the script's says where that file goes, for V2's import
/// and a block's, and doesn't send its user to `v2 doctor`: there may be no V2 where it runs.
#[test]
fn a_built_program_says_where_a_missing_file_of_your_own_goes() {
    needs!("py");
    let src = "try {\n    import { total } from py.zz_prices\n    print(total([1, 2]))\n} catch e {\n    print(e.hint)\n}\ntry {\n    @py { import zz_prices; print(zz_prices.total([3])) }\n} catch e {\n    print(e.hint)\n}\n";
    let home = home_with(&[("app.v2", src), ("zz_prices.py", "def total(xs):\n    return sum(xs)\n")]);
    ok(build_in(&home.0, &home.0, &["app.v2"]));
    let other = TempHome::new();
    std::fs::rename(home.0.join("app"), other.0.join("app")).unwrap();
    let out = ok(run_built(&other, "app", &[])).0;
    let own = format!("; or, if it is your own, put zz_prices.py (or the folder zz_prices) in {}", real_path(&other.0));
    assert_eq!(out.lines().count(), 2, "{out}");
    for hint in out.lines() {
        assert!(hint.starts_with("if 'zz_prices' isn't misspelled, install it ") && hint.ends_with(&own) && !hint.contains("v2 doctor") && !hint.contains("README"), "{hint}");
    }
    std::fs::rename(home.0.join("zz_prices.py"), other.0.join("zz_prices.py")).unwrap();
    assert_eq!(ok(run_built(&other, "app", &[])).0, "3\n3\n");
}

/// A payload's sum as `build/carried.rs` `sum` makes it: eight bytes at a time, then one.
fn payload_sum(bytes: &[u8]) -> u64 {
    let odd = 0x9e37_79b9_7f4a_7c15;
    let words = bytes.len() / 8 * 8;
    let in_words = bytes[..words].chunks(8).map(|w| u64::from_le_bytes(w.try_into().unwrap()));
    in_words.chain(bytes[words..].iter().map(|&b| b.into())).fold(0xcbf2_9ce4_8422_2325, |h, w| {
        let h = (h ^ w).wrapping_mul(odd);
        (h ^ (h >> 32)).wrapping_mul(odd)
    })
}

/// 23.6: `v2` looks at the end of its own file for a trailer, and without one it is `v2` as
/// before. A file with bytes after `v2`'s own and no trailer for them is a program that was cut
/// short or changed: it says so, and never starts as `v2` with the program's arguments. With a
/// trailer and a payload that isn't one, it says so too.
#[test]
fn a_v2_without_a_trailer_starts_as_before() {
    let home = TempHome::new();
    let v2 = std::fs::read(BIN).unwrap();
    let version = String::from_utf8(Command::new(BIN).arg("--version").output().unwrap().stdout).unwrap();
    assert!(version.starts_with("v2 "), "{version}");
    let size = v2.len() as u64;
    let trailer = |offset: u64, payload: &[u8]| [&offset.to_le_bytes()[..], &(payload.len() as u64).to_le_bytes()[..], &payload_sum(payload).to_le_bytes()[..], &10_000u64.to_le_bytes()[..], &b"V2CARRY1"[..]].concat();
    const CHANGED: &str = "v2: this program can't start: its file was cut short or changed: copy or build it again\n";
    let start = |name: &str, added: &[u8], args: &[&str]| {
        let path = home.0.join(name);
        write_program(&path, &[&v2[..], added].concat());
        run_built(&home, name, args)
    };
    std::fs::write(home.0.join("hi.v2"), "print(\"hi\", args())\n").unwrap();
    // Nothing after it: `v2`.
    assert_eq!(start("same", &[], &["--version"]), (Some(0), version.clone(), String::new()));
    assert_eq!(start("same", &[], &["hi.v2", "--version"]), (Some(0), "hi [\"--version\"]\n".to_string(), String::new()));
    // Bytes after it that are no trailer: the magic alone, a trailer whose numbers don't add up
    // to the file's size, a trailer cut short, text. No argument is read as `v2`'s.
    for (name, added) in [("magic", b"V2CARRY1".to_vec()), ("wrong", trailer(size, b"12345")), ("short", trailer(size, b"")[1..].to_vec()), ("text", b"some text after it\n".to_vec())] {
        for args in [&["--version"][..], &["hi.v2", "--version"][..]] {
            assert_eq!(start(name, &added, args), (Some(1), String::new(), CHANGED.to_string()), "{name} {args:?}");
        }
    }
    // A payload whose bytes don't sum to what the trailer says.
    let mut wrong_sum = [&b"junk"[..], &trailer(size, b"junk")].concat();
    wrong_sum[0] ^= 1;
    assert_eq!(start("sum", &wrong_sum, &["hi.v2"]), (Some(1), String::new(), CHANGED.to_string()));
    // A trailer that is one: the arguments aren't v2's any more, and a payload v2 build didn't
    // write is said, exit 1.
    for (name, added) in [("empty", trailer(size, b"")), ("junk", [&b"junk"[..], &trailer(size, b"junk")].concat())] {
        let (code, out, err) = start(name, &added, &["--version"]);
        assert_eq!((code, out.as_str()), (Some(1), ""), "{name}: {err}");
        assert_eq!(err, "v2: this program can't start: what v2 build added to it is damaged\n", "{name}");
    }
}

/// 23.6 (12.1.1's review): a built program whose file lost its end, or had a byte of what
/// `v2 build` added changed, says so and exits 1. Before the fix the first started as `v2` and
/// ran the script its first argument named; the second ended in an internal error or a crash.
#[test]
fn a_built_program_cut_short_or_changed_doesnt_start() {
    let toml = "[lang.sh]\nrun = \"bash {file}\"\next = \"sh\"\n";
    let src = "print(@sh { echo built })\n";
    let (code, _, err, home) = run_with_files(&[("app.v2", src), ("other.v2", "print(\"the other script ran\")\n"), ("v2.toml", toml)], &["build", "app.v2"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(run_built(&home, "app", &["other.v2"]), (Some(0), "built\n".to_string(), String::new()));
    let app = std::fs::read(home.0.join("app")).unwrap();
    let start = |name: &str, bytes: &[u8]| {
        let path = home.0.join(name);
        write_program(&path, bytes);
        run_built(&home, name, &["other.v2"])
    };
    let refused = (Some(1), String::new(), "v2: this program can't start: its file was cut short or changed: copy or build it again\n".to_string());
    assert_eq!(start("cut1", &app[..app.len() - 1]), refused);
    assert_eq!(start("cut40", &app[..app.len() - 40]), refused);
    // One byte of the carried source, and of the compiled code.
    let offset = u64::from_le_bytes(app[app.len() - 40..app.len() - 32].try_into().unwrap()) as usize;
    let source = app.windows(13).rposition(|w| w == b"print(@sh { e").expect("the source is in the payload");
    for (name, at) in [("source", source + 3), ("code", offset + 5000)] {
        let mut changed = app.clone();
        changed[at] ^= 0xff;
        assert_eq!(start(name, &changed), refused, "{name}");
    }
}

/// 6.5, 23.6 (12.1.1's review): what a block printed and couldn't be written is reported at the
/// end of a built program, as a run reports it. Before the fix the built program raised an
/// IOError at the block and never reached the next line.
#[test]
fn a_built_programs_lost_block_output_is_reported_at_the_end_as_a_run_reports_it() {
    needs!("py");
    let src = "@py { print(\"py line\") }\nprint(\"end\", stderr: true)\n";
    let (code, _, err, home) = run_with_files(&[("app.v2", src)], &["build", "app.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let full = |mut cmd: Command| on_a_full_disk(cmd.current_dir(&home.0));
    let mut run = v2_command(&home.0);
    run.arg("app.v2");
    let ran = full(run);
    assert_eq!(ran, (Some(1), "end\nv2: cannot write to stdout: No space left on device\n".to_string()));
    assert_eq!(full(program_command(&home.0.join("app"), &home.0)), ran);
}

#[test]
fn build_usage_errors() {
    // 19.5: one FILE, and no flags (`--ape` was removed after 0.2.0).
    for (args, want) in [
        (&["build"][..], "`v2 build` needs a FILE"),
        (&["build", "a.v2", "b.v2"][..], "unexpected argument `b.v2` after `v2 build FILE`: it builds one script"),
        (&["build", "--ape", "a.v2"][..], "unknown flag `--ape` after `v2 build`"),
        (&["build", "a.v2", "-O"][..], "unknown flag `-O` after `v2 build`"),
    ] {
        let (code, _, err, _) = run_with_files(&[], args);
        assert_eq!(code, Some(2), "{args:?}");
        assert!(err.contains(want), "{args:?}: {err}");
    }
    // A syntax error is reported as a run reports it.
    let (code, _, err, _) = run_with_files(&[("bad.v2", "let = 1\n")], &["build", "bad.v2"]);
    assert_eq!(code, Some(1));
    assert!(err.starts_with("bad.v2:1:5: SyntaxError:"), "{err}");
}

/// 8.5's code (INTERNALS 23.2) does what the walker does: scopes whose slots are C variables
/// (names read or written before their `let`, did-you-mean over them, constants, `finally`
/// across loops), calls without a frame (defaults, named, `...rest`, the depth limit, a function
/// that reassigns its own name), ints and floats in place (overflow, `%`, NaN, -0.0, ints past
/// 2^53 against floats), conditions that are arithmetic (`if x % 2`, the review of 8.5: the C
/// compiler refused them) and a top level built in pieces; each fixture built and run, against
/// `v2 FILE`.
#[test]
fn built_programs_keep_scopes_and_numbers_as_the_run_does() {
    // A top level long enough to be built in several pieces.
    let mut pieces: String = (1..=400).map(|n| format!("let v{n} = {n}\ntry {{ print(v{n} * 2 + 1, [v{n}][0] / 0) }} catch e {{ print(e.type, e.message, e.line) }}\n")).collect();
    pieces += "print(v1 + v400)\nlet z = nope\n";
    let fixtures = [
        ("scopes.v2", include_str!("build/fixtures/scopes.v2")),
        ("exits.v2", include_str!("build/fixtures/exits.v2")),
        ("calls.v2", include_str!("build/fixtures/calls.v2")),
        ("ints.v2", include_str!("build/fixtures/ints.v2")),
        ("floats.v2", include_str!("build/fixtures/floats.v2")),
        ("pieces.v2", &pieces),
        ("conditions.v2", include_str!("build/fixtures/conditions.v2")),
    ];
    for (name, src) in fixtures {
        let (code, out, err, home) = run_with_files(&[(name, src)], &["build", name]);
        assert_eq!(code, Some(0), "{name}: {out}{err}");
        let program = name.trim_end_matches(".v2");
        assert_eq!(run_built(&home, program, &[]), run_in_home(&home.0, &[name], &[]), "{name}");
    }
}

/// `a * b - c` is rounded twice whichever C compiler builds the program: clang makes one step of it unless told not to,
/// and so does gcc for a processor that has one.
#[test]
fn a_built_program_rounds_floats_as_the_run_does() {
    let src = "print(0.1 * 10 - 1, 1e308 * 10 - 1e308 * 10)\nlet a = 0.1\nlet n = 0\nfor i in 1..200 { if a * i - i / 10.0 == 0 { n += 1 } }\nprint(n)\n";
    let has = |cc: &str| Command::new(cc).arg("--version").output().is_ok_and(|o| o.status.success());
    let fma = std::fs::read_to_string("/proc/cpuinfo").is_ok_and(|c| c.split_whitespace().any(|w| w == "fma"));
    let compilers = [(has("clang"), "[\"clang\"]"), (has("clang") && fma, "[\"clang\", \"-mfma\"]"), (has("gcc") && fma, "[\"gcc\", \"-mfma\"]")];
    let n = (1..200).filter(|&i| 0.1 * f64::from(i) - f64::from(i) / 10.0 == 0.0).count();
    for (_, cc) in compilers.iter().filter(|c| c.0) {
        let (code, out, err, home) = run_with_files(&[("p.v2", src), ("v2.toml", &format!("[lang.c]\nprogram = {cc}\n"))], &["build", "p.v2"]);
        assert_eq!(code, Some(0), "{cc}: {out}{err}");
        assert_eq!(run_built(&home, "p", &[]), (Some(0), format!("0.0 nan\n{n}\n"), String::new()), "{cc}");
    }
}

/// clang takes 256 braces open at once (before version 20, which takes 2048), and typed code opens one
/// for each `elif` (23.2).
#[test]
fn a_built_program_may_have_a_long_elif_chain() {
    let arms: String = (0..300).map(|i| format!("{} n == {i} {{\n        return {}\n    }}", if i == 0 { "if" } else { " elif" }, i * 7)).collect();
    let src = format!("func pick(n) {{\n    {arms}\n    return -1\n}}\nlet t = 0\nfor i in 0..301 {{ t += pick(i) }}\nprint(t, pick(0), pick(299), pick(300))\n");
    let cc = if Command::new("clang").arg("--version").output().is_ok_and(|o| o.status.success()) { "clang" } else { "cc" };
    let (code, out, err, home) = run_with_files(&[("p.v2", &src), ("v2.toml", &format!("[lang.c]\nprogram = \"{cc}\"\n"))], &["build", "p.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(run_built(&home, "p", &[]), (Some(0), format!("{} 0 2093 -1\n", 299 * 300 / 2 * 7 - 1), String::new()));
}

/// The time gcc takes for C that stores thousands of values grows with their square: 2,000 records took
/// half a minute, 20,000 strings more than five. A table is data, and the strings are one array (23.3).
#[test]
fn a_big_table_builds_in_time() {
    let names: Vec<String> = (0..20_000).map(|i| format!("\"name {i}\"")).collect();
    let rows: Vec<String> = (0..2_000).map(|i| format!("{{id: {i}, name: \"row {i}\", tags: [\"a{i}\", {i}.5]}}")).collect();
    let src = format!("let names = [{}]\nlet rows = [\n{}\n]\nrows[0].tags.push(7)\nlet last = rows[1999]\nprint(len(names), names[19999], len(rows), last.id, last.name, last.tags, rows[0].tags)\n", names.join(", "), rows.join(",\n"));
    let since = Instant::now();
    let (code, out, err, home) = run_with_files(&[("p.v2", &src)], &["build", "p.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(since.elapsed() < Duration::from_secs(120), "{:?}", since.elapsed());
    assert_eq!(run_built(&home, "p", &[]), (Some(0), "20000 name 19999 2000 1999 row 1999 [\"a1999\", 1999.5] [\"a0\", 0.5, 7]\n".to_string(), String::new()));
}

/// What 8.2's review found built programs doing differently (INTERNALS 23.4): each program built
/// and run, against `v2 FILE`.
#[test]
fn built_programs_do_what_the_run_does() {
    let programs = [
        // The cycle collector freed one garbage object before another that pointed at it was
        // let go of: heap corruption, an abort.
        "for i in 0..60000 {\n    let a = []\n    let b = [a]\n    a.push(b)\n    let c = {}\n    let d = {c: c}\n    c.d = d\n    let f = () => a\n    a.push(f)\n}\nprint(\"done\")\n",
        // A dict's removed keys filled its index until a lookup of a missing key never ended.
        "let d = {}\nfor i in 0..20 { d[\"k${i}\"] = i }\nfor i in 0..300 {\n    d[\"x${i}\"] = i\n    d.remove(\"x${i}\")\n}\nprint(len(d), \"nope\" in d, d.get(\"k7\"))\n",
        // A NUL in the text of a message ended it.
        "try { assert(false, \"x\\0y\") } catch x { print([x.message]) }\ntry { print({}[\"k\\0z\"]) } catch x { print([x.message]) }\nlet d = {\"k\\0a\": 1}\ntry { print(d[\"k\\0b\"]) } catch x { print([x.message]) }\ntry { print(int(\"1\\0\")) } catch x { print([x.message]) }\ntry { print(float(\"2\\0\")) } catch x { print([x.message]) }\n",
        // A float halfway between two shortest forms takes the one away from zero, as Rust does.
        "print(1650000000000000.25, -1.48056793212890625, [2151485498588627.25], str(0.125), \"${2.5e-7}\")\n",
        // Σ is final after a cased letter, case-ignorable ones skipped, and before none.
        "print(\"ΑΣ'Α\".lower(), \"Α'Σ\".lower(), \"Α\\u{301}Σ\".lower(), \"Α:Σ\".lower(), \"ΑΣ\\u{1D400}\".lower(), \"ΟΔΟΣ ΟΔΟΣ.\".lower())\n",
        // range()'s count is unsigned: 2^64 - 1 items.
        "try { print(range(-9223372036854775807 - 1, 9223372036854775807)) } catch e { print(e.message) }\nlet n = 0\nfor i in range(-1, 9223372036854775807, 9223372036854775807) { n += 1 }\nprint(n)\n",
        // A return abandoned by a finally (its value is kept until another return replaces it).
        "func f() {\n    for i in 0..3 {\n        try { return [i] } finally { continue }\n    }\n    return null\n}\nfunc g() {\n    try {\n        try { return [1, 2, 3] } finally { return [4] }\n    } finally { }\n}\nprint(f(), g())\n",
        // A NUL in a key, an error's type or error()'s one argument ends no message (the review of 8.3).
        "let d = {\"a\\0b\": 1}\ntry { let v = d[\"a\\0c\"] } catch e { print([e.message, e.hint]) }\ntry { print({\"xy\": 1}[\"x\\0y\"]) } catch e { print([e.message, e.hint]) }\ntry { error(\"a\\0b\") } catch e { print([e.message]) }\nthrow error(\"Bad\\0Type\", \"m\")\n",
        // str::trim's whitespace includes U+1680 and U+205F; a NUL ends no number's text.
        "print(int(\"\\u{1680}7\\u{205f}\"), float(\"\\u{205f}2.5\\u{1680}\"))\ntry { print(float(\"inf\\0x\")) } catch e { print([e.message]) }\n",
    ];
    for src in programs {
        let (code, out, err, home) = run_with_files(&[("p.v2", src)], &["build", "p.v2"]);
        assert_eq!((code, out.as_str()), (Some(0), "built p (1 file)\n"), "{err}\n{src}");
        assert_eq!(run_built(&home, "p", &[]), run_in_home(&home.0, &["p.v2"], &[]), "{src}");
    }
    // args() of bytes that aren't UTF-8: each maximal bad part one U+FFFD, as Rust's lossy text.
    let (code, _, err, home) = run_with_files(&[("a.v2", "print(args())\n")], &["build", "a.v2"]);
    assert_eq!(code, Some(0), "{err}");
    let bad = <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"x\xE0\x80y\xF0\x9F\x98z\xC3");
    let want = "[\"x\u{FFFD}\u{FFFD}y\u{FFFD}z\u{FFFD}\"]\n";
    for cmd in [program_command(&home.0.join("a"), &home.0).arg(bad), v2_command(&home.0).arg("a.v2").arg(bad)] {
        let out = wait_with_timeout(start(cmd.current_dir(&home.0)), Vec::new(), Duration::from_secs(60)).unwrap();
        assert_eq!(out.stdout, want.as_bytes(), "{:?}", String::from_utf8_lossy(&out.stdout));
    }
    // A call of hundreds of arguments in a recursion: its temporaries on the heap and its values
    // written field by field, so the stack guard trips near 10,000 calls, as the run's does. A
    // thousand loops, one after another, have the places of one.
    let args = vec!["0"; 1600].join(", ");
    let loops = "        for x in h {}\n".repeat(1000);
    let src = format!("func h(...xs) {{ return len(xs) }}\nfunc f(n) {{\n    if n == 0 {{ return 0 }}\n    if n < 0 {{\n{loops}        return h({args})\n    }}\n    return f(n - 1) + 1\n}}\nprint(f(9990))\ntry {{ print(f(20000)) }} catch e {{ print(e.type, e.message) }}\n");
    let (code, _, err, home) = run_with_files(&[("deep.v2", &src)], &["build", "deep.v2"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(run_built(&home, "deep", &[]), (Some(0), "9990\nRecursionError maximum call depth (10000) exceeded\n".into(), String::new()));
}

/// `v2 build ARGS` in `dir`, with `home` as the home folder: the exit code, stdout and stderr.
#[track_caller]
fn build_in(dir: &Path, home: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    finish(v2_command(home).arg("build").args(args).current_dir(dir))
}

/// A program of `v2 build --pack` run where there is no language: nothing is on `PATH`, and its
/// folder has only itself. `home`: its home folder, else none.
fn run_packed(exe: &Path, home: Option<&Path>, args: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String, String) {
    let mut cmd = program_command(exe, home.unwrap_or(Path::new("/nowhere")));
    if home.is_none() {
        cmd.env_remove("HOME");
    }
    finish(cmd.args(args).env("PATH", "/nowhere").envs(env.iter().copied()).current_dir(exe.parent().unwrap()))
}

/// What `v2 build --pack` printed, without its last line, on what the list got.
fn before_the_list(out: &str) -> &str {
    let (rest, last) = out.trim_end().rsplit_once('\n').unwrap_or_default();
    assert!(last.starts_with("app.packlist: ") && last.ends_with(" added"), "{out}");
    &out[..rest.len() + 1]
}

/// Whether the file holds `text` anywhere.
fn file_holds(file: &Path, text: &str) -> bool {
    Command::new("grep").args(["-aqF", text]).arg(file).status().unwrap().success()
}

#[test]
fn a_packed_program_carries_its_languages() {
    // DOCS 15.1, INTERNALS 23.7: the program Python runs on, its modules, the project's own files
    // and v2.toml, and a language whose program is a script, all from the program alone; copied
    // out once, again when part of the copy is gone, and for one run without a home folder.
    needs!("py");
    let home = TempHome::new();
    let project = home.0.join("project");
    std::fs::create_dir_all(project.join("tools")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
    let python = Command::new("python3").args(["-c", "import sys; print(sys.executable)"]).output().unwrap();
    let python = String::from_utf8_lossy(&python.stdout).trim().to_string();
    write("v2.toml", "[lang.shout]\nrun = \"tools/shout {file}\"\n[lang.plain]\nrun = \"tools/plain {file}\"\n");
    write("helper.py", "import json\ndef both(d):\n    return json.dumps(d, sort_keys=True)\n");
    write("tools/shout", "#!/usr/bin/env python3\nimport sys, words\nprint(words.up(open(sys.argv[1]).read().strip()))\n");
    write("tools/words.py", "def up(s):\n    return s.upper() + '!'\n");
    // The kernel starts the interpreter of a `#!` line itself, and no call names it: this one is
    // gone with the project.
    std::os::unix::fs::symlink(&python, project.join("tools/py")).unwrap();
    write("tools/plain", &format!("#!{}\nimport sys\nprint(open(sys.argv[1]).read().strip())\n", project.join("tools/py").display()));
    for tool in ["tools/shout", "tools/plain"] {
        executable(project.join(tool));
    }
    write("app.v2", "import { both } from py.helper\nprint(both({\"b\": 1, \"a\": 2}))\n@shout { hello }\n@plain { hello }\nprint(path_name(script_dir()), args())\nfunc path_name(p) { return p.split(\"/\")[-1] }\n");
    let (code, out, err) = build_in(&project, &home.0, &["--pack", "app.v2", "--", "x", "--pack"]);
    assert_eq!(code, Some(0), "{out}{err}");
    // The trial run is one as `v2 app.v2 x --pack` would be, script_dir() the script's folder.
    assert!(out.starts_with("{\"a\": 2, \"b\": 1}\nHELLO!\nhello\nproject [\"x\", \"--pack\"]\nbuilt app (1 file)\npacked:\n"), "{out}");
    assert!(out.contains("\n  project  helper.py, tools/ (3 files), 1 KB\n") && !out.contains("not packed"), "{out}");

    let alone = home.0.join("alone");
    std::fs::create_dir(&alone).unwrap();
    std::fs::rename(project.join("app"), alone.join("app")).unwrap();
    std::fs::remove_dir_all(&project).unwrap();
    let other = TempHome::new();
    let expected = (Some(0), "{\"a\": 2, \"b\": 1}\nHELLO!\nhello\nalone []\n".to_string(), String::new());
    assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &[], &[]), expected, "the first start");
    let copy = find_dir(&other.0.join(".v2/cache/packed"), "tools").expect("the project's copy").parent().unwrap().to_path_buf();
    let made = std::fs::metadata(copy.join("helper.py")).unwrap();
    assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &[], &[]), expected, "a later start");
    let inode = |m: &std::fs::Metadata| std::os::unix::fs::MetadataExt::ino(m);
    assert_eq!(inode(&std::fs::metadata(copy.join("helper.py")).unwrap()), inode(&made), "the copy is used again");
    std::fs::remove_file(copy.join("helper.py")).unwrap();
    std::fs::write(copy.join("tools/words.py"), "").unwrap();
    assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &[], &[]), expected, "files of the copy gone or cut");
    std::fs::remove_file(copy.join("tools/py")).unwrap();
    assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &[], &[]), expected, "a link of the copy gone");
    assert_eq!(run_packed(&alone.join("app"), None, &[], &[]), expected, "no home folder");
    // V2_LANG_PY still names the program, which then loads its own libraries, not the packed ones.
    let mine = home.0.join("mine");
    let said = home.0.join("libs");
    std::fs::write(&mine, format!("#!/bin/sh\necho \"[$LD_LIBRARY_PATH]\" >> '{}'\nexec '{}' \"$@\"\n", said.display(), python)).unwrap();
    executable(&mine);
    assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &[], &[("V2_LANG_PY", mine.to_str().unwrap()), ("LD_LIBRARY_PATH", "")]), expected, "V2_LANG_PY");
    assert!(std::fs::read_to_string(&said).unwrap().lines().all(|l| l == "[]"), "{:?}", std::fs::read_to_string(&said));
    let (code, _, err) = run_packed(&alone.join("app"), Some(&other.0), &[], &[("V2_LANG_PY", "/nowhere/python3")]);
    assert!(code == Some(3) && err.contains("V2_LANG_PY"), "{code:?} {err}");

    // A byte of a packed file changed: seen when it is copied out, and nothing of it is kept.
    let mut bytes = std::fs::read(alone.join("app")).unwrap();
    let at = bytes.windows(27).position(|w| w == b"return json.dumps(d, sort_k").expect("helper.py in the program");
    bytes[at] = b'R';
    std::fs::write(alone.join("bad"), bytes).unwrap();
    executable(alone.join("bad"));
    let fresh = TempHome::new();
    let (code, out, err) = run_packed(&alone.join("bad"), Some(&fresh.0), &[], &[]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(1), "", "v2: this program can't start: its file was cut short or changed: copy or build it again\n"));
    assert_eq!(names_in(&fresh.0.join(".v2/cache/packed")), [] as [String; 0]);
}

#[test]
fn packed_files_are_compressed_in_the_program() {
    // INTERNALS 23.7 (12.4): each file's pieces, of 1 MB, stand compressed where that is shorter, and
    // the program's copy has every byte: files of no, one and many pieces, one byte around a piece's
    // end, bytes that don't get shorter, and some that get exactly as long.
    needs!("py");
    let home = TempHome::new();
    let project = home.0.join("project");
    std::fs::create_dir_all(project.join("data")).unwrap();
    let lines: Vec<u8> = (0..1_600_000).flat_map(|i: u32| format!("{i}\n").into_bytes()).collect();
    let mut x = 1u64;
    let noise: Vec<u8> = (0..2_500_000).map(|_| { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u8 }).collect();
    let same = b"abcdefghijklmnabcdopqrstuv";
    let files: [(&str, &[u8]); 8] = [("empty", b""), ("one", b"1"), ("same", same), ("less", &lines[..(1 << 20) - 1]), ("piece", &lines[..1 << 20]), ("more", &lines[..(1 << 20) + 1]), ("lines", &lines), ("noise", &noise)];
    for (name, bytes) in files {
        std::fs::write(project.join("data").join(name), bytes).unwrap();
    }
    std::fs::write(project.join("app.v2"), "@py { print(\"ran\") }\n").unwrap();
    std::fs::write(project.join("app.packlist"), "data\n").unwrap();
    let (code, out, err) = build_in(&project, &home.0, &["--pack", "app.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let size = |p: &Path| std::fs::metadata(p).unwrap().len();
    let packed = size(&project.join("app")) - size(Path::new(env!("CARGO_BIN_EXE_v2")));
    let (alone, other) = (TempHome::new(), TempHome::new());
    std::fs::rename(project.join("app"), alone.0.join("app")).unwrap();
    std::fs::remove_dir_all(&project).unwrap();
    assert_eq!(run_packed(&alone.0.join("app"), Some(&other.0), &[], &[]), (Some(0), "ran\n".into(), String::new()));
    let copy = find_dir(&other.0.join(".v2/cache/packed"), "data").expect("the project's copy");
    for (name, bytes) in files {
        assert!(std::fs::read(copy.join(name)).unwrap() == bytes, "{name}");
    }
    // Half of the lines at least is saved, whatever Python's files take.
    let raw = Command::new("find").arg(other.0.join(".v2/cache/packed")).args(["-type", "f", "-printf", "%s\n"]).output().unwrap();
    let raw: u64 = String::from_utf8(raw.stdout).unwrap().lines().map(|n| n.parse::<u64>().unwrap()).sum();
    assert!(packed + lines.len() as u64 / 2 < raw, "{packed} {raw}");

    // Under a limit on processes that leaves no thread to start, the build's own thread does it all.
    std::fs::create_dir(home.0.join("few")).unwrap();
    std::fs::write(home.0.join("few/app.packlist"), "lines\n").unwrap();
    std::fs::write(home.0.join("few/lines"), &lines[..3_000_000]).unwrap();
    std::fs::write(home.0.join("few/app.v2"), "@py {\n    import os, resource\n    build = int(open(f\"/proc/{os.getppid()}/stat\").read().rsplit(\") \", 1)[1].split()[1])\n    resource.prlimit(build, resource.RLIMIT_NPROC, (1, 1))\n    print(open(f\"/proc/{build}/cmdline\").read().split(\"\\0\")[1:3])\n}\n").unwrap();
    let (code, out, err) = build_in(&home.0.join("few"), &home.0, &["--pack", "app.v2"]);
    assert!(code == Some(0) && out.starts_with("['build', '--pack']\n"), "{out}{err}");
}

#[test]
fn a_built_program_has_what_it_can_reach_and_the_cache_only_objects() {
    // INTERNALS 23.2, 23.3: the link leaves out what of the runtime nothing in the program reaches.
    let home = home_with(&[("hi.v2", "print(\"hi\")\n"), ("json.v2", "print(from_json(input()))\n")]);
    for name in ["hi", "json"] {
        let (code, out, err) = build_in(&home.0, &home.0, &[&format!("{name}.v2")]);
        assert_eq!(code, Some(0), "{out}{err}");
    }
    let message = "the text ends inside a string";
    assert!(file_holds(&home.0.join("json"), message) && !file_holds(&home.0.join("hi"), message));
    let kept = files_under(&home.0.join(".v2/cache/build"));
    assert!(kept.len() > 10 && kept.iter().all(|(p, ..)| p.extension().is_some_and(|x| x == "o")), "{kept:?}");
    // One that lacks an object, as after a crash in the middle of its deletion, is made again.
    std::fs::remove_file(&kept.iter().find(|(p, ..)| p.ends_with("io.o")).unwrap().0).unwrap();
    let (code, out, err) = build_in(&home.0, &home.0, &["hi.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
}

#[test]
fn what_is_used_stays_in_the_cache() {
    // INTERNALS 15.6: a use marks an entry, by a later start or by one that has been running for months, and a build
    // clears only what nothing used for 60 days.
    needs!("c");
    let a = r#"lang cx { build: "cc {file} -o {out}", ext: "c" }
extern "m" as m {
    #include "six.h"
}
func all() {
    @c {
        #include <stdio.h>
        int main(void) { puts("program"); return 0; }
    }
    @cx {
        #include <stdio.h>
        int main(void) { puts("custom"); return 0; }
    }
    @c lib {
        int twice(int x) { return 2 * x; }
        @export { twice }
    }
    import { twice } from lib
    print(twice(m.SIX))
}
all()
if len(args()) > 0 {
    exec(["sh", "-c", LATER, args()[0]])
    all()
}
"#;
    let block = |n: u32| format!("@c {{\n    int main(void) {{ return {n} - {n}; }}\n}}\n");
    let home = home_with(&[("six.h", "#define SIX 6\n"), ("a.v2", &a.replace("LATER", LATER)), ("b.v2", &block(1)), ("c.v2", &block(2)), ("d.v2", &block(3))]);
    let root = home.0.join(".v2/cache/build");
    let names = || names_in(&root).into_iter().chain(names_in(&root.join("headers"))).collect::<Vec<_>>();
    let ago = |days: u64| {
        let then = std::time::SystemTime::now() - Duration::from_secs(days * 24 * 3600);
        for name in names_in(&root).iter().map(|n| root.join(n)).chain(names_in(&root.join("headers")).iter().map(|n| root.join("headers").join(n))) {
            std::fs::File::open(name).unwrap().set_modified(then).unwrap();
        }
    };
    let run = |args: &[&str], want: &str| assert_eq!(run_in_home(&home.0, args, &[]), (Some(0), want.into(), String::new()));
    let built = |args: &[&str], want: &str| assert_eq!(run_built(&home, "a", args), (Some(0), want.into(), String::new()));
    let said = "program\ncustom\n12\n";
    run(&["a.v2"], said);
    let mut used = names();
    let (code, out, err) = build_in(&home.0, &home.0, &["a.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    // A built program writes its blocks' programs there.
    let before = names();
    built(&[], said);
    used.extend(names().into_iter().filter(|n| !before.contains(n)));
    let there = |mine: &[String]| {
        let left = names();
        assert!(mine.iter().all(|n| left.contains(n)), "{mine:?} {left:?}");
    };
    // Used by a later start.
    ago(61);
    run(&["a.v2"], said);
    built(&[], said);
    run(&["b.v2"], "");
    there(&used);
    assert_eq!((used.len(), names().len()), (7, 8));
    // By one that runs on while another V2 builds: its own stay, and their times say when it last used them.
    let v2 = env!("CARGO_BIN_EXE_v2");
    run(&["a.v2", v2], &said.repeat(2));
    run(&["b.v2"], "");
    there(&used[..5]);
    built(&[v2], &said.repeat(2));
    run(&["c.v2"], "");
    there(&used[5..]);
    ago(61);
    run(&["d.v2"], "");
    assert_eq!(names().len(), 2, "the new one and `headers`: {:?}", names());
}

/// Two months later, in a shell: another V2 (`$0`) builds something new.
const LATER: &str = r#""touch -d '61 days ago' ~/.v2/cache/build/*; echo \"@c { int main(void) { return 0 * $$; } }\" > new.v2; $0 new.v2""#;

#[test]
fn a_go_library_in_use_stays_in_the_cache() {
    // INTERNALS 15.6, as above.
    needs!("go", "c");
    let a = r#"func twice_two() {
    @go lib {
        func twice(x int) int { return 2 * x }
        @export { twice }
    }
    import { twice } from lib
    return twice(2)
}
print(twice_two())
exec(["sh", "-c", LATER, args()[0]])
print(twice_two())
"#;
    let home = home_with(&[("a.v2", &a.replace("LATER", LATER)), ("b.v2", "@c {\n    int main(void) { return 1 - 1; }\n}\n")]);
    let run = |args: &[&str], want: &str| assert_eq!(run_in_home(&home.0, args, &[]), (Some(0), want.into(), String::new()));
    run(&["a.v2", env!("CARGO_BIN_EXE_v2")], "4\n4\n");
    run(&["b.v2"], "");
    let left = files_under(&home.0.join(".v2/cache/build"));
    assert!(left.iter().any(|(p, ..)| p.extension().is_some_and(|x| x == "so")), "{left:?}");
}

#[test]
fn a_copy_of_a_packed_program_goes_with_the_program() {
    // INTERNALS 23.7: when a packed program unpacks, the copies in ~/.v2/cache/packed of one that was built again or
    // deleted go, but not one in use. (Programs with the same files in them share a copy: each has its own here.)
    use std::io::{BufRead, BufReader};
    needs!("lua");
    let (home, other) = (TempHome::new(), TempHome::new());
    let copies = || names_in(&other.0.join(".v2/cache/packed")).len();
    let build = |name: &str, file: &str, then: &str| {
        write_files(&home.0, &[(&format!("{name}.v2"), &format!("@lua {{\n    for line in io.lines('{file}') do print(line) end\n}}\n{then}")), (file, &format!("{file}\n"))]);
        let (code, out, err) = build_in(&home.0, &home.0, &["--pack", &format!("{name}.v2")]);
        assert_eq!(code, Some(0), "{out}{err}");
    };
    let run = |name: &str, want: &str| assert_eq!(run_packed(&home.0.join(name), Some(&other.0), &[], &[]), (Some(0), want.into(), String::new()));
    build("app", "one", "");
    build("b", "two", "");
    run("app", "one\n");
    run("b", "two\n");
    assert_eq!(copies(), 2);
    // A new version, started while the old one runs, of which several started at once: each has the copy locked that stayed.
    build("app", "three", "input()\nprint(\"down\")\n");
    let mut old: Vec<_> = (0..4).map(|_| {
        let mut cmd = program_command(&home.0.join("app"), &other.0);
        cmd.env("PATH", "/nowhere").current_dir(&home.0).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        (BufReader::new(child.stdout.take().unwrap()), child)
    }).collect();
    let said = |out: &mut BufReader<std::process::ChildStdout>| {
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        line
    };
    let mut held = Vec::new();
    for (out, child) in &mut old {
        assert_eq!(said(out), "three\n");
        let open = std::fs::read_dir(format!("/proc/{}/fd", child.id())).unwrap().flatten().filter_map(|f| std::fs::read_link(f.path()).ok());
        let folder = std::fs::canonicalize(other.0.join(".v2/cache/packed")).unwrap();
        held.push(open.filter(|p| p.parent() == Some(&folder) && p.exists()).last());
    }
    assert!(held[0].is_some() && held.iter().all(|h| *h == held[0]), "{held:?}");
    assert_eq!(copies(), 2);
    build("app", "four", "");
    run("app", "four\n");
    assert_eq!(copies(), 3);
    for (out, child) in &mut old {
        child.stdin.take().unwrap().write_all(b"\n").unwrap();
        assert_eq!((said(out).as_str(), child.wait().unwrap().code()), ("down\n", Some(0)));
    }
    std::fs::remove_file(home.0.join("b")).unwrap();
    build("app", "five", "");
    run("app", "five\n");
    assert_eq!(copies(), 1);
}

#[test]
fn a_build_ended_while_it_packs_leaves_nothing_in_the_project() {
    // INTERNALS 23.7: compressing takes a while, and a second Ctrl+C after a server's comes then.
    needs!("py");
    let home = TempHome::new();
    let project = home.0.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("app.v2"), "@py { 1 }\n").unwrap();
    std::fs::write(project.join("app.packlist"), "big\n").unwrap();
    std::fs::File::create(project.join("big")).unwrap().set_len(1 << 30).unwrap();
    let mut cmd = v2_command(&home.0);
    cmd.args(["build", "--pack", "app.v2"]).current_dir(&project).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    // The new program, wherever it is made: a hidden file until it is done. Longer than V2 and a
    // little: its packed files are being written.
    let staged = |dir: &Path| -> bool {
        let v2 = std::fs::metadata(env!("CARGO_BIN_EXE_v2")).unwrap().len();
        std::fs::read_dir(dir).into_iter().flatten().flatten().any(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with('.') && !name.starts_with(".trial") && name.contains(&format!(".tmp{}-", child.id())) && e.metadata().is_ok_and(|m| m.len() > v2 + 100_000)
        })
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    let builds = || std::fs::read_dir(home.0.join(".v2/cache/build")).into_iter().flatten().flatten().map(|e| e.path());
    while !staged(&project) && !builds().any(|d| staged(&d)) {
        assert!(Instant::now() < deadline, "no program is being made");
        std::thread::sleep(Duration::from_millis(1));
    }
    signal(child.id(), libc::SIGINT);
    let status = child.wait().unwrap();
    assert_eq!(std::os::unix::process::ExitStatusExt::signal(&status), Some(libc::SIGINT), "{status:?}");
    let mut left = names_in(&project);
    left.sort();
    assert_eq!(left, ["app.packlist", "app.v2", "big"]);
}

#[test]
fn a_packed_program_carries_node_and_its_packages() {
    // DOCS 15.1, INTERNALS 23.7: ts runs on the packed node too, a package comes from
    // node_modules and a file by its path, and --pack=js leaves Python to the machine.
    needs!("js", "py");
    let home = TempHome::new();
    let project = home.0.join("project");
    std::fs::create_dir_all(project.join("node_modules/tiny")).unwrap();
    std::fs::write(project.join("node_modules/tiny/index.js"), "exports.tiny = () => \"tiny\";\n").unwrap();
    std::fs::write(project.join("own.js"), "exports.own = 7;\n").unwrap();
    std::fs::write(project.join("app.v2"), "import { tiny } from js.tiny\nprint(tiny(), @js { require(\"./own.js\").own }, @ts { const n: number = 1; n })\nif len(args()) == 0 { print(@py { import os; os.system('uname > /dev/null'); 5 }) }\n").unwrap();
    let (code, out, err) = build_in(&project, &home.0, &["app.v2", "--pack=ts"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("\n  project  node_modules/ (1 file), own.js, 1 KB\nnot packed:\n  py  not named in --pack=…: it must be on the machine\n  py  starts sh, uname: they must be on the machine\n"), "{out}");
    let alone = home.0.join("alone");
    std::fs::create_dir(&alone).unwrap();
    std::fs::rename(project.join("app"), alone.join("app")).unwrap();
    std::fs::remove_dir_all(&project).unwrap();
    let other = TempHome::new();
    assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &["x"], &[]), (Some(0), "tiny 7 1\n".into(), String::new()));
    let (code, out, err) = run_packed(&alone.join("app"), Some(&other.0), &[], &[]);
    assert!(code == Some(3) && out == "tiny 7 1\n" && err.contains("LangNotFoundError: language 'py' (Python) not found"), "{code:?} {out} {err}");
}

#[test]
fn a_program_packs_what_its_trial_run_read_and_nothing_private() {
    // INTERNALS 23.7: files given as arguments, in a folder or after `=` too, those the run wrote,
    // and a hidden one of the home folder the script is in stay out, and the report names them;
    // one opened to write and only read goes in. Programs that are started are named, the project's
    // own too where exec() or a compiled block starts them (its exported functions in V2 itself): those
    // don't look in the copy. A module the
    // trial run didn't use says so, and a hint that knows better stays.
    needs!("py");
    let home = TempHome::new();
    let write = |name: &str, text: &str| std::fs::write(home.0.join(name), text).unwrap();
    for folder in [".keys", "data", "out"] {
        std::fs::create_dir(home.0.join(folder)).unwrap();
    }
    for name in ["given.txt", "data/rows.csv", "conf.ini", ".keys/key", "read.txt", "kept.db"] {
        write(name, &format!("mark-{name}"));
    }
    // Every way a run puts a file there: itself, by a name of its own first, V2, another program.
    write("tool.sh", "#!/bin/sh\n: mark-tool\n");
    executable(home.0.join("tool.sh"));
    write("app.v2", r#"@c m {
    #include <stdlib.h>
    int lib(void) { return system("hostname > /dev/null"); }
    @export { lib }
}
import { lib } from m
let f = args()[0]
if f != "-" {
    write_file("v2.txt", "mark" + "-v2")
    exec(["sh", "-c", "echo mark''-exec > exec.txt"])
    exec(["./tool.sh"])
    exec(["sh", "-c", "exec cat /dev/null"])
    @c {
        #include <stdlib.h>
        return system("./tool.sh; ls > /dev/null");
    }
    @c {
        #include <unistd.h>
        execlp("true", "true", (char*)0);
    }
    lib()
    @py(f) {
        import os, subprocess, sys
        open("out/made.txt", "w").write("mark" + "-made")
        open("tmp", "w").write("mark" + "-moved")
        os.replace("tmp", "moved.txt")
        subprocess.run(["sh", "-c", "echo mark''-sub > sub.txt; uname > /dev/null"])
        subprocess.run([sys.executable, "-c", "1"])
        subprocess.run(["python3", "-c", "1"])
        for name in [f, "data/rows.csv", "conf.ini", ".keys/key", "read.txt", "out/made.txt", "moved.txt", "v2.txt", "exec.txt", "sub.txt"]:
            open(name).read()
        open("kept.db", "r+b").read()
    }
} else {
    for m in args()[1:] {
        try { @py(m) { __import__(m) } } catch e { print(e.message + ": " + e.hint) }
    }
    try { import { x } from py.colorsys } catch e { print(e.type + ": " + e.hint) }
    try { import { y } from py.winreg } catch e { print(e.type + ": " + e.hint) }
    try { import { z } from py.v2_no_such } catch e { print(e.message + ": " + e.hint) }
}
"#);
    let (code, out, err) = build_in(&home.0, &home.0, &["--pack", "app.v2", "--", "given.txt", "data", "--conf=conf.ini", "."]);
    assert_eq!(code, Some(0), "{out}{err}");
    let report = "\n  project  kept.db, read.txt, 1 KB\nnot packed:\n  py             starts sh, uname, python3: they must be on the machine\n  exec()         starts sh, tool.sh, cat: they must be on the machine\n  compiled code  starts sh, tool.sh, ls, true, hostname: they must be on the machine\n  project        exec.txt, moved.txt, out/ (1 file), sub.txt, v2.txt: the trial run wrote them\n  project        conf.ini, data/ (1 file), given.txt: arguments of the trial run\n";
    assert!(before_the_list(&out).ends_with(report), "{out}");
    let app = home.0.join("app");
    let marks = ["given.txt", "data/rows.csv", "conf.ini", ".keys/key", "read.txt", "kept.db", "tool", "v2", "exec", "made", "moved", "sub"];
    let held: Vec<&str> = marks.into_iter().filter(|m| file_holds(&app, &format!("mark-{m}"))).collect();
    assert_eq!(held, ["read.txt", "kept.db"]);
    let carried = "this program has only what its trial runs used, and not what it found through variables like PYTHONPATH: build it again with v2 build --pack, with arguments after -- that reach this place";
    let other = TempHome::new();
    let (code, out, err) = run_packed(&app, Some(&other.0), &["-", "colorsys", "v2_no_such", "winreg"], &[]);
    assert_eq!((code, out), (Some(0), format!("No module named 'colorsys': {carried}\nNo module named 'v2_no_such': {carried}\nNo module named 'winreg': 'winreg' is only in Python on Windows\nImportError: {carried}\nImportError: 'winreg' is only in Python on Windows\nNo module named 'v2_no_such': {carried}\n")), "{err}");
    // The shell it started isn't in the copy: its libraries wouldn't be there.
    assert!(!find_dir(&other.0.join(".v2/cache/packed"), "bin").is_some_and(|bin| bin.join("sh").exists()));
}

#[test]
fn a_name_that_leaves_the_project_with_dots_isnt_packed_as_its_file() {
    // INTERNALS 23.7: `../outside.txt` is a file from elsewhere, as its absolute path is, and so
    // are a library and a program named that way; `sub/../data.txt` is the project's.
    needs!("py");
    let home = TempHome::new();
    let write = |name: &str, text: &str| std::fs::write(home.0.join(name), text).unwrap();
    for folder in ["project/sub", "work", ".keys"] {
        std::fs::create_dir_all(home.0.join(folder)).unwrap();
    }
    if !build_library("int seven(void) { return 7; }\n", &home.0.join("libseven.so")) {
        return;
    }
    for name in ["outside.txt", "project/data.txt", ".keys/key"] {
        write(name, &format!("mark-{name}"));
    }
    write("tool", "#!/bin/sh\necho mark-tool\n");
    executable(home.0.join("tool"));
    write("project/app.v2", "extern \"../libseven.so\" as l { int seven(void); }\nprint(l.seven())\n@py {\n    import subprocess\n    subprocess.run([\"../tool\"])\n    print(open(\"../outside.txt\").read(), open(\"sub/../data.txt\").read())\n}\n");
    let project = home.0.join("project");
    let (code, out, err) = build_in(&project, &home.0, &["--pack", "app.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let report = "\n  project  data.txt, 1 KB\nnot packed:\n  py         starts sh, tool: they must be on the machine\n  libraries  libseven.so: it must be on the machine\n  elsewhere  ~/ (1 file)\n";
    assert!(before_the_list(&out).ends_with(report), "{out}");
    let app = project.join("app");
    let held: Vec<&str> = ["outside.txt", "project/data.txt", "tool"].into_iter().filter(|m| file_holds(&app, &format!("mark-{m}"))).collect();
    assert_eq!(held, ["project/data.txt"]);
    let list = std::fs::read_to_string(project.join("app.packlist")).unwrap();
    assert!(!list.lines().any(|l| ["outside.txt", "libseven.so", "/tool"].iter().any(|n| l.ends_with(n))), "{list}");
    // In the home folder itself, what is hidden there isn't the script's by such a name either.
    write("app.v2", "@py {\n    import os\n    os.chdir(\"work\")\n    open(\"../.keys/key\").read()\n}\n");
    let (code, out, err) = build_in(&home.0, &home.0, &["--pack", "app.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(!out.contains("project") && !file_holds(&home.0.join("app"), "mark-.keys"), "{out}");
}

#[test]
fn a_listed_file_the_run_wrote_or_was_given_is_only_packed() {
    // DOCS 15.1: a file the packlist names goes in whatever the trial run did with it, and the
    // report doesn't name it as left out too.
    needs!("py");
    let home = TempHome::new();
    let write = |name: &str, text: &str| std::fs::write(home.0.join(name), text).unwrap();
    write("given.txt", "mark-given");
    write("ot\u{1b}[2Jher.txt", "mark-other");
    write("ap\u{1b}p.packlist", "[project]\ngiven.txt\nwritten.txt\ngone.txt\n");
    write("ap\u{1b}p.v2", "let a = args()\n@py(a) {\n    open(\"written.txt\", \"w\").write(\"mark-written\")\n    open(\"more.txt\", \"w\").write(\"mark\" + \"-more\")\n    for name in a + [\"written.txt\", \"more.txt\"]:\n        open(name).read()\n}\n");
    let (code, out, err) = build_in(&home.0, &home.0, &["--pack", "ap\u{1b}p.v2", "--", "given.txt", "ot\u{1b}[2Jher.txt"]);
    assert_eq!(code, Some(0), "{out}{err}");
    let report = "\n  project  given.txt, written.txt, 1 KB\nnot packed:\n  ap\\u{1b}p.packlist  gone.txt: not there any more\n  project             more.txt: the trial run wrote it\n  project             ot\\u{1b}[2Jher.txt: an argument of the trial run\nap\\u{1b}p.packlist: ";
    assert!(out.contains(report) && out.ends_with(" added\n"), "{out:?}");
}

#[test]
fn a_packed_programs_report_names_files_beside_a_languages_program() {
    // INTERNALS 23.7: a program in a folder of its own takes what it reads there with it, by name;
    // the home folder is no such folder, by whatever path it is reached.
    needs!("py");
    let home = TempHome::new();
    let real = home.0.join("real");
    for folder in ["real/bin", "real/.ssh", "real/work/more", "project"] {
        std::fs::create_dir_all(home.0.join(folder)).unwrap();
    }
    let link = home.0.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let write = |path: &str, text: &str| std::fs::write(home.0.join(path), text).unwrap();
    write("real/.ssh/id", "mark-id");
    write("real/work/customers.csv", "mark-customers");
    write("real/work/more/x.csv", "mark-more");
    let tool = "#!/usr/bin/env python3\nimport os, sys\nd = os.path.dirname(sys.argv[0])\nfor f in open(sys.argv[1]).read().split():\n    print(open(os.path.join(d, f)).read())\n";
    for path in ["real/bin/one", "real/work/two"] {
        write(path, tool);
        executable(home.0.join(path));
    }
    write("project/v2.toml", &format!("[lang.one]\nrun = \"{0}/bin/one {{file}}\"\n[lang.two]\nrun = \"{0}/work/two {{file}}\"\n", link.display()));
    write("project/app.v2", "@one { ../.ssh/id }\n@two { customers.csv more/x.csv }\n");
    for home_folder in [&link, &real] {
        let (code, out, err) = build_in(&home.0.join("project"), home_folder, &["--pack", "app.v2"]);
        assert_eq!(code, Some(0), "{out}{err}");
        assert!(out.contains("/work: customers.csv, more/ (1 file), two, 1 KB\n") && out.contains("\nnot packed:\n  elsewhere  ~/.ssh (1 file)\n"), "{out}");
        let app = home.0.join("project/app");
        assert!(file_holds(&app, "mark-customers") && !file_holds(&app, "mark-id"));
    }
}

#[test]
fn a_packed_program_carries_what_blocks_import_and_extern_loads() {
    // INTERNALS 23.7: a language only a block's `@import` names, and the project's own library,
    // which V2 loads, not a language. A compiled block's program is in there already.
    needs!("py", "js");
    let home = TempHome::new();
    let project = home.0.join("project");
    std::fs::create_dir(&project).unwrap();
    if !build_library("int twice(int n) { return 2 * n; }\n", &project.join("libtwice.so")) {
        return;
    }
    std::fs::write(project.join("app.v2"), "extern \"./libtwice.so\" as t { int twice(int n); }\nprint(t.twice(4))\n@c {\n    #include <stdio.h>\n    int main(void) { puts(\"main\"); return 0; }\n}\n@js {\n    @import { mean } from py.statistics\n    console.log(\"mean\", mean([1, 2, 3]))\n}\n").unwrap();
    let (code, out, err) = build_in(&project, &home.0, &["--pack=py,js", "app.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert!(out.contains("\n  py ") && out.contains("\n  js ") && out.contains("\n  project  libtwice.so, ") && !out.contains("not packed") && !out.contains("\n  c "), "{out}");
    let alone = home.0.join("alone");
    std::fs::create_dir(&alone).unwrap();
    std::fs::rename(project.join("app"), alone.join("app")).unwrap();
    std::fs::remove_dir_all(&project).unwrap();
    let other = TempHome::new();
    assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &[], &[]), (Some(0), "8\nmain\nmean 2\n".into(), String::new()));
}

#[test]
fn a_built_program_finds_the_library_that_a_block_links() {
    // DOCS 11.1, 15.1, INTERNALS 15.7, 23.6, 23.7: in the program's own folder, wherever that is by now, or packed in
    // it, which takes a trial run also where no language needs a program. The flags name it either way, and it finds
    // another one by its own place.
    needs!("c");
    let home = TempHome::new();
    let at = |name: &str| home.0.join(name);
    for dir in ["project", "project/deps", "plain", "packed"] {
        std::fs::create_dir(at(dir)).unwrap();
    }
    let twice = "#include <dlfcn.h>\nint twice(int n) {\n    void* l = dlopen(\"$ORIGIN/deps/libtwo.so\", RTLD_NOW);\n    return l ? ((int (*)(void))dlsym(l, \"two\"))() * n : -1;\n}\n";
    if !build_library("int two(void) { return 2; }\n", &at("project/deps/libtwo.so")) || !build_library(twice, &at("project/libtwice.so")) {
        return;
    }
    let src = "@c n {\n    int twice(int n);\n    int eight(void) { return twice(4); }\n    @export { eight }\n}\nimport { eight } from n\nprint(eight())\n";
    let ext = "extern \"./libtwice.so\" { int twice(int n); }\nprint(twice(4))\n";
    // The copies that `parallel` makes load the block each for itself (5.15).
    let copies = src.replace("print(eight())", "print(parallel(range(6), _ => eight(), workers: 3)[5])");
    write_files(&at("project"), &[("app.v2", src), ("ext.v2", ext), ("copies.v2", &copies)]);
    let other = TempHome::new();
    let works = |exe: PathBuf| assert_eq!(run_packed(&exe, Some(&other.0), &[], &[]), (Some(0), "8\n".into(), String::new()), "{}", exe.display());
    let (by_name, by_path) = ("\"-L./\", \"-ltwice\"", "\"./libtwice.so\"");
    let mut made = Vec::new();
    for (flags, args, to) in [
        (by_name, &["app.v2"][..], "plain/by_name"),
        (by_path, &["app.v2"], "plain/by_path"),
        (by_name, &["copies.v2"], "plain/copies"),
        (by_name, &["--pack", "app.v2"], "packed/by_name"),
        (by_path, &["--pack", "app.v2"], "packed/by_path"),
        (by_name, &["--pack", "ext.v2"], "packed/ext"),
    ] {
        write_files(&at("project"), &[("v2.toml", &format!("[lang.c]\nflags = [{flags}]\n"))]);
        let (code, out, err) = build_in(&at("project"), &home.0, args);
        assert_eq!(code, Some(0), "{out}{err}");
        let name = args.last().unwrap().trim_end_matches(".v2");
        if args.len() == 2 {
            assert!(out.starts_with(&format!("8\nbuilt {name} (1 file)\npacked:\n  project  deps/ (1 file), libtwice.so, ")) && !out.contains("not packed"), "{out}{err}");
        }
        works(at("project").join(name));
        std::fs::rename(at("project").join(name), at(to)).unwrap();
        made.push(at(to));
    }
    for name in ["libtwice.so", "deps"] {
        std::fs::rename(at("project").join(name), at("plain").join(name)).unwrap();
    }
    std::fs::remove_dir_all(at("project")).unwrap();
    made.into_iter().for_each(works);
    // Nothing that a copy needed there stays in the temp folder (20.3).
    std::fs::create_dir(at("tmp")).unwrap();
    assert_eq!(run_packed(&at("plain/copies"), Some(&other.0), &[], &[("TMPDIR", at("tmp").to_str().unwrap())]), (Some(0), "8\n".into(), String::new()));
    assert_eq!(std::fs::read_dir(at("tmp")).unwrap().count(), 0);
    let fails = |env: &[(&str, &str)], says: &str| {
        let (code, out, err) = run_packed(&at("plain/by_name"), Some(&other.0), &[], env);
        assert!((code, out.as_str()) == (Some(1), "") && err.contains("LibraryError: cannot load the library of block 'n': libtwice.so: ") && err.contains(says), "{err}");
    };
    // The way to it is a link in the temp folder.
    fails(&[("TMPDIR", "/no/such/folder")], "; cannot create a private temp folder in /no/such/folder");
    std::fs::remove_file(at("plain/libtwice.so")).unwrap();
    fails(&[], "");
}

#[test]
fn a_library_that_a_flag_names_by_its_path_is_that_file() {
    // DOCS 11.1, INTERNALS 15.7: in a run not another one of its name, and the flags' own `-lNAME` look only where they
    // did without it.
    needs!("c");
    let home = TempHome::new();
    let at = |name: &str| home.0.join(name);
    std::fs::create_dir(at("vendor")).unwrap();
    std::fs::create_dir(at("other")).unwrap();
    if !build_library("int foo(void) { return 1; }\n", &at("vendor/libfoo.so")) {
        return;
    }
    build_library("int bar(void) { return 10; }\n", &at("libbar.so"));
    build_library("int bar(void) { return 90; }\n", &at("other/libbar.so"));
    let src = "@c n {\n    int foo(void); int bar(void);\n    int f(void) { return foo() + bar(); }\n    @export { f }\n}\nimport { f } from n\nprint(f())\n";
    let flags = format!("[lang.c]\nflags = [\"-L./vendor\", \"-lfoo\", \"-Wl,-rpath,{}\", \"./libbar.so\"]\n", at("vendor").display());
    write_files(&home.0, &[("app.v2", src), ("libfoo.a", "no library"), ("v2.toml", &flags)]);
    let eleven = (Some(0), "11\n".to_string(), String::new());
    assert_eq!(run_in_home(&home.0, &["app.v2"], &[("LD_LIBRARY_PATH", at("other").as_os_str())]), eleven);
    let (code, out, err) = build_in(&home.0, &home.0, &["app.v2"]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(run_packed(&at("app"), Some(&home.0), &[], &[]), eleven);
}

#[test]
fn trial_runs_add_up_in_the_packlist() {
    // DOCS 15.1, INTERNALS 23.7: each trial run adds what it used to the list beside the script, and
    // the program has what every one of them used, a language that the last one never started too.
    needs!("py", "js");
    let home = TempHome::new();
    let project = home.0.join("project");
    std::fs::create_dir_all(project.join("sub")).unwrap();
    let write = |name: &str, text: &str| std::fs::write(project.join(name), text).unwrap();
    write("v2.toml", "");
    write("up.py", "import colorsys\nup = 'up'\n");
    for name in ["one", "two"] {
        write(&format!("sub/{name}.js"), &format!("module.exports = \"{name}\";\n"));
    }
    write("sub/app.v2", "if args()[0] == \"py\" {\n    @py {\n        import os, sys\n        sys.path.append(os.path.join(os.path.dirname(__file__), \"..\"))\n        import up\n        print(up.up)\n    }\n} else {\n    print(@js(n: args()[0]) { require(`./${n}.js`) })\n}\n");
    // As fnm has it: the program in a folder whose name is this shell's own, a link to the real one.
    // Python asks for files by that name, Node by the real one.
    let real = |program: &str, args: &[&str]| PathBuf::from(String::from_utf8_lossy(&Command::new(program).args(args).output().unwrap().stdout).trim());
    let node = real("node", &["-p", "fs.realpathSync(process.execPath)"]);
    let python = real("python3", &["-c", "import os, sys; print(os.path.realpath(sys.executable))"]);
    let sub = project.join("sub");
    let build = |shell: &str, arg: &str| {
        let dir = home.0.join(shell);
        std::fs::create_dir(&dir).unwrap();
        let mut cmd = v2_command(&home.0);
        for (var, program) in [("V2_LANG_JS", &node), ("V2_LANG_PY", &python)] {
            std::os::unix::fs::symlink(program.parent().unwrap(), dir.join(var)).unwrap();
            cmd.env(var, dir.join(var).join(program.file_name().unwrap()));
        }
        let (_, out, err) = finish(cmd.args(["build", "--pack", "app.v2", "--", arg]).current_dir(&sub));
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(out.starts_with(&format!("{}\nbuilt app (1 file)\npacked:\n", if arg == "py" { "up" } else { arg })), "{out}{err}");
        (out, std::fs::read_to_string(sub.join("app.packlist")).unwrap())
    };
    let (out, first) = build("shell1", "one");
    assert!(before_the_list(&out).ends_with("\n  project  sub/ (1 file), 1 KB\nnot packed:\n  py  the trial run never started it: it must be on the machine\n"), "{out}");
    assert!(first.starts_with("# What v2 build --pack puts in the program.") && first.contains(&format!("\n\n[js] {}\n", node.display())), "{first}");
    assert!(first.contains("\none.js\n") && !first.contains("shell1") && !first.contains("two.js"), "{first}");
    let (out, second) = build("shell2", "py");
    assert!(out.contains("\n  js ") && out.contains("\n  py ") && before_the_list(&out).ends_with("\n  project  sub/ (1 file), up.py, 1 KB\n"), "{out}");
    let added = second.strip_prefix(&first).expect("only added to");
    assert!(added.starts_with(&format!("\n[py] {}\n", python.display())) && added.contains("\n../up.py\n") && added.contains("/colorsys.py\n"), "{added}");
    assert!(!added.contains("[js]") && !added.contains("shell2"), "{added}");
    let (_, third) = build("shell3", "two");
    assert_eq!(third.strip_prefix(&second), Some(&*format!("\n[js] {}\ntwo.js\n", node.display())));
    let (out, last) = build("shell4", "one");
    assert!(last == third && out.ends_with("\n  project  sub/ (2 files), up.py, 1 KB\n"), "{out}");

    let alone = home.0.join("alone");
    std::fs::create_dir(&alone).unwrap();
    std::fs::rename(sub.join("app"), alone.join("app")).unwrap();
    std::fs::remove_dir_all(&project).unwrap();
    let other = TempHome::new();
    for (arg, said) in [("py", "up\n"), ("one", "one\n"), ("two", "two\n")] {
        assert_eq!(run_packed(&alone.join("app"), Some(&other.0), &[arg], &[]), (Some(0), said.to_string(), String::new()), "{arg}");
    }
}

#[test]
fn builds_at_once_all_add_to_the_packlist() {
    // INTERNALS 23.7: builds of one program at the same time each add what their trial run used,
    // and a line that several of them have to add is there once.
    needs!("lua");
    let home = TempHome::new();
    let project = home.0.join("project");
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("v2.toml"), "").unwrap();
    std::fs::write(project.join("app.v2"), "print(@lua(n: args()[0]) { return io.open(n .. \".txt\"):read() })\n").unwrap();
    let names = ["a", "b", "c", "d", "e", "f"];
    for name in names {
        std::fs::write(project.join(format!("{name}.txt")), format!("text {name}\n")).unwrap();
    }
    let build = |name: &str| start(v2_command(&home.0).args(["build", "--pack", "app.v2", "--", name]).current_dir(&project));
    let mut added = 0;
    for child in names.map(build) {
        let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(120)).unwrap();
        let (text, err) = (String::from_utf8(out.stdout).unwrap(), String::from_utf8(out.stderr).unwrap());
        assert_eq!((out.status.code(), err.as_str()), (Some(0), "v2: trial run: what the script's languages use now goes into the program\n"), "{text}");
        let said = text.lines().last().unwrap().strip_prefix("app.packlist: ").expect("its last line says how many it added");
        added += said.split(' ').next().unwrap().parse::<usize>().unwrap();
    }
    let list = std::fs::read_to_string(project.join("app.packlist")).unwrap();
    let lines: Vec<&str> = list.lines().filter(|l| !l.is_empty() && !l.starts_with(['#', '['])).collect();
    assert_eq!((lines.len(), lines.iter().collect::<std::collections::HashSet<_>>().len()), (added, added), "{list}");
    assert!(list.starts_with("# What v2 build --pack puts in the program.") && list.matches("# What v2").count() == 1, "{list}");
    for name in names {
        assert!(lines.contains(&&*format!("{name}.txt")), "{name}: {list}");
    }
    // The next build has them all, and adds nothing.
    let out = wait_with_timeout(build("a"), Vec::new(), Duration::from_secs(120)).unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("\n  project  a.txt, b.txt, c.txt, d.txt, e.txt, f.txt, 1 KB\n") && std::fs::read_to_string(project.join("app.packlist")).unwrap() == list, "{out:?}");
}

#[test]
fn a_packlist_takes_lines_written_by_hand() {
    // DOCS 15.1, INTERNALS 23.7: what the list names goes in, whatever the run does with it, a folder
    // with all in it; what isn't there is said, and stops the build where it is a language's that
    // the run never started. Another program's lines don't count, nor does another user's list.
    needs!("py");
    let home = TempHome::new();
    let project = home.0.join("project");
    for folder in ["project/all/deep/__pycache__", "project/only", "elsewhere", "bin"] {
        std::fs::create_dir_all(home.0.join(folder)).unwrap();
    }
    let write = |name: &str, text: &str| std::fs::write(home.0.join(name), text).unwrap();
    for name in ["project/arg.txt", "project/made.txt", "project/[id].js", "project/all/a", "project/all/deep/b", "project/all/deep/__pycache__/c", "project/only/d", "project/unnamed", "elsewhere/e"] {
        write(name, &format!("mark-{name}"));
    }
    write("project/app.v2", "write_file(\"made.txt\", \"mark-\" + \"project/made.txt\")\nif args()[0] == \"py\" {\n    @py { import colorsys }\n}\n");
    let list = project.join("app.packlist");
    let build = |args: &[&str], env: &[(&str, &str)]| finish(v2_command(&home.0).args(["build", "--pack", "app.v2", "--"]).args(args).envs(env.iter().copied()).current_dir(&project));
    // glibc's loader, wherever this system has it: never packed.
    let loader = std::fs::canonicalize("/lib64/ld-linux-x86-64.so.2").unwrap();
    let by_hand = format!("arg.txt\nmade.txt\n./[id].js\nall\nonly/.\n{}\ngone.txt\n{}\n", home.0.join("elsewhere/e").display(), loader.display());
    write("project/app.packlist", &by_hand);
    let (code, out, err) = build(&["py", "arg.txt"], &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    let elsewhere = format!("  app.packlist  {}: e, 1 KB\n  py            ", "~/elsewhere");
    assert!(out.contains(&elsewhere) && out.contains("\n  project       [id].js, all/ (2 files), arg.txt, made.txt, 1 KB\n"), "{out}");
    assert!(out.contains("\n  app.packlist  gone.txt: not there any more\n"), "{out}");
    let app = project.join("app");
    let held = |name: &str| file_holds(&app, &format!("mark-{name}"));
    for name in ["project/arg.txt", "project/made.txt", "project/[id].js", "project/all/a", "project/all/deep/b", "elsewhere/e"] {
        assert!(held(name), "{name}");
    }
    for name in ["project/all/deep/__pycache__/c", "project/only/d", "project/unnamed"] {
        assert!(!held(name), "{name}");
    }

    // Python from the list alone; then with a line of its own that names nothing.
    let text = std::fs::read_to_string(&list).unwrap();
    assert!(text.starts_with(&by_hand) && text.contains("/colorsys.py\n"), "{text}");
    let (code, out, err) = build(&["-"], &[]);
    assert!(code == Some(0) && out.contains("\n  py            ") && !out.contains("never started"), "{out}{err}");
    let before = std::fs::read(&app).unwrap();
    write("project/app.packlist", &format!("{text}/nowhere/x.py\n"));
    let (code, out, err) = build(&["-"], &[]);
    assert_eq!((code, out.as_str()), (Some(1), ""), "{err}");
    assert!(err.ends_with("\nv2: nothing is built: the trial run never started py, and files that app.packlist names for it aren't there any more (/nowhere/x.py): give it arguments that reach a py block, or take those lines out\n"), "{err}");
    assert!(std::fs::read(&app).unwrap() == before, "the program that was there stays");
    let (code, out, err) = build(&["py"], &[]);
    assert!(code == Some(0) && out.contains("\n  app.packlist  gone.txt and 1 more: not there any more\n") && !out.contains(" added\n"), "{out}{err}");

    // Python by another name: the lines of the first one aren't its own.
    let python = Command::new("python3").args(["-c", "import colorsys, os, sys; print(sys.executable, os.path.realpath(colorsys.__file__), end='')"]).output().unwrap();
    let python = String::from_utf8(python.stdout).unwrap();
    let (python, module) = python.split_once(' ').unwrap();
    std::os::unix::fs::symlink(python, home.0.join("bin/mine")).unwrap();
    let mine = home.0.join("bin/mine");
    let (code, out, err) = build(&["py"], &[("V2_LANG_PY", mine.to_str().unwrap())]);
    assert!(code == Some(0) && out.contains(" more: used by another program than its language runs on now\n"), "{out}{err}");
    // Those that it uses too go in, and get a line of its own.
    let text = std::fs::read_to_string(&list).unwrap();
    let its = text.split_once(&format!("\n\n[py] {}\n", mine.display())).expect("its section").1;
    assert!(its.contains(&format!("\n{module}\n")) && file_holds(&app, module), "{its}");
    let (code, out, err) = build(&["py"], &[("V2_LANG_PY", mine.to_str().unwrap())]);
    assert!(code == Some(0) && !out.contains(" added\n") && file_holds(&app, module), "{out}{err}");

    // Two languages that use the same files each have them.
    write("project/v2.toml", "[lang.a]\nrun = \"python3 {file}\"\n[lang.b]\nrun = \"python3 {file}\"\n");
    write("project/app.v2", "if args()[0] == \"both\" {\n    @a { import colorsys }\n    @b { import colorsys }\n}\n");
    std::fs::remove_file(&list).unwrap();
    let (code, out, err) = build(&["both"], &[]);
    assert_eq!(code, Some(0), "{out}{err}");
    assert_eq!(std::fs::read_to_string(&list).unwrap().matches(&format!("\n{module}\n")).count(), 2, "{out}");
    let (code, out, err) = build_in(&project, &home.0, &["--pack=b", "app.v2", "--", "none"]);
    assert!(code == Some(0) && file_holds(&app, module), "{out}{err}");
    assert!(out.ends_with("\nnot packed:\n  a  not named in --pack=…: it must be on the machine\n"), "{out}");

    // And two that run on one program of the project, which has no other files.
    write("show.c", "#include <stdio.h>\nint main(int n, char **v) {\n    FILE *f = fopen(v[n - 1], \"r\");\n    for (int c; (c = getc(f)) != EOF;) putchar(c);\n    return 0;\n}\n");
    if !Command::new("cc").arg("-o").arg(project.join("show")).arg(home.0.join("show.c")).status().is_ok_and(|s| s.success()) {
        return;
    }
    write("project/v2.toml", "[lang.a]\nrun = \"./show {file}\"\n[lang.b]\nrun = \"./show {file}\"\n");
    write("project/app.v2", "if args()[0] == \"both\" {\n    @a { one }\n    @b { two }\n}\n");
    std::fs::remove_file(&list).unwrap();
    for arg in ["both", "none"] {
        let (code, out, err) = build(&[arg], &[]);
        assert!(code == Some(0) && !out.contains("not packed"), "{out}{err}");
    }
    // Beside `show`, only a folder that LD_LIBRARY_PATH names may have a line.
    let text = std::fs::read_to_string(&list).unwrap();
    let (a, b) = text.split_once("\n[a] ./show\n").and_then(|(_, t)| t.split_once("\n[b] ./show\n")).expect("their sections");
    assert!([a, b].iter().all(|t| t.lines().filter(|l| !l.ends_with("/.")).eq(["show"])), "{text}");
    std::fs::rename(&project, home.0.join("moved")).unwrap();
    let other = TempHome::new();
    assert_eq!(run_packed(&home.0.join("moved/app"), Some(&other.0), &["both"], &[]), (Some(0), "one\ntwo\n".into(), String::new()));
    std::fs::rename(home.0.join("moved"), &project).unwrap();

    let (code, out, err) = build(&["-"], &[("V2_TEST_UID", "4242")]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(2), "", "v2: app.packlist belongs to another user, and V2 reads only yours or root's: delete it, or build in a folder of your own\n"));
    write("project/app.packlist", "all\n[id].js\n[py\n");
    let (code, out, err) = build(&["-"], &[]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(2), "", "v2: app.packlist:3: not a section's line, as `[py] /usr/bin/python3` is (a file whose name starts with [ is written ./[…)\n"));
}

#[test]
fn a_packlist_keeps_links_and_programs_apart() {
    // INTERNALS 23.7 (12.3's review): a project's file behind a link is named by where it is, and is
    // the project's whichever language is packed; a folder's line has what links in it lead to, never
    // the program itself; a language that the run didn't start is packed only when the list has the
    // program it runs on now; without a program, or without leave to write it, no list.
    use std::os::unix::fs::{symlink, PermissionsExt};
    needs!("py");
    let home = TempHome::new();
    let project = home.0.join("project");
    for folder in ["private", "far/deep", "project/data", "project/tools"] {
        std::fs::create_dir_all(home.0.join(folder)).unwrap();
    }
    let write = |name: &str, text: &str| {
        std::fs::write(home.0.join(name), text).unwrap();
        executable(home.0.join(name));
    };
    write("private/key", "mark-key");
    write("far/deep/f", "mark-far");
    symlink("../private", project.join("conf")).unwrap();
    symlink("../../far", project.join("data/link")).unwrap();
    symlink("..", project.join("data/up")).unwrap();
    let app = project.join("app");
    let list = project.join("app.packlist");
    let build = |args: &[&str]| build_in(&project, &home.0, args);
    let read = || std::fs::read_to_string(&list).unwrap();

    // `sh` reads through the link, Python by the file's real name too.
    write("project/v2.toml", "[lang.x]\nrun = \"sh {file}\"\n");
    write("project/app.v2", "if \"x\" in args() {\n    @x { read l < conf/key; echo \"$l\" }\n}\nif \"py\" in args() {\n    @py { import os; print(open(os.path.realpath(\"conf/key\")).read(), os.path.exists(\"secret\")) }\n}\n");
    let (code, out, err) = build(&["--pack", "app.v2", "--", "x"]);
    assert!(code == Some(0) && out.contains("\n  project  ~/private: key, 1 KB\n") && read().contains("\nconf/key\n"), "{out}{err}\n{}", read());
    let (code, out, err) = build(&["--pack=py", "app.v2", "--", "py"]);
    assert!(code == Some(0) && out.contains("\n  project  ~/private: key, 1 KB\n") && !out.contains("elsewhere") && file_holds(&app, "mark-key"), "{out}{err}");

    // A file that no one may read, only asked about, and a folder where the program goes.
    std::fs::remove_file(&list).unwrap();
    write("project/secret", "");
    std::fs::set_permissions(project.join("secret"), std::fs::Permissions::from_mode(0o000)).unwrap();
    if std::fs::File::open(project.join("secret")).is_err() {
        let (code, out, err) = build(&["--pack", "app.v2", "--", "py"]);
        assert!(code == Some(0) && !out.contains("secret"), "{out}{err}");
        std::fs::set_permissions(&list, std::fs::Permissions::from_mode(0o400)).unwrap();
        let (code, out, err) = build(&["--pack", "app.v2", "--", "x"]);
        assert!(code == Some(1) && out.contains("\n  project  ~/private: key, 1 KB\n"), "{out}{err}");
        assert!(err.ends_with("\nv2: cannot write app.packlist: Permission denied: the next build won't know what this trial run used\n"), "{err}");
        std::fs::remove_file(&list).unwrap();
    }
    std::fs::remove_file(project.join("secret")).unwrap();
    std::fs::remove_file(&app).unwrap();
    std::fs::create_dir(&app).unwrap();
    let (code, _, err) = build(&["--pack", "app.v2", "--", "x"]);
    assert!(code == Some(1) && err.contains("cannot write app") && !list.exists(), "{err}");
    std::fs::remove_dir(&app).unwrap();

    write("project/app.packlist", "data\n");
    let (code, out, err) = build(&["--pack=x", "app.v2", "--", "x"]);
    assert!(code == Some(0) && out.contains("\n  project  ~/far: deep/ (1 file), 1 KB\n") && file_holds(&app, "mark-far"), "{out}{err}");
    write("project/app.packlist", ".\n");
    let (code, out, err) = build(&["--pack=x", "app.v2", "--", "x"]);
    assert!(code == Some(0) && out.contains("\n  project  app.v2, v2.toml, 1 KB\n"), "{out}{err}");

    // Python through a program of its own, as pyenv has it: known again when no block reaches it, and
    // not when another one takes its place.
    let python = Command::new("python3").args(["-c", "import sys; print(sys.executable)"]).output().unwrap();
    let python = String::from_utf8_lossy(&python.stdout).trim().to_string();
    let shim = format!("#!/bin/sh\nexec '{python}' \"$@\"\n");
    write("project/tools/shim", &shim);
    write("project/tools/other", &shim);
    write("project/v2.toml", "[lang.x]\nrun = \"sh {file}\"\n[lang.py]\nprogram = \"tools/now\"\n");
    symlink("shim", project.join("tools/now")).unwrap();
    std::fs::remove_file(&list).unwrap();
    let (code, out, err) = build(&["--pack=py", "app.v2", "--", "py"]);
    assert!(code == Some(0) && read().contains(&format!("\n[py] {python} <- ./tools/now\n")), "{out}{err}\n{}", read());
    let before = read();
    let (code, out, err) = build(&["--pack=py", "app.v2"]);
    assert!(code == Some(0) && out.contains("\n  py ") && read() == before, "{out}{err}");
    let refused = |program: &str| {
        let (code, out, err) = build(&["--pack=py", "app.v2"]);
        let said = format!("\nv2: nothing is built: the trial run never started py, and app.packlist has no files of the program it runs on now ({program}): give it arguments that reach a py block\n");
        assert!(code == Some(1) && out.is_empty() && err.ends_with(&said), "{out}{err}");
    };
    write("project/v2.toml", "[lang.x]\nrun = \"sh {file}\"\n[lang.py]\nprogram = \"tools/other\"\n");
    refused("~/project/tools/other");
    // The same name, a link to another program now.
    write("project/v2.toml", "[lang.x]\nrun = \"sh {file}\"\n[lang.py]\nprogram = \"tools/python\"\n");
    symlink(&python, project.join("tools/python")).unwrap();
    std::fs::remove_file(&list).unwrap();
    let (code, out, err) = build(&["--pack=py", "app.v2", "--", "py"]);
    assert!(code == Some(0) && read().contains("\n[py] ./tools/python\n"), "{out}{err}\n{}", read());
    assert!(!out.contains("project  /") && !out.contains("python3"), "Python is py's: {out}");
    std::fs::remove_file(project.join("tools/python")).unwrap();
    symlink("other", project.join("tools/python")).unwrap();
    refused("~/project/tools/other");

    // A venv of a Python that is left to the machine stays out, its links too.
    let made = Command::new("python3").args(["-m", "venv", "--without-pip"]).arg(project.join(".venv")).status().unwrap();
    assert!(made.success());
    write("project/v2.toml", "[lang.x]\nrun = \"sh {file}\"\n[python]\nvenv = \".venv\"\n");
    std::fs::remove_file(&list).unwrap();
    let (code, out, err) = build(&["--pack=x", "app.v2", "--", "x", "py"]);
    assert!(code == Some(0) && !out.contains(".venv") && !read().contains("python"), "{out}{err}\n{}", read());
}

#[test]
fn a_trial_run_that_fails_builds_nothing() {
    // INTERNALS 23.7: the program that was there stays, and the build's temp folder goes.
    needs!("py");
    let home = TempHome::new();
    let write = |name: &str, text: &str| std::fs::write(home.0.join(name), text).unwrap();
    write("app.v2", "@py { pass }\nif len(args()) > 0 { exit(3) }\n");
    write("app", "the old one");
    let nothing = |args: &[&str], code: i32, said: &str| {
        let (got, out, err) = build_in(&home.0, &home.0, args);
        assert_eq!((got, out.as_str()), (Some(code), ""), "{args:?} {err}");
        assert!(err.ends_with(said), "{args:?}: {err}");
        assert_eq!(std::fs::read_to_string(home.0.join("app")).unwrap(), "the old one");
        assert!(!names_in(&home.0.join(".v2/cache/build")).iter().any(|n| n.starts_with(".tmp-")), "{args:?}");
    };
    nothing(&["--pack", "app.v2", "--", "x"], 1, "\nv2: nothing is built: the trial run ended with exit code 3\n");
    nothing(&["--pack=js", "app.v2"], 2, "v2: --pack=js: the script uses no js\n");
    write("app.v2", "@py { pass }\nif len(args()) > 0 { @js { 1 } }\n@c {\n    int main(void) { return 0; }\n}\n");
    if needs("js") {
        nothing(&["--pack=js", "app.v2"], 1, "\nv2: nothing is built: the trial run never started js, so there is nothing of it to pack: give it arguments that reach a js block, as in v2 build --pack=js FILE -- ARGS\n");
    }
    nothing(&["--pack=c", "app.v2"], 2, "v2: --pack=c: v2 build compiles c blocks into the program, so there is nothing to pack\n");
    // A wrapper gives its program arguments of its own: V2 can't start that one instead.
    write("wrap.sh", "#!/bin/sh\nexec cat \"$1\" /dev/null\n");
    executable(home.0.join("wrap.sh"));
    write("app.v2", "lang w { run: \"./wrap.sh {file}\", ext: \"w\" }\nlet x = @w { hi }\n");
    nothing(&["--pack", "app.v2"], 1, " /dev/null): name the program itself in its command (v2.toml's [lang.w], or its lang statement)\n");
    // Without a home folder to keep it in, the trial run itself asks for Python's version: that isn't the script's.
    write("app.v2", "@py { pass }\n");
    let (code, out, err) = build_in(&home.0, Path::new("/nowhere"), &["--pack", "app.v2"]);
    assert!(code == Some(0) && out.lines().filter(|l| l.starts_with("  ")).all(|l| l.starts_with("  py ")), "{out}{err}");
    std::fs::remove_file(home.0.join("app.packlist")).unwrap();
    // A program with nothing to pack is built without a trial run.
    write("app.v2", "print(\"ran\")\n");
    let (code, out, err) = build_in(&home.0, &home.0, &["--pack", "app.v2"]);
    assert_eq!((code, out.as_str(), err.as_str()), (Some(0), "built app (1 file)\n", "v2: nothing to pack: app.v2 uses no language that needs a program where it runs\n"));
    // Where that one shows that nothing needs to be packed, the program unpacks nothing.
    write("app.v2", "extern \"c\" { int abs(int n); }\nprint(abs(-3))\n");
    let (code, out, err) = build_in(&home.0, &home.0, &["--pack", "app.v2"]);
    assert_eq!((code, out.as_str(), err.lines().count()), (Some(0), "3\nbuilt app (1 file)\n", 1), "{err}");
    let other = TempHome::new();
    assert_eq!(run_packed(&home.0.join("app"), Some(&other.0), &[], &[]), (Some(0), "3\n".into(), String::new()));
    assert!(!other.0.join(".v2/cache/packed").exists());
}

#[test]
fn a_block_that_ends_with_exec_is_packed() {
    // INTERNALS 23.7: what a language's program becomes once it has read the block is a program that the block starts,
    // but for one that is given the block too: then the language's command names a wrapper, which looked into it.
    let home = home_with(&[("wrap.sh", "#!/bin/sh\nread -r line < \"$1\"\nexec cat \"$@\"\n")]);
    executable(home.0.join("wrap.sh"));
    let starts = "  sh  starts uname: it must be on the machine\n";
    for (run, block, says) in [("sh {file}", "exec uname -s", starts), ("sh -c '. {file}'", "exec uname -s", starts), ("./wrap.sh {file}", "Linux", "")] {
        write_files(&home.0, &[("app.v2", &format!("lang sh {{ run: \"{run}\" }}\n@sh {{ {block} }}\n"))]);
        let (code, out, err) = build_in(&home.0, &home.0, &["--pack", "app.v2"]);
        assert!(code == Some(0) && out.starts_with("Linux\nbuilt app (1 file)\npacked:\n  sh  "), "{out}{err}");
        assert_eq!(out.split_once("\nnot packed:\n").map_or("", |(_, rest)| before_the_list(rest)), says, "{out}{err}");
        std::fs::remove_file(home.0.join("app.packlist")).unwrap();
    }
    // One that looked into it and starts the language in two steps, for each block: what the language reads goes in.
    write_files(&home.0, &[("app.v2", "lang sh { run: \"./wrap.sh {file}\" }\n@sh { Linux }\n@sh { again }\n"), ("own.txt", "own\n"), ("wrap.sh", "#!/bin/sh\nread -r line < \"$1\"\nexport block=\"$1\"\nexec sh -c 'exec cat own.txt \"$block\"'\n")]);
    let (code, out, err) = build_in(&home.0, &home.0, &["--pack", "app.v2"]);
    assert!(code == Some(0) && out.contains("\n  project  own.txt, ") && !out.contains("starts"), "{out}{err}");
    // A wrapper that the command names besides the program isn't the block.
    for looks in ["", "read -r line < \"$1\"\n"] {
        write_files(&home.0, &[("app.v2", "lang sh { run: \"sh ./run.sh {file}\" }\n@sh { Linux }\n"), ("run.sh", &format!("{looks}exec cat own.txt \"$1\"\n"))]);
        let (code, _, err) = build_in(&home.0, &home.0, &["--pack", "app.v2"]);
        assert!(code == Some(1) && err.contains("v2: nothing is built: sh can't be packed: its command starts another one with other arguments (/"), "{err}");
    }
}

/// 23.7: the build stops when the program of its trial run does (Ctrl+Z), and goes on with it: one that stopped only
/// after `fg` used to stay stopped, and the build waited for it.
#[test]
fn ctrl_z_stops_a_trial_run_and_its_build() {
    use std::os::unix::process::CommandExt;
    needs!("py");
    let home = home_with(&[("app.v2", "print(@py { 1 })\nwrite_file(\"started\", \"\")\nsleep(2)\nprint(\"end\")\n")]);
    let child = start(v2_command(&home.0).args(["build", "--pack", "app.v2"]).current_dir(&home.0).process_group(0));
    let build = child.id();
    assert!(wait_until(60, || home.0.join("started").exists()));
    let program = children(build)[0];
    signal(build, libc::SIGTSTP);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!stopped(build), "it stopped before its program");
    signal(program, libc::SIGTSTP);
    assert!(wait_until(5, || stopped(build)), "{:?}, {:?}", state(build), state(program));
    signal(build, libc::SIGCONT);
    let out = wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.code() == Some(0) && stdout.starts_with("1\nend\nbuilt app (1 file)\n"), "{stdout}{}", String::from_utf8_lossy(&out.stderr));
    // Where Ctrl+Z was ignored when V2 started (as by a shell without job control), the program ignores it, as in a run.
    std::fs::remove_file(home.0.join("started")).unwrap();
    let mut cmd = v2_command(&home.0);
    cmd.args(["build", "--pack", "app.v2"]).current_dir(&home.0).process_group(0);
    // SAFETY: one call, which may be made between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGTSTP, libc::SIG_IGN);
            Ok(())
        });
    }
    let child = start(&mut cmd);
    let build = child.id();
    assert!(wait_until(60, || home.0.join("started").exists()));
    signal(children(build)[0], libc::SIGTSTP);
    std::thread::sleep(Duration::from_millis(300));
    assert!(!stopped(build), "it stopped, and nothing tells it to go on");
    assert_eq!(wait_with_timeout(child, Vec::new(), Duration::from_secs(60)).unwrap().status.code(), Some(0));
}

#[test]
fn ctrl_c_ends_a_trial_run_and_the_build_goes_on() {
    // INTERNALS 23.7: a server ends no other way. Its worker is stopped before, as Ctrl+Z stops
    // it (6.5): it stays stopped until it is told to go on.
    needs!("py");
    let home = home_with(&[("app.v2", "print(@py { 1 })\nprint(@py { import colorsys; colorsys.__name__ })\nif len(args()) > 0 {\n    @py { import os, time; print(\"serving\", os.getpid(), \"now\", flush=True); time.sleep(60) }\n}\n")]);
    let mut pty = Pty::open(80, 24);
    let mut cmd = v2_command(&home.0);
    cmd.args(["build", "--pack", "app.v2", "--", "serve"]).current_dir(&home.0);
    pty.attach(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let mut seen = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    let worker = |s: &[u8]| -> Option<i32> { String::from_utf8_lossy(s).split_once("serving ")?.1.split_once(" now")?.0.parse().ok() };
    assert!(pty.read_until(&mut seen, deadline, |s| worker(s).is_some()), "{}", String::from_utf8_lossy(&seen));
    let pid = worker(&seen).unwrap();
    let state = || std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap().rsplit_once(") ").unwrap().1.chars().next().unwrap();
    let becomes = |stopped: bool| (0..200).any(|_| {
        std::thread::sleep(Duration::from_millis(10));
        "tT".contains(state()) == stopped
    });
    signal(pid as u32, libc::SIGSTOP);
    assert!(becomes(true), "{}", state());
    std::thread::sleep(Duration::from_millis(200));
    assert!("tT".contains(state()), "still stopped: {}", state());
    signal(pid as u32, libc::SIGCONT);
    assert!(becomes(false), "{}", state());
    pty.master.write_all(&[3]).unwrap();
    let status = pty.wait(&mut child, &mut seen, deadline);
    let seen = String::from_utf8_lossy(&seen);
    assert_eq!(status.and_then(|s| s.code()), Some(0), "{seen}");
    assert!(seen.contains("built app (1 file)"), "{seen}");
    let other = TempHome::new();
    assert_eq!(run_packed(&home.0.join("app"), Some(&other.0), &[], &[]), (Some(0), "1\ncolorsys\n".into(), String::new()));
}
