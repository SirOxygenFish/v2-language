//! `v2 build --pack`'s trial run (INTERNALS 23.7): the built program run once and watched to its
//! end, for the files its languages name in system calls. One thread starts it and traces it
//! with ptrace; a seccomp filter stops only the calls that name a file, so the rest runs at full
//! speed. Which language a process belongs to, the program's own V2 says: before it starts one it
//! calls `mark`, and the next process that thread forks, with all it starts, is that language's.

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsString};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use indexmap::{IndexMap, IndexSet};
use libc::{c_long, c_void, pid_t};

/// The start of the name `mark` asks for, which no file has.
const MARK: &[u8] = b"\x01v2-lang/";
/// `mark`'s name for a program `exec()` starts.
pub const EXEC: &str = "exec()";
/// `mark`'s name for a compiled block's own program, which is in the built program already.
pub const BLOCK: &str = "block()";
/// `mark`'s name for a program V2 asks its version, which the report leaves out.
pub const PROBE: &str = "probe()";

/// What one language did in the trial run.
#[derive(Default, Debug)]
pub struct LangRun {
    /// The command of its first process as V2 gave it, then as its last `exec` had it (a
    /// version manager's shim and `#!/usr/bin/env` run the real program so).
    first: Vec<OsString>,
    last: Vec<OsString>,
    /// The block, or the adapter, once that process has opened it.
    block: Option<PathBuf>,
    /// Each file it named, by absolute path, in order, and whether it was opened (or run), not
    /// only asked about.
    pub files: IndexMap<PathBuf, bool>,
    /// Programs that must be there besides its own: others its processes started, and what
    /// those started; its own too where a process started it by name, from `PATH`.
    pub others: IndexSet<PathBuf>,
}

impl LangRun {
    /// The program V2 started for it, which may have run another one.
    pub fn started(&self) -> Option<&OsString> {
        self.first.first()
    }

    /// The program the language runs on, with the arguments that come before V2's own; `Err` is
    /// the command it ended up as, when V2's arguments aren't its last ones.
    pub fn program(&self) -> Result<Vec<OsString>, String> {
        let mut argv = self.last.clone();
        // The kernel starts a script's interpreter itself, without a call to see.
        for _ in 0..4 {
            let Some((program, arg)) = argv.first().and_then(|p| shebang(Path::new(p))) else { break };
            argv.splice(..0, std::iter::once(program).chain(arg));
        }
        let own = self.first.get(1..).unwrap_or_default();
        let prefix = argv.len().checked_sub(own.len()).filter(|&n| n > 0 && argv[n..] == *own);
        match prefix {
            Some(n) => {
                argv.truncate(n);
                Ok(argv)
            }
            None => Err(super::super::engines::resolve::join_words(&argv)),
        }
    }
}

/// Whether a file is a shared library, by its name: `libm.so`, `libm.so.6`.
pub fn is_library(path: &Path) -> bool {
    path.file_name().map(|n| n.to_string_lossy()).is_some_and(|n| n.ends_with(".so") || n.contains(".so."))
}

/// A script's interpreter and its one argument, from its `#!` line.
pub fn shebang(file: &Path) -> Option<(OsString, Option<OsString>)> {
    let mut head = [0u8; 256];
    let n = std::fs::File::open(file).ok()?.read(&mut head).ok()?;
    let line = head[..n].strip_prefix(b"#!")?.split(|&b| b == b'\n').next()?.trim_ascii();
    let cut = line.iter().position(|b| b.is_ascii_whitespace()).unwrap_or(line.len());
    let (program, arg) = (&line[..cut], line[cut..].trim_ascii());
    let os = |b: &[u8]| OsString::from_vec(b.to_vec());
    (!program.is_empty()).then(|| (os(program), (!arg.is_empty()).then(|| os(arg))))
}

/// How the trial run went.
#[derive(Default, Debug)]
pub struct Trial {
    /// `waitpid`'s status of the program.
    pub status: i32,
    pub langs: IndexMap<String, LangRun>,
    /// The libraries V2's own process opened (`extern`'s, and those compiled blocks link).
    pub libs: IndexSet<PathBuf>,
    /// When it started, as a file's change time: what changed since, the run wrote (or a program
    /// it started did, by any name).
    pub since: (i64, i64),
}

/// The program's side: what this thread starts next is language `lang`'s (or `EXEC`, `BLOCK`).
pub fn mark(lang: &str) {
    let name = CString::new([MARK, lang.as_bytes()].concat()).unwrap_or_default();
    // SAFETY: a NUL-terminated name; the call fails, and only the recorder sees it.
    unsafe { libc::access(name.as_ptr(), libc::F_OK) };
}

/// One process or thread of the trial run.
#[derive(Clone, Default)]
struct Proc {
    /// Its language, if it belongs to one.
    lang: Option<String>,
    /// The language's first process, which V2 started.
    first: bool,
    /// It has run a program (V2's own process: V2), before which its language had `since` files and
    /// other programs.
    runs: bool,
    since: (usize, usize),
    /// Another program that a language or V2 started, or below one: its files are its own.
    other: bool,
    /// What the next process it starts belongs to.
    mark: Option<String>,
    /// The command of the `exec` it asked for last.
    exec: Vec<OsString>,
    /// It was given by its name alone, as `PATH` finds it.
    by_name: bool,
}

const TRACED: [c_long; 14] = [
    libc::SYS_open, libc::SYS_stat, libc::SYS_lstat, libc::SYS_access, libc::SYS_readlink, libc::SYS_execve,
    // From here on: a folder's descriptor first, then the name.
    libc::SYS_openat, libc::SYS_openat2, libc::SYS_newfstatat, libc::SYS_statx, libc::SYS_faccessat, libc::SYS_faccessat2, libc::SYS_readlinkat, libc::SYS_execveat,
];

/// The filter: the calls in `TRACED` stop for the recorder, every other one runs.
fn filter() -> Vec<libc::sock_filter> {
    const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
    let op = |code: u32, jt: u8, jf: u8, k: u32| libc::sock_filter { code: code as u16, jt, jf, k };
    let load = |at: usize| op(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, at as u32);
    let equal = |k: u32, jt: u8, jf: u8| op(libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K, jt, jf, k);
    let ret = |k: u32| op(libc::BPF_RET | libc::BPF_K, 0, 0, k);
    // `struct seccomp_data`: the call's number at 0, the architecture at 4.
    let mut f = vec![load(4), equal(AUDIT_ARCH_X86_64, 1, 0), ret(libc::SECCOMP_RET_ALLOW), load(0)];
    for nr in TRACED {
        f.extend([equal(nr as u32, 0, 1), ret(libc::SECCOMP_RET_TRACE)]);
    }
    f.push(ret(libc::SECCOMP_RET_ALLOW));
    f
}

/// The trial run of `exe`, which its user may end with Ctrl+C (a server has no other end): that
/// Ctrl+C is the program's, not this build's. `Err`: why there is nothing to pack.
pub fn of(exe: &Path, args: &[OsString]) -> Result<Trial, String> {
    // SAFETY: this thread's mask, put back below; every other thread blocks SIGINT already.
    let (int, old) = unsafe {
        let (mut int, mut old): (libc::sigset_t, libc::sigset_t) = (std::mem::zeroed(), std::mem::zeroed());
        libc::sigemptyset(&mut int);
        libc::sigaddset(&mut int, libc::SIGINT);
        libc::pthread_sigmask(libc::SIG_BLOCK, &int, &mut old);
        (int, old)
    };
    // SAFETY: a filled struct; put back below (`run` ignores Ctrl+Z).
    let tstp = unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        libc::sigaction(libc::SIGTSTP, std::ptr::null(), &mut old);
        old
    };
    // Its file, the last thing written before it starts, has the clock files get their times from.
    let since = std::fs::metadata(exe).map(|m| (m.ctime(), m.ctime_nsec())).unwrap_or_default();
    let (exe, args) = (exe.to_path_buf(), args.to_vec());
    let ran = crate::engines::process::spawn_helper(std::thread::Builder::new().name("v2-trial".into()), move || run(&exe, &args));
    let ran = ran.map_err(|e| e.to_string()).and_then(|t| t.join().unwrap_or_else(|_| Err("the recorder failed".into())));
    // SAFETY: takes a SIGINT sent meanwhile, if there is one, then the mask as it was.
    unsafe {
        let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        libc::sigtimedwait(&int, std::ptr::null_mut(), &now);
        libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        libc::sigaction(libc::SIGTSTP, &tstp, std::ptr::null_mut());
    }
    let mut trial = ran.map_err(|why| format!("the trial run can't be watched: {why}"))?;
    trial.since = since;
    let status = trial.status;
    match (libc::WIFEXITED(status), libc::WEXITSTATUS(status), libc::WTERMSIG(status)) {
        (true, 0 | 130, _) | (false, _, libc::SIGINT) => Ok(trial),
        (true, code, _) => Err(format!("the trial run ended with exit code {code}")),
        (false, _, sig) => Err(format!("the trial run was ended by {}", crate::engines::process::signal_name(sig).unwrap_or_else(|| format!("signal {sig}")))),
    }
}

/// `exe` run with `args` (its own name first) and watched until it ends; `Err` is why it can't be.
/// Called on a thread of its own: it waits for every child of its thread, and what the program
/// left running dies when the thread ends (`PTRACE_O_EXITKILL`).
fn run(exe: &Path, args: &[OsString]) -> Result<Trial, String> {
    let nul = |s: &std::ffi::OsStr| CString::new(s.as_bytes()).map_err(|_| "an argument holds a NUL character".to_string());
    let exe = nul(exe.as_os_str())?;
    let argv = args.iter().map(|a| nul(a)).collect::<Result<Vec<_>, _>>()?;
    let told = |what: &str, e: &std::io::Error| format!("{what}: {}", crate::syntax::span::os_message(e));
    let (main, mut why) = start(&exe, &argv).map_err(|(what, e)| told(what, &e))?;
    // Ctrl+Z is the program's alone now: this build stops when it does (`stopped`). One that was ignored when V2
    // started is so for the program too, as in a run.
    // SAFETY: a plain signal's action.
    unsafe { libc::signal(libc::SIGTSTP, libc::SIG_IGN) };
    let mut rec = Recorder { main, ..Recorder::default() };
    rec.procs.insert(main, Proc::default());
    loop {
        let mut status = 0;
        // SAFETY: waits for this thread's children and tracees.
        let pid = unsafe { libc::waitpid(-1, &mut status, libc::__WALL | libc::__WNOTHREAD) };
        if pid < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err("the trial run got lost".into());
        }
        if !libc::WIFSTOPPED(status) {
            rec.procs.remove(&pid);
            if pid == main {
                let mut e = [0u8; 4];
                return match why.read_exact(&mut e) {
                    Ok(()) => Err(told("cannot start it", &std::io::Error::from_raw_os_error(i32::from_le_bytes(e)))),
                    Err(_) => {
                        rec.langs.shift_remove(PROBE);
                        Ok(Trial { status, langs: rec.langs, libs: rec.libs, ..Trial::default() })
                    }
                };
            }
            continue;
        }
        rec.stopped(pid, libc::WSTOPSIG(status), status >> 16);
    }
}

/// The program started and traced, and a pipe that has the error of an `exec` that failed.
/// `Err`: what failed, and why.
fn start(exe: &CStr, argv: &[CString]) -> Result<(pid_t, std::io::PipeReader), (&'static str, std::io::Error)> {
    let mut argp: Vec<*const libc::c_char> = argv.iter().map(|a| a.as_ptr()).collect();
    argp.push(std::ptr::null());
    let mut filter = filter();
    let prog = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
    const PIPE: &str = "cannot make a pipe";
    let (gate, mut open) = std::io::pipe().map_err(|e| (PIPE, e))?;
    let (why, tell) = std::io::pipe().map_err(|e| (PIPE, e))?;
    let (gate_fd, open_fd, tell_fd) = (gate.as_raw_fd(), open.as_raw_fd(), tell.as_raw_fd());
    // SAFETY: only async-signal-safe calls between fork and exec, on memory made before.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        unsafe {
            let mut none: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut none);
            libc::sigprocmask(libc::SIG_SETMASK, &none, std::ptr::null_mut());
            for sig in [libc::SIGPIPE, libc::SIGXFSZ] {
                libc::signal(sig, libc::SIG_DFL);
            }
            // Until the recorder watches it: nothing to read when it can't, and it ends.
            libc::close(open_fd);
            let mut byte = 0u8;
            if libc::read(gate_fd, (&mut byte as *mut u8).cast::<c_void>(), 1) != 1 {
                libc::_exit(127);
            }
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0
                && libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog as *const libc::sock_fprog) == 0
            {
                libc::execv(exe.as_ptr(), argp.as_ptr());
            }
            let e = *libc::__errno_location();
            libc::write(tell_fd, (&e as *const i32).cast::<c_void>(), 4);
            libc::_exit(127);
        }
    }
    if pid < 0 {
        return Err(("cannot start it", std::io::Error::last_os_error()));
    }
    drop((gate, tell));
    let options = libc::PTRACE_O_TRACESECCOMP | libc::PTRACE_O_TRACEFORK | libc::PTRACE_O_TRACEVFORK | libc::PTRACE_O_TRACECLONE | libc::PTRACE_O_TRACEEXEC | libc::PTRACE_O_EXITKILL;
    // SAFETY: this thread's own child.
    if unsafe { libc::ptrace(libc::PTRACE_SEIZE, pid, 0, options as c_long) } != 0 {
        let e = std::io::Error::last_os_error();
        drop(open);
        // SAFETY: the child ends at its empty gate.
        unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) };
        return Err(("cannot watch it (ptrace)", e));
    }
    let _ = open.write_all(&[1]);
    Ok((pid, why))
}

#[derive(Default)]
struct Recorder {
    /// The program itself.
    main: pid_t,
    procs: HashMap<pid_t, Proc>,
    /// Processes that stopped before their parent's fork was seen, so whose is unknown yet.
    early: HashSet<pid_t>,
    langs: IndexMap<String, LangRun>,
    libs: IndexSet<PathBuf>,
}

impl Recorder {
    /// `pid` stopped with `sig` for `event` (0: a signal on its way to it).
    fn stopped(&mut self, pid: pid_t, sig: i32, event: i32) {
        match event {
            libc::PTRACE_EVENT_SECCOMP => {
                self.call(pid);
                resume(pid, 0);
            }
            libc::PTRACE_EVENT_FORK | libc::PTRACE_EVENT_VFORK | libc::PTRACE_EVENT_CLONE => {
                let child = event_message(pid) as pid_t;
                let parent = self.procs.entry(pid).or_default();
                let new = match parent.mark.take() {
                    Some(lang) => Proc { lang: Some(lang), first: true, ..Proc::default() },
                    None => Proc { lang: parent.lang.clone(), other: parent.other, runs: parent.runs, ..Proc::default() },
                };
                self.procs.insert(child, new);
                if self.early.remove(&child) {
                    resume(child, 0);
                }
                resume(pid, 0);
            }
            libc::PTRACE_EVENT_EXEC => {
                // The thread that called it, which goes on as `pid`.
                let was = event_message(pid) as pid_t;
                let argv = self.procs.get_mut(&was).map(|p| std::mem::take(&mut p.exec)).unwrap_or_default();
                self.ran(pid, argv);
                resume(pid, 0);
            }
            libc::PTRACE_EVENT_STOP => match sig {
                // Stopped as Ctrl+Z stops it (V2 stops its workers with itself): it stays so until SIGCONT, and this
                // build, which the shell waits for, stops and goes on with the program itself.
                // SAFETY: a tracee of this thread, in a group stop; plain signals.
                libc::SIGSTOP | libc::SIGTSTP | libc::SIGTTIN | libc::SIGTTOU => unsafe {
                    libc::ptrace(libc::PTRACE_LISTEN, pid, 0, 0);
                    if pid == self.main {
                        libc::raise(libc::SIGSTOP);
                        libc::kill(pid, libc::SIGCONT);
                    }
                },
                _ if !self.procs.contains_key(&pid) => {
                    self.early.insert(pid);
                }
                _ => resume(pid, 0),
            },
            0 => resume(pid, sig),
            _ => resume(pid, 0),
        }
    }

    /// `pid` runs the program of `argv` (its path first) now.
    fn ran(&mut self, pid: pid_t, argv: Vec<OsString>) {
        let Some(p) = self.procs.get_mut(&pid) else { return };
        let lang = match p.lang.clone() {
            Some(lang) => lang,
            // V2 itself; then a program that a compiled block's function, or an `extern` one, starts in it.
            None if !std::mem::replace(&mut p.runs, true) => return,
            None => {
                p.other = true;
                BLOCK.into()
            }
        };
        let Some(program) = argv.first().map(PathBuf::from) else { return };
        let run = self.langs.entry(lang.clone()).or_default();
        // A script's interpreter too, which the kernel starts.
        let another = |run: &mut LangRun| run.others.extend(shebang(&program).map(|(p, _)| p.into()).into_iter().chain([program.clone()]));
        // A shim becomes the language's program; exec() and a compiled block have none. One that read the block was that
        // program already, and its block became another one, unless this one is given the block too (`pipx run`).
        let given = |b: &PathBuf| argv.iter().any(|a| a.to_string_lossy().contains(&*b.to_string_lossy()));
        if p.first && !(p.runs && (lang == EXEC || lang == BLOCK || run.block.as_ref().is_some_and(|b| !given(b)))) {
            p.other = false;
            if std::mem::replace(&mut p.runs, true) {
                // What the shim before it used: the language starts without that.
                run.files.truncate(p.since.0);
                run.others.truncate(p.since.1);
            } else {
                run.first = argv.clone();
                run.block = None;
            }
            run.last = argv;
            if lang == EXEC {
                another(run);
            }
        } else {
            // A process the language started runs its own program again, or another's.
            let real = |f: &Path| std::fs::canonicalize(f).unwrap_or_else(|_| f.into());
            p.other = p.other || run.last.first().is_none_or(|own| real(Path::new(own)) != real(&program));
            if p.other || p.by_name {
                another(run);
            } else {
                run.files.insert(program, true);
            }
        }
    }

    /// `pid` is about to make one of the `TRACED` calls.
    fn call(&mut self, pid: pid_t) {
        // SAFETY: a zeroed struct of integers, filled for a stopped tracee of this thread.
        let mut r: libc::user_regs_struct = unsafe { std::mem::zeroed() };
        if unsafe { libc::ptrace(libc::PTRACE_GETREGS, pid, 0, &mut r) } != 0 {
            return;
        }
        let nr = r.orig_rax as c_long;
        let Some(at) = TRACED.iter().position(|&n| n == nr) else { return };
        let from_folder = at >= 6;
        let Some(name) = text_at(pid, if from_folder { r.rsi } else { r.rdi }).filter(|n| !n.is_empty()) else { return };
        let p = self.procs.entry(pid).or_default();
        if let Some(lang) = name.strip_prefix(MARK) {
            p.mark = Some(String::from_utf8_lossy(lang).into_owned());
            return;
        }
        let exec = matches!(nr, libc::SYS_execve | libc::SYS_execveat);
        if p.other && !exec {
            return;
        }
        let path = if name[0] == b'/' {
            PathBuf::from(OsString::from_vec(name))
        } else {
            let folder = r.rdi as i32;
            let link = if from_folder && folder != libc::AT_FDCWD { format!("/proc/{pid}/fd/{folder}") } else { format!("/proc/{pid}/cwd") };
            let Ok(base) = std::fs::read_link(link) else { return };
            base.join(OsString::from_vec(name))
        };
        let opened = matches!(nr, libc::SYS_open | libc::SYS_openat | libc::SYS_openat2);
        let Some(lang) = p.lang.clone() else {
            if exec {
                p.exec = vec![path.into_os_string()];
            } else if opened && is_library(&path) {
                self.libs.insert(path);
            }
            return;
        };
        let run = self.langs.entry(lang).or_default();
        if exec {
            // `ran` says whose program it is, if it starts.
            if !p.runs {
                p.since = (run.files.len(), run.others.len());
            }
            let mut argv = words_at(pid, if nr == libc::SYS_execve { r.rsi } else { r.rdx });
            p.by_name = argv.first().is_some_and(|a| !a.as_bytes().contains(&b'/'));
            argv.splice(..argv.len().min(1), [path.into_os_string()]);
            p.exec = argv;
        } else {
            // (V2 wrote it into the program's run folder: 20.3.)
            if opened && path.to_string_lossy().contains(&format!("/v2-{}-", self.main)) {
                run.block.get_or_insert_with(|| path.clone());
            }
            *run.files.entry(path).or_default() |= opened;
        }
    }
}

/// Lets a stopped tracee go on, with signal `sig` (0: none). One that is gone meanwhile is fine.
fn resume(pid: pid_t, sig: i32) {
    // SAFETY: a tracee of this thread.
    unsafe { libc::ptrace(libc::PTRACE_CONT, pid, 0, c_long::from(sig)) };
}

fn event_message(pid: pid_t) -> libc::c_ulong {
    let mut m: libc::c_ulong = 0;
    // SAFETY: a stopped tracee of this thread; `m` is written.
    unsafe { libc::ptrace(libc::PTRACE_GETEVENTMSG, pid, 0, &mut m) };
    m
}

/// Up to `n` bytes of `pid`'s memory at `addr`: fewer where it ends.
fn read_at(pid: pid_t, addr: u64, n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let here = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: n };
    let there = libc::iovec { iov_base: addr as *mut c_void, iov_len: n };
    // SAFETY: writes at most `n` bytes into `buf`; the other address is only read, in `pid`.
    let got = unsafe { libc::process_vm_readv(pid, &here, 1, &there, 1, 0) };
    buf.truncate(got.max(0) as usize);
    buf
}

/// The NUL-terminated bytes at `addr`, without the NUL: `None` when they can't be read or are
/// longer than an argument may be (128 KB).
fn text_at(pid: pid_t, mut addr: u64) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    while out.len() <= 128 << 10 {
        // Never past a page the text may end in: the next one may not be there.
        let part = read_at(pid, addr, 4096 - (addr % 4096) as usize);
        if part.is_empty() {
            return None;
        }
        if let Some(end) = part.iter().position(|&b| b == 0) {
            out.extend_from_slice(&part[..end]);
            return Some(out);
        }
        addr += part.len() as u64;
        out.extend(part);
    }
    None
}

/// An `argv` at `addr`.
fn words_at(pid: pid_t, addr: u64) -> Vec<OsString> {
    let mut words = Vec::new();
    for i in 0.. {
        let at: Option<[u8; 8]> = read_at(pid, addr + 8 * i, 8).try_into().ok();
        match at.map(u64::from_le_bytes).filter(|&p| p != 0).and_then(|p| text_at(pid, p)) {
            Some(w) => words.push(OsString::from_vec(w)),
            None => break,
        }
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 23.7: the build ignores Ctrl+Z only while the program runs.
    #[test]
    fn ctrl_z_is_as_it_was_after_a_trial_run() {
        // SAFETY: a zeroed struct, which the call fills.
        let now = || unsafe {
            let mut is: libc::sigaction = std::mem::zeroed();
            libc::sigaction(libc::SIGTSTP, std::ptr::null(), &mut is);
            is.sa_sigaction
        };
        let before = now();
        assert_ne!(before, libc::SIG_IGN);
        of(Path::new("/bin/true"), &["true".into()]).unwrap();
        assert_eq!(now(), before);
    }
}
