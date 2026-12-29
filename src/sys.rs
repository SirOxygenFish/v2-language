//! System calls as safe functions, each with the one `unsafe` it needs, so that the rest of V2 calls the system without
//! any. What std does the same way is called there and not here.
//!
//! In a signal handler, and in a new process between `fork` and `exec` or `_exit`, only what is async-signal-safe may
//! run. The functions marked so are: they don't allocate, lock, format or panic, and must stay that way. `fork` isn't
//! here: what the new process may do depends on the locks that every thread held, which no safe function can promise.

use std::ffi::{c_int, c_short, c_void, CStr, CString, OsStr};
use std::fs::File;
use std::io;
use std::mem::{zeroed, ManuallyDrop};
use std::ops::{Deref, DerefMut, Range};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::{parent_id, CommandExt};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering::SeqCst};

use libc::{pid_t, termios};

/// What a call gave, or its error when that is -1: errno is read before anything can change it. (Async-signal-safe.)
fn checked(r: c_int) -> io::Result<c_int> {
    if r == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(r)
}

// -- this process -------------------------------------------------------------------------------------

/// Ends the process at once. std has nothing like it: `std::process::exit` first runs C's exit handlers, which write out
/// what C's streams hold and run what a library registered. (Async-signal-safe.)
pub fn hard_exit(code: i32) -> ! {
    // SAFETY: it takes a number, and no code of this process runs after it.
    unsafe { libc::_exit(code) }
}

/// The user this process acts as (the effective uid).
pub fn effective_user() -> u32 {
    // SAFETY: a query without arguments, which can't fail.
    unsafe { libc::geteuid() }
}

/// The address-space limit (`ulimit -v`) in bytes, if one is set.
pub fn address_limit() -> Option<u64> {
    let mut r = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: it writes the limit's two numbers into `r`.
    let known = unsafe { libc::getrlimit(libc::RLIMIT_AS, &mut r) } == 0;
    (known && r.rlim_cur != libc::RLIM_INFINITY).then_some(r.rlim_cur)
}

/// A signal that ends this process leaves no core file.
pub fn no_core_file() {
    let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
    // SAFETY: it reads the two numbers of `none`.
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) };
}

/// glibc's `malloc` makes no arena besides its first, each of which would hold 64 MiB of address space.
///
/// # Safety
/// No other thread runs yet: one that allocates would read the number that this sets.
pub unsafe fn one_malloc_arena() {
    libc::mallopt(libc::M_ARENA_MAX, 1);
}

/// This process gets `sig` when the thread that started it ends. (Async-signal-safe.)
pub fn die_with_parent(sig: c_int) -> io::Result<()> {
    // SAFETY: PR_SET_PDEATHSIG takes one more number, the signal's.
    checked(unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, sig) }).map(drop)
}

/// CLOCK_MONOTONIC in seconds. (`Instant` doesn't tell that number, and a built program's compiled code notes it: 23.6.)
pub fn monotonic() -> f64 {
    let mut t = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: it writes the time into `t`.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec as f64 + t.tv_nsec as f64 / 1e9
}

/// 16 random bytes from the system.
pub fn random16() -> io::Result<[u8; 16]> {
    let mut b = [0; 16];
    // SAFETY: it writes that many bytes, all of them `b`'s.
    checked(unsafe { libc::getentropy(b.as_mut_ptr().cast(), b.len()) })?;
    Ok(b)
}

/// Where the program or library was loaded that has `address` in it; `None` for an address outside them.
pub fn object_at(address: usize) -> Option<usize> {
    // SAFETY: dladdr doesn't read at the address, only compares it with where each object is, and fills the zeroed struct.
    unsafe {
        let mut info: libc::Dl_info = zeroed();
        (libc::dladdr(address as *const c_void, &mut info) != 0).then_some(info.dli_fbase as usize)
    }
}

/// The home folder of the user `name`, from the user database.
pub fn home_of(name: &str) -> Option<PathBuf> {
    let name = CString::new(name).ok()?;
    let mut text = vec![0; 16 * 1024];
    // SAFETY: getpwnam_r fills the zeroed `user`, puts its texts in `text`, whose size it is told, and points `found` to
    // `user` when there is one. Its folder is NUL-terminated, and copied before `text` goes.
    unsafe {
        let (mut user, mut found): (libc::passwd, _) = (zeroed(), null_mut());
        if libc::getpwnam_r(name.as_ptr(), &mut user, text.as_mut_ptr(), text.len(), &mut found) != 0 || found.is_null() || user.pw_dir.is_null() {
            return None;
        }
        Some(PathBuf::from(OsStr::from_bytes(CStr::from_ptr(user.pw_dir).to_bytes())))
    }
}

// -- other processes ----------------------------------------------------------------------------------

/// Sends `sig` to the process `pid`, or to the process group `-pid`; 0 only asks whether it is there.
/// (Async-signal-safe.)
pub fn kill(pid: pid_t, sig: c_int) -> io::Result<()> {
    // SAFETY: two numbers: a process that isn't there, or isn't ours to signal, is an error.
    checked(unsafe { libc::kill(pid, sig) }).map(drop)
}

/// Waits as `flags` say until the child `pid` (-1: one of them) changes, and reaps one that ended: its pid and status. A
/// signal ends the wait with its error.
pub fn wait_pid(pid: pid_t, flags: c_int) -> io::Result<(pid_t, c_int)> {
    let mut status = 0;
    // SAFETY: it writes one int, `status`.
    let pid = checked(unsafe { libc::waitpid(pid, &mut status, flags) })?;
    Ok((pid, status))
}

/// How the child `pid` changed, of the ways that `flags` name (`WEXITED`, `WSTOPPED`): the `CLD_…` and its exit code or
/// signal; `None` when it didn't (with `WNOHANG`). It stays to be reaped. A signal ends the wait with its error.
pub fn child_state(pid: pid_t, flags: c_int) -> io::Result<Option<(c_int, c_int)>> {
    // SAFETY: waitid fills the zeroed struct as for SIGCHLD, whose fields are the ones read; it stays zeros, and so
    // without a pid, when no child changed.
    unsafe {
        let mut info: libc::siginfo_t = zeroed();
        checked(libc::waitid(libc::P_PID, pid as libc::id_t, &mut info, flags | libc::WNOWAIT))?;
        Ok((info.si_pid() != 0).then(|| (info.si_code, info.si_status())))
    }
}

/// The session that the process `pid` is in; `None` when there is no such process.
pub fn session_of(pid: pid_t) -> Option<pid_t> {
    // SAFETY: a number in and one out.
    checked(unsafe { libc::getsid(pid) }).ok()
}

/// Whether this process is in the group that leads its session: no shell could continue it once it is stopped.
pub fn in_leading_group() -> bool {
    // SAFETY: two queries.
    unsafe { libc::getpgrp() == libc::getsid(0) }
}

/// Starts `cmd`'s program as the leader of a session of its own (it has no controlling terminal), which is killed when
/// this thread ends (8.3). It gets `keep`, at most 8 descriptors, at 3, 4, … in order.
pub fn spawn_in_session(mut cmd: Command, keep: &[BorrowedFd]) -> io::Result<Child> {
    let host = std::process::id();
    // With 3, 4, … in use, the socket by which std hears from the new process that `exec` failed isn't one of them.
    let _taken = keep.iter().map(|fd| fd.try_clone_to_owned()).collect::<io::Result<Vec<_>>>()?;
    let keep: Vec<RawFd> = keep.iter().map(|fd| fd.as_raw_fd()).collect();
    // SAFETY: only async-signal-safe calls between fork and exec, on what was made before: they take numbers and change
    // the new process alone, where nothing else uses the descriptors that `dup2` closes (`_taken`).
    unsafe {
        cmd.pre_exec(move || {
            checked(libc::setsid())?;
            // V2 ignores SIGXFSZ; the programs it starts behave as they would anywhere.
            set_action(libc::SIGXFSZ, &Action::DEFAULT);
            // Numbers below 10, which every /bin/sh can name (dash reads one digit), whatever else V2 has open. Each is
            // first copied above 9, so placing one never closes another; the copies and the originals close at
            // exec, and dup2's targets don't.
            let mut high = [0; 8];
            for (copy, &fd) in high.iter_mut().zip(&keep) {
                *copy = checked(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 10))?;
            }
            for (i, &fd) in high.iter().enumerate().take(keep.len()) {
                checked(libc::dup2(fd, 3 + i as c_int))?;
            }
            die_with_parent(libc::SIGKILL)?;
            if parent_id() != host {
                hard_exit(1);
            }
            Ok(())
        });
    }
    cmd.spawn()
}

/// The program that `cmd` starts is in a session of its own and gives way to others (nice 10).
pub fn in_background(cmd: &mut Command) {
    // SAFETY: two async-signal-safe calls, which take numbers and change the new process alone.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            libc::setpriority(libc::PRIO_PROCESS, 0, 10);
            Ok(())
        });
    }
}

// -- signals ------------------------------------------------------------------------------------------

/// What a signal does to this process.
#[derive(Clone, Copy)]
pub struct Action(libc::sigaction);

impl Action {
    pub const DEFAULT: Action = Action::plain(libc::SIG_DFL);
    pub const IGNORE: Action = Action::plain(libc::SIG_IGN);

    /// No flags, and no signal blocked meanwhile.
    const fn plain(handler: libc::sighandler_t) -> Action {
        // SAFETY: numbers and a function pointer that may be missing, for all of which zeros are a value.
        let mut a: libc::sigaction = unsafe { zeroed() };
        a.sa_sigaction = handler;
        Action(a)
    }

    /// The address of its handler, `SIG_DFL` or `SIG_IGN`.
    pub fn handler(&self) -> usize {
        self.0.sa_sigaction
    }

    /// Whether its handler is given more than the signal's number.
    pub fn gets_info(&self) -> bool {
        self.0.sa_flags & libc::SA_SIGINFO != 0
    }
}

/// What `sig` does now. (Async-signal-safe.)
pub fn action(sig: c_int) -> Action {
    let mut now = Action::DEFAULT;
    // SAFETY: without a new action it only writes the one there is into `now`.
    unsafe { libc::sigaction(sig, null(), &mut now.0) };
    now
}

/// `sig` does `new` from now on: what it did before. (Async-signal-safe.)
pub fn set_action(sig: c_int, new: &Action) -> Action {
    let mut old = Action::DEFAULT;
    // SAFETY: an `Action` has no handler, one that this process had before (whose code is still there: V2 never unloads a
    // library, `ffi/lib.rs`), or one that the caller of `handle` or `handle_crash` answers for.
    unsafe { libc::sigaction(sig, &new.0, &mut old.0) };
    old
}

/// `sig` runs `handler` from now on: what it did before. (Async-signal-safe.)
///
/// # Safety
/// `handler` may run between any two instructions of a thread that gets the signal: it does only what is
/// async-signal-safe.
pub unsafe fn handle(sig: c_int, handler: extern "C" fn(c_int)) -> Action {
    set_action(sig, &Action::plain(handler as usize))
}

/// `sig`, one that a crash sends, runs `handler` from now on. It is told where and why, runs on the stack that
/// `handlers_own_stack` made, and a crash inside it comes to it too (SA_NODEFER).
///
/// # Safety
/// `handler` may run between any two instructions, those of its own too.
pub unsafe fn handle_crash(sig: c_int, handler: unsafe extern "C" fn(c_int, *mut libc::siginfo_t, *mut c_void)) {
    let mut new = Action::plain(handler as usize);
    new.0.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
    set_action(sig, &new);
}

/// An interrupt signal came (6.5). Machine code and a built program's compiled code read it in place.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// The first interrupt signal that came; 0: none yet.
pub static SIGNALED: AtomicI32 = AtomicI32::new(0);
/// Ctrl+Z (SIGTSTP) came.
pub static SUSPEND: AtomicBool = AtomicBool::new(false);

/// `sig` sets `SUSPEND` from now on if it is SIGTSTP, else `INTERRUPTED` and `SIGNALED`; nothing else happens in the
/// handler.
pub fn note_signal(sig: c_int) {
    extern "C" fn note(sig: c_int) {
        if sig == libc::SIGTSTP {
            return SUSPEND.store(true, SeqCst);
        }
        let _ = SIGNALED.compare_exchange(0, sig, SeqCst, SeqCst);
        INTERRUPTED.store(true, SeqCst);
    }
    // SAFETY: it only stores to atomics.
    unsafe { handle(sig, note) };
}

/// Sends `sig` to this thread. (Async-signal-safe.)
pub fn raise(sig: c_int) {
    // SAFETY: it takes a number; what runs is the action that the signal has.
    unsafe { libc::raise(sig) };
}

/// The set of `signals`. (Async-signal-safe.)
fn set_of(signals: &[c_int]) -> libc::sigset_t {
    // SAFETY: a zeroed set, emptied by its own call; a number that is no signal isn't added.
    unsafe {
        let mut set: libc::sigset_t = zeroed();
        libc::sigemptyset(&mut set);
        for &sig in signals {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

/// Changes which signals this thread blocks: the ones it did before. (Async-signal-safe.)
fn change_mask(how: c_int, set: &libc::sigset_t) -> libc::sigset_t {
    // SAFETY: it reads `set` and writes the mask before into the zeroed `old`.
    unsafe {
        let mut old: libc::sigset_t = zeroed();
        libc::pthread_sigmask(how, set, &mut old);
        old
    }
}

/// `signals` wait from now on instead of coming to this thread.
pub fn block(signals: &[c_int]) {
    change_mask(libc::SIG_BLOCK, &set_of(signals));
}

/// `signals` come to this thread from now on, those that wait at once. (Async-signal-safe.)
pub fn unblock(signals: &[c_int]) {
    change_mask(libc::SIG_UNBLOCK, &set_of(signals));
}

/// This thread blocks no signal from now on. (Async-signal-safe.)
pub fn unblock_all() {
    change_mask(libc::SIG_SETMASK, &set_of(&[]));
}

/// `f` run with `signals` blocked on this thread, and so on those it starts; then this one blocks what it did before.
pub fn with_blocked<T>(signals: &[c_int], f: impl FnOnce() -> T) -> T {
    let before = change_mask(libc::SIG_BLOCK, &set_of(signals));
    let r = f();
    change_mask(libc::SIG_SETMASK, &before);
    r
}

/// Takes away `sig`, which this thread blocks, if it was sent meanwhile.
pub fn take_waiting(sig: c_int) {
    let now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: it reads the set and the time, and is told of no place to describe the signal in.
    unsafe { libc::sigtimedwait(&set_of(&[sig]), null_mut(), &now) };
}

/// This process gets SIGALRM in `seconds` (0: never): how many were left of an alarm set before. (Async-signal-safe.)
pub fn alarm(seconds: u32) -> u32 {
    // SAFETY: a number in and one out.
    unsafe { libc::alarm(seconds) }
}

/// Whether an alarm is still to come. (Async-signal-safe.)
pub fn alarm_ahead() -> bool {
    let none = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut left = libc::itimerval { it_interval: none, it_value: none };
    // SAFETY: it writes the two times of `left`.
    let known = unsafe { libc::getitimer(libc::ITIMER_REAL, &mut left) } == 0;
    known && left.it_value.tv_sec + left.it_value.tv_usec > 0
}

// -- descriptors and files ----------------------------------------------------------------------------

/// The standard streams.
pub const STDIN: BorrowedFd<'static> = standard(libc::STDIN_FILENO);
pub const STDOUT: BorrowedFd<'static> = standard(libc::STDOUT_FILENO);
pub const STDERR: BorrowedFd<'static> = standard(libc::STDERR_FILENO);

const fn standard(fd: RawFd) -> BorrowedFd<'static> {
    // SAFETY: open for the whole run: std opens /dev/null for one that is closed when the program starts, and V2 only
    // ever puts another file in its place (`redirect`).
    unsafe { BorrowedFd::borrow_raw(fd) }
}

/// `stream`, a standard one, is `file` from now on. (Async-signal-safe.)
pub fn redirect(stream: BorrowedFd<'static>, file: impl AsFd) -> io::Result<()> {
    if stream.as_raw_fd() > libc::STDERR_FILENO {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    // SAFETY: a standard stream belongs to nobody (`standard`), and its number goes from one open file to the other at
    // once, so whoever has it borrowed has an open one.
    checked(unsafe { libc::dup2(file.as_fd().as_raw_fd(), stream.as_raw_fd()) }).map(drop)
}

/// One `write` of `b`: how much of it went out. (Async-signal-safe.)
pub fn write(fd: BorrowedFd, b: &[u8]) -> io::Result<usize> {
    // SAFETY: it reads at most `b`'s length, from `b`.
    let n = unsafe { libc::write(fd.as_raw_fd(), b.as_ptr().cast(), b.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

/// One `read` into `b`: how many bytes came, 0 at the end. (Async-signal-safe.)
pub fn read(fd: BorrowedFd, b: &mut [u8]) -> io::Result<usize> {
    // SAFETY: it writes at most `b`'s length, into `b`.
    let n = unsafe { libc::read(fd.as_raw_fd(), b.as_mut_ptr().cast(), b.len()) };
    usize::try_from(n).map_err(|_| io::Error::last_os_error())
}

/// Whether it can be read, unlike the end of a pipe that is written to.
pub fn open_for_reading(fd: BorrowedFd) -> bool {
    // SAFETY: a query.
    let how = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    how & libc::O_ACCMODE != libc::O_WRONLY
}

/// How many bytes wait to be read from a pipe.
pub fn waiting(fd: BorrowedFd) -> usize {
    let mut n: c_int = 0;
    // SAFETY: FIONREAD writes one int, `n`.
    unsafe { libc::ioctl(fd.as_raw_fd(), libc::FIONREAD, &mut n) };
    n.max(0) as usize
}

/// Waits at most `ms` milliseconds for one of `events` (`POLLIN`, `POLLOUT`): what `fd` is ready for, or 0. A signal ends
/// the wait with its error. (Async-signal-safe.)
pub fn poll(fd: BorrowedFd, events: c_short, ms: c_int) -> io::Result<c_short> {
    let mut one = [libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 }];
    poll_all(&mut one, ms)?;
    Ok(one[0].revents)
}

/// Waits at most `ms` milliseconds until one of `fds` has something to read or has reached its end: the places of those
/// that do. A signal ends the wait with its error.
pub fn readable(fds: &[BorrowedFd], ms: c_int) -> io::Result<Vec<usize>> {
    let mut all: Vec<_> = fds.iter().map(|fd| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
    poll_all(&mut all, ms)?;
    Ok((0..all.len()).filter(|&i| all[i].revents != 0).collect())
}

/// `poll` of several at once: what each is ready for.
pub fn poll_each(fds: &[(BorrowedFd, c_short)], ms: c_int) -> io::Result<Vec<c_short>> {
    let mut all: Vec<_> = fds.iter().map(|&(fd, events)| libc::pollfd { fd: fd.as_raw_fd(), events, revents: 0 }).collect();
    poll_all(&mut all, ms)?;
    Ok(all.iter().map(|p| p.revents).collect())
}

/// One `poll`. (Async-signal-safe.)
fn poll_all(fds: &mut [libc::pollfd], ms: c_int) -> io::Result<c_int> {
    // SAFETY: it is told how many there are, and writes the `revents` of each.
    checked(unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, ms) })
}

/// The device and inode of `fd`'s file: the same ones are the same terminal, pipe or file. (Async-signal-safe.)
pub fn file_id(fd: BorrowedFd) -> Option<(u64, u64)> {
    // SAFETY: fstat fills the zeroed struct, which is all numbers.
    unsafe {
        let mut st: libc::stat = zeroed();
        (libc::fstat(fd.as_raw_fd(), &mut st) == 0).then_some((st.st_dev, st.st_ino))
    }
}

/// A new file that is in memory only and closes at `exec`; `name` is for /proc alone.
pub fn memory_file(name: &CStr) -> io::Result<File> {
    // SAFETY: `name` is NUL-terminated; a descriptor that memfd_create gives is new, so the `File` is its only owner.
    unsafe { Ok(File::from_raw_fd(checked(libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC))?)) }
}

/// The first `len` bytes of a memory file take no memory any more (they read as zeros); what follows stays where it is.
pub fn free_start(file: impl AsFd, len: u64) -> io::Result<()> {
    // SAFETY: a call on an open file.
    checked(unsafe { libc::fallocate(file.as_fd().as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, 0, len as libc::off_t) }).map(drop)
}

/// Whether this process may do `how` (`X_OK`; `F_OK`: it exists) with a file.
pub fn access(path: &CStr, how: c_int) -> bool {
    // SAFETY: `path` is NUL-terminated.
    unsafe { libc::access(path.as_ptr(), how) == 0 }
}

/// Whether the file system that `path` is on is mounted `noexec`.
pub fn mounted_noexec(path: &CStr) -> bool {
    // SAFETY: `path` is NUL-terminated, and statvfs fills the zeroed struct, which is all numbers.
    unsafe {
        let mut fs: libc::statvfs = zeroed();
        libc::statvfs(path.as_ptr(), &mut fs) == 0 && fs.f_flag & libc::ST_NOEXEC != 0
    }
}

// -- a terminal ---------------------------------------------------------------------------------------

/// Its settings; `None` when `fd` isn't a terminal.
pub fn terminal_settings(fd: BorrowedFd) -> Option<termios> {
    // SAFETY: tcgetattr fills the zeroed struct, which is all numbers.
    unsafe {
        let mut t: termios = zeroed();
        (libc::tcgetattr(fd.as_raw_fd(), &mut t) == 0).then_some(t)
    }
}

/// Gives it `settings` at once (TCSANOW: without waiting for its output).
pub fn set_terminal(fd: BorrowedFd, settings: &termios) -> io::Result<()> {
    // SAFETY: it reads `settings`.
    checked(unsafe { libc::tcsetattr(fd.as_raw_fd(), libc::TCSANOW, settings) }).map(drop)
}

/// Waits until it has shown what was written to it. In the background that is a SIGTTOU, which stops the process until it
/// is in the foreground.
pub fn drain_terminal(fd: BorrowedFd) {
    // SAFETY: it takes the descriptor alone, which is open.
    unsafe { libc::tcdrain(fd.as_raw_fd()) };
}

/// Its columns and rows, each 0 when it doesn't say; `None` when it can't be asked.
pub fn window_size(fd: BorrowedFd) -> Option<(u16, u16)> {
    let mut ws = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    // SAFETY: TIOCGWINSZ writes one winsize, `ws`.
    (unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCGWINSZ, &mut ws) } == 0).then_some((ws.ws_col, ws.ws_row))
}

/// Whether this process is in its foreground job; `None` when it isn't this process's controlling terminal.
pub fn in_foreground(fd: BorrowedFd) -> Option<bool> {
    // SAFETY: two queries, which take the open descriptor and nothing.
    let (job, own) = unsafe { (libc::tcgetpgrp(fd.as_raw_fd()), libc::getpgrp()) };
    (job != -1).then_some(job == own)
}

// -- memory -------------------------------------------------------------------------------------------

/// Pages of zeros from the system, given back when dropped.
pub struct Pages {
    start: *mut u8,
    len: usize,
}

impl Pages {
    /// As many as `bytes` need, one at least.
    pub fn new(bytes: usize) -> io::Result<Pages> {
        Pages::map(bytes.max(1).next_multiple_of(4096), libc::MAP_PRIVATE)
    }

    fn map(len: usize, sharing: c_int) -> io::Result<Pages> {
        // SAFETY: the system finds the place, so no memory in use changes.
        let start = unsafe { libc::mmap(null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, sharing | libc::MAP_ANONYMOUS, -1, 0) };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(Pages { start: start.cast(), len })
    }

    /// They can be run and no longer be written, never both, and stay for good. Pages that the system forbids that for
    /// are given back.
    pub fn into_code(self) -> io::Result<&'static [u8]> {
        // SAFETY: these pages, whole, which only `self` has.
        checked(unsafe { libc::mprotect(self.start.cast(), self.len, libc::PROT_READ | libc::PROT_EXEC) })?;
        let kept = ManuallyDrop::new(self);
        // SAFETY: as in `deref`; nobody writes them any more, and they are never given back.
        Ok(unsafe { std::slice::from_raw_parts(kept.start, kept.len) })
    }
}

impl Deref for Pages {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: `len` bytes that the system zeroed, there until `self` is dropped.
        unsafe { std::slice::from_raw_parts(self.start, self.len) }
    }
}

impl DerefMut for Pages {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`; no other process has them (those that one shares are only in `SharedWords`).
        unsafe { std::slice::from_raw_parts_mut(self.start, self.len) }
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        // SAFETY: the mapping `map` made, whole, which nothing borrows any more.
        unsafe { libc::munmap(self.start.cast(), self.len) };
    }
}

/// This thread's stack: the addresses it has.
pub fn stack() -> Option<Range<usize>> {
    // SAFETY: the first call fills the zeroed `attr` for this thread, which is running, and allocates what the last one
    // frees; the others read it, and write the stack's lowest address and its size.
    unsafe {
        let mut attr: libc::pthread_attr_t = zeroed();
        if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) != 0 {
            return None;
        }
        let (mut low, mut size) = (null_mut(), 0);
        libc::pthread_attr_getstack(&attr, &mut low, &mut size);
        libc::pthread_attr_destroy(&mut attr);
        Some(low as usize..low as usize + size)
    }
}

/// This thread's signal handlers that ask for it (`SA_ONSTACK`) run on a stack of their own from now on, of `bytes`:
/// whether that could be done.
pub fn handlers_own_stack(bytes: usize) -> bool {
    let Ok(stack) = Pages::new(4096 + bytes) else { return false };
    let stack = ManuallyDrop::new(stack);
    // SAFETY: pages that nothing else uses, and that are never given back. The lowest one is closed: a handler that needs
    // more than `bytes` ends there, not in other memory.
    unsafe {
        libc::mprotect(stack.start.cast(), 4096, libc::PROT_NONE) == 0
            && libc::sigaltstack(&libc::stack_t { ss_sp: stack.start.add(4096).cast(), ss_flags: 0, ss_size: bytes }, null_mut()) == 0
    }
}

/// Whether the memory at `address` can be read. (Async-signal-safe.)
pub fn can_read(address: usize) -> bool {
    // (0 is no signal set to it, which isn't read.)
    let set = (address & !7).max(8);
    // SAFETY: the kernel reads a signal set there, if it can, and then refuses to do `!0` with it: nothing changes.
    unsafe { libc::syscall(libc::SYS_rt_sigprocmask, !0usize, set, 0usize, 8usize) };
    io::Error::last_os_error().raw_os_error() != Some(libc::EFAULT)
}

/// Words, 0 at first, that this process and those it forks have together.
pub struct SharedWords(Pages);

impl SharedWords {
    pub fn new(words: usize) -> io::Result<SharedWords> {
        Pages::map(words * 8, libc::MAP_SHARED).map(SharedWords)
    }
}

impl Deref for SharedWords {
    type Target = [AtomicU64];

    fn deref(&self) -> &[AtomicU64] {
        // SAFETY: that many words from a page's start on, there until `self` is dropped and only ever used as atomics.
        unsafe { std::slice::from_raw_parts(self.0.start.cast(), self.0.len / 8) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_safe_code_can_ask_for_harms_nothing() {
        let word = 7u64;
        assert!(can_read(&word as *const u64 as usize));
        // The page at 0, which nothing has; its first word is no address to the kernel.
        assert_eq!([0, 7, 8].map(can_read), [false; 3]);
        // A descriptor with an owner of its own can't be given another file.
        let owned: &'static File = Box::leak(Box::new(File::open("/dev/null").unwrap()));
        assert_eq!(redirect(owned.as_fd(), STDIN).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }

    /// What std hears of a program that can't be started comes by a socket, which takes the lowest free numbers: those that
    /// the kept descriptors go to, if nothing else has them.
    #[test]
    fn a_program_that_is_not_there_is_an_error_whatever_numbers_are_free() {
        let low: Vec<_> = (0..8).map(|_| File::open("/dev/null").unwrap()).collect();
        let (r, w) = io::pipe().unwrap();
        drop(low);
        // (Other tests open and close files meanwhile, so 3 and 4 aren't free at every try.)
        for _ in 0..20 {
            assert!(spawn_in_session(Command::new("/no/such/program"), &[r.as_fd(), w.as_fd()]).is_err());
        }
    }
}
