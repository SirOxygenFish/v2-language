//! A crash in native code (16.7): a bad pointer, a division by zero, `abort()`. V2 prints the function it had
//! called, its place and what happened as an uncaught ForeignError, and the signal then ends the process. So too where V2
//! code itself reads or writes through a pointer (16.8).

use std::cell::Cell;
use std::fmt;
use std::io::Write;
use std::marker::PhantomData;
use std::ptr::{null, null_mut};
use std::rc::Rc;
use std::sync::atomic::{compiler_fence, AtomicI32, AtomicPtr, AtomicUsize, Ordering::SeqCst};
use std::sync::OnceLock;

use super::call::NativeFn;
use crate::runtime::error::{render_error, ErrorValue, Flow};
use crate::runtime::interp::Interp;
use crate::runtime::value::Value;
use crate::syntax::span::Span;

/// A native call: the interpreter, the function (null for `p[i]` and its like), the place, and whose code runs.
pub(crate) struct Call {
    it: *mut Interp,
    f: *const NativeFn,
    at: Span,
    stage: Cell<Stage>,
}

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    /// V2's own, the function it is called back for too: a crash isn't the native function's.
    V2,
    /// The function's.
    Native,
    /// V2's, which reads what the function gave it, a result or a callback's arguments, and frees its own copies
    /// of what it gave the function, which that may have written past.
    Reads,
    /// The library's `free`, on the text that the function returned.
    Frees,
    /// V2's, which reads or writes where a pointer says.
    Pointer,
}

thread_local! {
    /// The innermost native call that runs on this thread, null when none does.
    static RUNNING: Cell<*const Call> = const { Cell::new(null()) };
}

/// While it lives, RUNNING is what it was made with.
pub(crate) struct Running<'a>(*const Call, PhantomData<&'a Call>);

impl Call {
    pub(crate) fn new(it: *mut Interp, f: *const NativeFn, at: Span) -> Call {
        Call { it, f, at, stage: Cell::new(Stage::V2) }
    }

    pub(crate) fn enter(&self) -> Running<'_> {
        Running(RUNNING.with(|r| r.replace(self)), PhantomData)
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let _ = RUNNING.try_with(|r| r.set(self.0));
    }
}

/// `access` reads or writes through a pointer, for V2 code at `at`.
pub(crate) fn through_pointer<T>(it: *mut Interp, at: Span, access: impl FnOnce() -> T) -> T {
    let call = Call::new(it, null(), at);
    let _running = call.enter();
    during(Stage::Pointer, access)
}

/// `code` is that part of the innermost native call; after it V2 reads what the call gave back.
#[inline(always)]
pub(crate) fn during<T>(stage: Stage, code: impl FnOnce() -> T) -> T {
    now(stage);
    let r = code();
    now(Stage::Reads);
    r
}

/// The innermost native call gets to `stage`.
#[inline(always)]
pub(crate) fn now(stage: Stage) {
    // SAFETY: from inside that call.
    if let Some(call) = unsafe { running() } {
        call.stage.set(stage);
    }
    // (No access to memory moves across it: the handler looks.)
    compiler_fence(SeqCst);
}

/// The innermost native call on this thread; `None` too on one that native code started.
///
/// # Safety
/// Only from inside that call, which is what keeps it alive.
pub(crate) unsafe fn running<'a>() -> Option<&'a Call> {
    unsafe { RUNNING.try_with(Cell::get).unwrap_or(null()).as_ref() }
}

/// What V2 and the libraries printed goes out, then `e` as the uncaught error of `call`: the function's frame
/// at its definition line, as a C++ exception's (15.4); without a function, the place alone.
pub(crate) fn report(call: &Call, e: ErrorValue) {
    // SAFETY: the interpreter is inside this native call, on this thread, and holds no borrow of its
    // state across it (15.9).
    let (it, f) = unsafe { (&mut *call.it, call.f.as_ref()) };
    let _ = it.out.flush();
    let _ = super::call::flush_native();
    let e = Flow::Error(Rc::new(e));
    let e = match f {
        Some(f) => it.slot_raise(f, e, 0, call.at),
        None => it.raise(e, call.at),
    };
    if let Flow::Error(e) = e {
        crate::runtime::builtins::start_line();
        stderr!("{}", render_error(&it.sm, &e));
    }
}

/// The signals a crash ends a process by, and what `watch` found: each one's action before, where the
/// interpreter's stack ends.
const SIGNALS: [(i32, &str); 5] =
    [(libc::SIGSEGV, "SIGSEGV"), (libc::SIGBUS, "SIGBUS"), (libc::SIGFPE, "SIGFPE"), (libc::SIGILL, "SIGILL"), (libc::SIGABRT, "SIGABRT")];
static BEFORE: OnceLock<([Option<libc::sigaction>; SIGNALS.len()], usize)> = OnceLock::new();

/// Called on the interpreter's thread before a library loads. A Go library's runtime, which comes later, takes
/// the crashes of Go code (a nil pointer is a panic) and hands on the others. A signal that something preloaded
/// handles (a sanitizer) stays with it.
pub(crate) fn watch() {
    BEFORE.get_or_init(|| {
        let (mut actions, mut stack_end) = ([None; SIGNALS.len()], null_mut());
        // The report's own stack: the crash may have used up this thread's, and the one Rust gives a thread
        // for its handler has 8 KB.
        const SIZE: usize = 256 << 10;
        // SAFETY: zeroed structs that the calls fill, a new mapping, and handlers that live as long as the program.
        unsafe {
            let stack = libc::mmap(null_mut(), SIZE, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0);
            if stack == libc::MAP_FAILED || libc::sigaltstack(&libc::stack_t { ss_sp: stack, ss_flags: 0, ss_size: SIZE }, null_mut()) != 0 {
                return (actions, 0);
            }
            let mut attr: libc::pthread_attr_t = std::mem::zeroed();
            if libc::pthread_getattr_np(libc::pthread_self(), &mut attr) == 0 {
                libc::pthread_attr_getstack(&attr, &mut stack_end, &mut 0);
                libc::pthread_attr_destroy(&mut attr);
            }
            // A process that native code forks isn't in a call of V2's (and has a copy of V2's unprinted output).
            unsafe extern "C" fn forked() {
                let _ = RUNNING.try_with(|r| r.set(null()));
            }
            libc::pthread_atfork(None, None, Some(forked));
            let ours = on_crash as *const () as usize;
            let object = |p: usize| {
                let mut info: libc::Dl_info = std::mem::zeroed();
                (libc::dladdr(p as *const _, &mut info) != 0).then_some(info.dli_fbase)
            };
            for ((sig, _), old) in SIGNALS.into_iter().zip(&mut actions) {
                let mut action: libc::sigaction = std::mem::zeroed();
                // (Rust's own handler, for a thread that ran out of stack, is in this program.)
                if libc::sigaction(sig, null(), &mut action) == 0 && (action.sa_sigaction == libc::SIG_DFL || object(action.sa_sigaction) == object(ours)) {
                    *old = Some(action);
                    action.sa_sigaction = ours;
                    // (NODEFER: a crash in the report comes to `on_crash` too.)
                    action.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                    libc::sigaction(sig, &action, null_mut());
                }
            }
        }
        (actions, stack_end as usize)
    });
}

/// The signal that is being reported.
static ENDING: AtomicI32 = AtomicI32::new(0);
/// A line, made without the heap, that stands for the report until it is out.
static LINE: AtomicPtr<u8> = AtomicPtr::new(null_mut());
static LINE_LEN: AtomicUsize = AtomicUsize::new(0);

/// `text`, cut to the size of `buf`, is that line.
fn hold(buf: &mut [u8], text: fmt::Arguments) {
    let (start, size) = (buf.as_mut_ptr(), buf.len());
    let mut rest = buf;
    let _ = rest.write_fmt(text);
    LINE.store(start, SeqCst);
    LINE_LEN.store(size - rest.len(), SeqCst);
}

unsafe extern "C" fn on_crash(sig: libc::c_int, info: *mut libc::siginfo_t, context: *mut libc::c_void) {
    // SAFETY: the interpreter is inside the call; the rest is async-signal-safe.
    unsafe {
        // A handler of the native code's may have called this one, and by `signal`'s type, which has no more than
        // `sig`; or put it back by `signal`, which asks for no `info`.
        let mut now: libc::sigaction = std::mem::zeroed();
        let known = libc::sigaction(sig, null(), &mut now) == 0 && now.sa_flags & libc::SA_SIGINFO != 0;
        let sent = sig == libc::SIGABRT || known && (*info).si_code <= 0;
        if ENDING.load(SeqCst) != 0 {
            return give_up(sig); // The report crashed.
        }
        let native = |call: &Call| match call.stage.get() {
            Stage::V2 => false,
            // (V2 may run out of memory for what it reads.)
            Stage::Reads | Stage::Pointer => !sent,
            Stage::Native | Stage::Frees => true,
        };
        match running() {
            Some(call) if native(call) => {
                ENDING.store(sig, SeqCst);
                if !crate::engines::process::interrupted() {
                    tell(call, sig, known.then(|| (&*info, &*(context as *const libc::ucontext_t))));
                }
                libc::signal(sig, libc::SIG_DFL);
                // (That handler may jump out, and the program go on.)
                ENDING.store(0, SeqCst);
            }
            // V2's own crash, or one on a thread that native code started: what would have been without this handler.
            _ => {
                let i = SIGNALS.iter().position(|(s, _)| *s == sig);
                match i.and_then(|i| BEFORE.get()?.0[i].as_ref()) {
                    Some(old) => libc::sigaction(sig, old, null_mut()),
                    None => libc::signal(sig, libc::SIG_DFL) as i32,
                };
            }
        }
        // One that an instruction caused comes again when this returns to it.
        if sent || !known {
            libc::raise(sig);
        }
    }
}

/// The report of a crash in `call`.
fn tell(call: &Call, sig: i32, about: Option<(&libc::siginfo_t, &libc::ucontext_t)>) {
    let kind = SIGNALS.iter().find(|(s, _)| *s == sig).map_or("", |(_, name)| name);
    // The crash may have broken what the next line is made of.
    let (mut plain, mut full) = ([0; 64], [0; 1024]);
    hold(&mut plain, format_args!("v2: native code crashed ({kind})\n"));
    // SAFETY: as in `report`.
    let (it, f) = unsafe { (&*call.it, call.f.as_ref()) };
    let (file, line, col) = match f.and_then(|f| f.compiled.as_ref()) {
        Some(c) => it.place_in_block(c, 0),
        None => (call.at.file, call.at.line, call.at.col),
    };
    let name = f.map_or("", |f| &f.sig.name);
    let whole = !name.bytes().any(|b| b < b' ');
    let what = What { name: if whole { name } else { "the function" }, stage: call.stage.get(), sig, about };
    hold(&mut full, format_args!("{}:{line}:{col}: ForeignError: {kind}: {what}\n", it.sm.file(file).display));
    if !whole {
        return give_up(sig);
    }
    // Or the heap, or come with a lock of the C library held: a second, then `give_up`.
    // SAFETY: async-signal-safe calls with valid arguments; the signal mask is the crash's again after the handler.
    let (theirs, left) = unsafe {
        let (mut alarm, mut theirs): (libc::sigaction, libc::sigaction) = (std::mem::zeroed(), std::mem::zeroed());
        alarm.sa_sigaction = give_up as *const () as usize;
        libc::sigaction(libc::SIGALRM, &alarm, &mut theirs);
        libc::sigaddset(&mut alarm.sa_mask, libc::SIGALRM);
        libc::pthread_sigmask(libc::SIG_UNBLOCK, &alarm.sa_mask, null_mut());
        (theirs, libc::alarm(1))
    };
    let mut e = ErrorValue::new("ForeignError", what.to_string());
    e.foreign_type = Some(kind.into());
    let _ = e.hint.set("a crash ends the program: `try` can't catch it".into());
    let all = || {
        // C got 0 for what a callback raised (16.9), and may have used that.
        if let Some(Flow::Error(raised)) = super::callback::take_pending() {
            e.cause = Value::Error(raised);
        }
        report(call, e);
    };
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(all)).is_err() {
        give_up(sig);
    }
    LINE_LEN.store(0, SeqCst);
    // SAFETY: as above.
    unsafe {
        libc::alarm(left);
        libc::sigaction(libc::SIGALRM, &theirs, null_mut());
    }
}

/// The report can't be made: its line, unless stderr takes nothing now, and the end.
extern "C" fn give_up(why: libc::c_int) {
    // SAFETY: async-signal-safe calls; LINE's text is on the stack of `tell`, which doesn't return before LINE_LEN is 0.
    unsafe {
        let mut second: libc::itimerval = std::mem::zeroed();
        // A timer of the native code's, before the second is over.
        if why == libc::SIGALRM && libc::getitimer(libc::ITIMER_REAL, &mut second) == 0 && second.it_value.tv_sec + second.it_value.tv_usec > 0 {
            return;
        }
        let mut stderr = libc::pollfd { fd: 2, events: libc::POLLOUT, revents: 0 };
        let len = LINE_LEN.swap(0, SeqCst);
        if len > 0 && libc::poll(&mut stderr, 1, 0) > 0 {
            if crate::runtime::builtins::line_unfinished() {
                libc::write(2, c"\n".as_ptr().cast(), 1);
            }
            libc::write(2, LINE.load(SeqCst) as *const _, len);
        }
        let sig = ENDING.load(SeqCst);
        libc::signal(sig, libc::SIG_DFL);
        libc::raise(sig);
    }
}

/// Can the memory at `address` be read? The kernel reads a signal set there, and then refuses to do `!0` with it.
fn readable(address: usize) -> bool {
    // SAFETY: a system call that changes nothing.
    unsafe { libc::syscall(libc::SYS_rt_sigprocmask, !0usize, address & !7, 0usize, 8usize) };
    std::io::Error::last_os_error().raw_os_error() != Some(libc::EFAULT)
}

/// (The libc crate has it for other systems only.)
const FPE_INTDIV: i32 = 1;

/// What is certain about a crash in a call of `name`; `about` what the kernel says of it.
struct What<'a> {
    name: &'a str,
    stage: Stage,
    sig: i32,
    about: Option<(&'a libc::siginfo_t, &'a libc::ucontext_t)>,
}

impl fmt::Display for What<'_> {
    fn fmt(&self, out: &mut fmt::Formatter) -> fmt::Result {
        let What { name, stage, sig, about } = self;
        // SAFETY: a signal that was sent has its sender's process id.
        let from = about.filter(|(info, _)| info.si_code <= 0).map(|(info, _)| unsafe { info.si_pid() });
        match (stage, from) {
            (Stage::Reads, _) => return write!(out, "V2 crashed on what {name}() gave it or wrote (a bad pointer, text without its closing zero, or a write past the end of a list?)"),
            (Stage::Frees, _) => return write!(out, "V2 couldn't free the text {name}() returned: as a char* it has to be a new one from malloc each time, with nothing written past its end; return a text that C keeps as const char*"),
            (Stage::Pointer, _) => write!(out, "V2 crashed on this pointer")?,
            (_, Some(pid)) if pid != std::process::id() as i32 => return write!(out, "process {pid} sent it during the call of {name}()"),
            (_, Some(_)) if *sig == libc::SIGABRT => return write!(out, "{name}() called abort()"),
            (_, Some(_)) => return write!(out, "{name}() raised it itself"),
            _ => write!(out, "{name}() crashed")?,
        }
        let Some((info, context)) = about else { return Ok(()) };
        let regs = &context.uc_mcontext.gregs;
        // Only a page fault, trap 14, has an address.
        out.write_str(match *sig {
            libc::SIGFPE if info.si_code == FPE_INTDIV => ": it divided an integer by zero (or the smallest one by -1)",
            libc::SIGFPE => ": a calculation did what a trap is set for (feenableexcept)",
            libc::SIGILL => ": it ran an invalid instruction (compilers put one where code must not get to)",
            _ if regs[libc::REG_TRAPNO as usize] != 14 => ": it used a bad pointer (damaged or misaligned)",
            libc::SIGBUS => ": it used a part of a mapped file that isn't there (the file is too short, or the disk full?)",
            _ => {
                // SAFETY: a page fault's information has its address.
                let address = unsafe { info.si_addr() } as usize;
                let (end, stack) = (BEFORE.get().map_or(0, |b| b.1), regs[libc::REG_RSP as usize] as usize);
                // The stack pointer is there too, less than 1 MB below the end: native code may have a stack of its
                // own further down. (An array overrun gets to that place from the memory below it.)
                if address < end && stack <= address + 4096 && end < stack + (1 << 20) {
                    return out.write_str(": its stack is used up (a function that calls itself without end?)");
                }
                // The bits of its error code: 2 a write, 16 an instruction.
                let error = regs[libc::REG_ERR as usize];
                let (what, to) = if error & 16 != 0 { ("called", "") } else if error & 2 != 0 { ("wrote", " to") } else { ("read", "") };
                return match address {
                    0 => write!(out, ": it {what} through a null pointer"),
                    1..=0xffff => write!(out, ": it {what}{to} address {address:#x} (through a null pointer?)"),
                    _ if error & 16 != 0 => write!(out, ": it called address {address:#x}, which isn't code"),
                    _ if error & 2 != 0 && readable(address) => write!(out, ": it wrote to address {address:#x}, which is read-only (a string literal, or past the end of an array?)"),
                    _ => write!(out, ": it {what}{to} address {address:#x}, which isn't its memory"),
                };
            }
        })
    }
}
