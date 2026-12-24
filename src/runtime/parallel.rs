//! `parallel(items, f, workers: null)` (INTERNALS 5.15, DOCS 3.11): `f` over a list's items in
//! forked copies of the run, with the results, the output and the first failure a loop calling
//! `f` on each item in turn would give.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::error::{fail, type_error, value_error, ErrorValue, Exec, Flow};
use super::interp::Interp;
use super::value::{DictMap, Value};
use crate::syntax::span::{FileId, Span};

/// Set in a copy: a block, and anything that reaches a worker of the program it was copied
/// from, is refused there (`refused`).
static IN_COPY: AtomicBool = AtomicBool::new(false);

/// Whether this process is a copy `parallel` made.
pub fn in_copy() -> bool {
    IN_COPY.load(Ordering::Relaxed)
}

/// The error for `what` (a block, a call into a worker) in a copy, placed by the caller.
pub fn refused(what: &str) -> Flow {
    let err = ErrorValue::new("Error", format!("parallel(): a copy of the program can't {what}"));
    let _ = err.hint.set("do that part before or after parallel(): a copy can't run blocks or reach another language's process".into());
    Flow::Error(Rc::new(err))
}

/// A result nested deeper than this doesn't come back, as `to_json` stops there (10.1).
const MAX_DEPTH: usize = 1000;

pub fn parallel(it: &mut Interp, a: Vec<Value>, at: Span) -> Exec<Value> {
    let Value::List(items) = &a[0] else {
        return type_error(format!("parallel() argument 'items' must be a list, got {}", a[0].type_name()));
    };
    if !matches!(a[1], Value::Func(_)) {
        return type_error(format!("parallel() argument 'f' must be a func, got {}", a[1].type_name()));
    }
    let workers = match &a[2] {
        Value::Null => None,
        Value::Int(n) if *n >= 1 => Some(*n as u64),
        Value::Int(n) => return value_error(format!("parallel() argument 'workers' must be at least 1, got {n}")),
        v => return type_error(format!("parallel() argument 'workers' must be an int or null, got {}", v.type_name())),
    };
    let items: Vec<Value> = items.borrow().clone();
    if items.is_empty() {
        return Ok(Value::list(Vec::new()));
    }
    copies::run(it, items, &a[1], workers, at)
}

// -- A result as bytes, from a copy to the run that made it -------------------------------------
//
// Only a copy of this same binary reads them, so the format is this file's own.

const T_NULL: u8 = 0;
const T_FALSE: u8 = 1;
const T_TRUE: u8 = 2;
const T_INT: u8 = 3;
const T_FLOAT: u8 = 4;
const T_STR: u8 = 5;
const T_BYTES: u8 = 6;
const T_LIST: u8 = 7;
const T_DICT: u8 = 8;
const T_ERROR: u8 = 9;

/// What can't come back: a type that isn't data at a path (`[1]["k"]`), or nesting past
/// `MAX_DEPTH`.
enum Bad {
    Type(&'static str, String),
    Deep,
}

fn put_len(b: &mut Vec<u8>, n: usize) {
    b.extend_from_slice(&(n as u64).to_le_bytes());
}

fn put_str(b: &mut Vec<u8>, s: &str) {
    put_len(b, s.len());
    b.extend_from_slice(s.as_bytes());
}

fn put_opt(b: &mut Vec<u8>, s: Option<&str>) {
    match s {
        Some(s) => {
            b.push(1);
            put_str(b, s);
        }
        None => b.push(0),
    }
}

fn encode(v: &Value, b: &mut Vec<u8>, depth: usize) -> Result<(), Bad> {
    if depth > MAX_DEPTH {
        return Err(Bad::Deep);
    }
    let at = |e: Bad, step: String| match e {
        Bad::Type(t, path) => Bad::Type(t, step + &path),
        deep => deep,
    };
    match v {
        Value::Null => b.push(T_NULL),
        Value::Bool(x) => b.push(if *x { T_TRUE } else { T_FALSE }),
        Value::Int(i) => {
            b.push(T_INT);
            b.extend_from_slice(&i.to_le_bytes());
        }
        Value::Float(f) => {
            b.push(T_FLOAT);
            b.extend_from_slice(&f.to_bits().to_le_bytes());
        }
        Value::Str(s) => {
            b.push(T_STR);
            put_str(b, s);
        }
        Value::Bytes(x) => {
            b.push(T_BYTES);
            put_len(b, x.len());
            b.extend_from_slice(x);
        }
        Value::List(l) => {
            let l = l.borrow();
            b.push(T_LIST);
            put_len(b, l.len());
            for (i, x) in l.iter().enumerate() {
                encode(x, b, depth + 1).map_err(|e| at(e, format!("[{i}]")))?;
            }
        }
        Value::Dict(d) => {
            let d = d.borrow();
            b.push(T_DICT);
            put_len(b, d.len());
            for (k, x) in d.iter() {
                put_str(b, k);
                encode(x, b, depth + 1).map_err(|e| {
                    let mut step = "[".to_string();
                    super::value::quoted(k, &mut step);
                    at(e, step + "]")
                })?;
            }
        }
        Value::Error(e) => encode_error(e, b, depth)?,
        Value::Func(_) | Value::Handle(_) => return Err(Bad::Type(v.type_name(), String::new())),
    }
    Ok(())
}

fn encode_error(e: &ErrorValue, b: &mut Vec<u8>, depth: usize) -> Result<(), Bad> {
    b.push(T_ERROR);
    put_str(b, &e.kind);
    put_str(b, &e.message);
    put_opt(b, e.lang.as_deref());
    put_opt(b, e.foreign_type.as_deref());
    match e.span.get() {
        Some(s) => {
            b.push(1);
            for x in [s.file.0, s.lo, s.hi, s.line, s.col] {
                b.extend_from_slice(&x.to_le_bytes());
            }
        }
        None => b.push(0),
    }
    match e.trace.get() {
        Some(t) => {
            b.push(1);
            put_len(b, t.len());
            for line in t.iter() {
                put_str(b, line);
            }
        }
        None => b.push(0),
    }
    put_opt(b, e.hint.get().map(|h| &**h));
    put_opt(b, e.detail.get().map(|d| &**d));
    encode(&e.data, b, depth + 1).map_err(|x| match x {
        Bad::Type(t, path) => Bad::Type(t, ".data".to_string() + &path),
        deep => deep,
    })?;
    encode(&e.cause, b, depth + 1).map_err(|x| match x {
        Bad::Type(t, path) => Bad::Type(t, ".cause".to_string() + &path),
        deep => deep,
    })
}

/// Reads what `encode` wrote, and the pieces of `build::carried`'s form: the bytes are a copy's of
/// this binary, or the same program's, so they are whole.
pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);

impl Reader<'_> {
    pub(crate) fn bytes(&mut self, n: usize) -> &[u8] {
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }

    pub(crate) fn byte(&mut self) -> u8 {
        self.bytes(1)[0]
    }

    pub(crate) fn u32(&mut self) -> u32 {
        u32::from_le_bytes(self.bytes(4).try_into().unwrap())
    }

    pub(crate) fn u64(&mut self) -> u64 {
        u64::from_le_bytes(self.bytes(8).try_into().unwrap())
    }

    pub(crate) fn str(&mut self) -> Rc<str> {
        let n = self.u64() as usize;
        String::from_utf8_lossy(self.bytes(n)).into()
    }

    pub(crate) fn opt(&mut self) -> Option<Rc<str>> {
        (self.byte() == 1).then(|| self.str())
    }

    fn value(&mut self) -> Value {
        match self.byte() {
            T_NULL => Value::Null,
            T_FALSE => Value::Bool(false),
            T_TRUE => Value::Bool(true),
            T_INT => Value::Int(self.u64() as i64),
            T_FLOAT => Value::Float(f64::from_bits(self.u64())),
            T_STR => Value::Str(self.str().into()),
            T_BYTES => {
                let n = self.u64() as usize;
                Value::Bytes(self.bytes(n).into())
            }
            T_LIST => {
                let n = self.u64() as usize;
                Value::list((0..n).map(|_| self.value()).collect())
            }
            T_DICT => {
                let n = self.u64() as usize;
                let mut d = DictMap::with_capacity(n);
                for _ in 0..n {
                    let k = self.str();
                    let v = self.value();
                    d.insert(k, v);
                }
                Value::dict(d)
            }
            _ => Value::Error(self.error()),
        }
    }

    /// An error after its tag.
    fn error(&mut self) -> Rc<ErrorValue> {
        let kind = self.str();
        let message = self.str();
        let mut e = ErrorValue::with_data(kind, message, Value::Null);
        e.lang = self.opt();
        e.foreign_type = self.opt();
        if self.byte() == 1 {
            let (file, lo, hi, line, col) = (self.u32(), self.u32(), self.u32(), self.u32(), self.u32());
            let _ = e.span.set(Span { file: FileId(file), lo, hi, line, col });
        }
        if self.byte() == 1 {
            let n = self.u64() as usize;
            let trace: Vec<Rc<str>> = (0..n).map(|_| self.str()).collect();
            let _ = e.trace.set(trace.into());
        }
        if let Some(h) = self.opt() {
            let _ = e.hint.set(h);
        }
        if let Some(d) = self.opt() {
            let _ = e.detail.set(d);
        }
        e.data = self.value();
        e.cause = self.value();
        Rc::new(e)
    }
}

mod copies {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant};

    use crate::engines::process;

    /// What a copy says about an item: its result, the error it raised, the code it exited with,
    /// the panic it hit; and here, a copy that ended without saying.
    const DONE: u8 = 0;
    const RAISED: u8 = 1;
    const EXITED: u8 = 2;
    const PANICKED: u8 = 3;
    const LOST: u8 = 4;

    /// A frame's head: the item (u32), the kind, and the lengths of its body, its stdout and its
    /// stderr (u64 each).
    const HEAD: usize = 4 + 1 + 8 * 3;

    /// How long a stopped copy gets to end on its own (its watchdog stopping what it started)
    /// before it is killed, as the interrupt path waits for its children (6.5).
    const STOP_WAIT: Duration = Duration::from_millis(500);

    /// The write end of the pipe to the run this copy belongs to, which a copy this one makes
    /// closes (it would hold the pipe open past this copy's end).
    static OWN_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

    /// The page the copies and the run share: the next item to take, whether to stop taking
    /// them, and each copy's item (`u64::MAX`: none).
    struct Board {
        p: *mut AtomicU64,
        n: usize,
    }

    impl Board {
        fn new(copies: usize) -> std::io::Result<Board> {
            let n = 2 + copies;
            // SAFETY: a fresh anonymous shared mapping, zeroed, which `Drop` unmaps.
            let p = unsafe { libc::mmap(std::ptr::null_mut(), n * 8, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_ANONYMOUS, -1, 0) };
            if p == libc::MAP_FAILED {
                return Err(std::io::Error::last_os_error());
            }
            let b = Board { p: p.cast(), n };
            for k in 0..copies {
                b.cur(k).store(u64::MAX, Ordering::SeqCst);
            }
            Ok(b)
        }

        fn at(&self, i: usize) -> &AtomicU64 {
            assert!(i < self.n);
            // SAFETY: inside the mapping, which lives as long as `self`; AtomicU64 has u64's layout.
            unsafe { &*self.p.add(i) }
        }

        fn next(&self) -> &AtomicU64 {
            self.at(0)
        }

        fn stop(&self) -> &AtomicU64 {
            self.at(1)
        }

        fn cur(&self, k: usize) -> &AtomicU64 {
            self.at(2 + k)
        }
    }

    impl Drop for Board {
        fn drop(&mut self) {
            // SAFETY: the mapping `new` made.
            unsafe { libc::munmap(self.p.cast(), self.n * 8) };
        }
    }

    /// One copy, as the run sees it.
    struct Copy {
        pid: libc::pid_t,
        /// The read end of its pipe; -1 once it reached its end.
        fd: i32,
        buf: Vec<u8>,
        /// Its wait status once reaped.
        status: Option<i32>,
        signalled: bool,
    }

    /// Every copy; dropping it stops and reaps those still running.
    struct Copies {
        list: Vec<Copy>,
        board: Board,
    }

    impl Drop for Copies {
        fn drop(&mut self) {
            self.stop_all(false);
        }
    }

    impl Copies {
        /// Reap every copy. `gentle` (every item done): each ends on its own once it finds no
        /// item left; else, and past `STOP_WAIT`, SIGTERM (its watchdog stops what it started),
        /// then SIGKILL past another.
        fn stop_all(&mut self, gentle: bool) {
            self.board.stop().store(1, Ordering::SeqCst);
            if !gentle {
                self.signal(libc::SIGTERM);
            }
            self.wait_ends(Instant::now() + STOP_WAIT);
            if gentle {
                self.signal(libc::SIGTERM);
                self.wait_ends(Instant::now() + STOP_WAIT);
            }
            self.signal(libc::SIGKILL);
            for c in &mut self.list {
                if c.fd >= 0 {
                    // SAFETY: the pipe's read end, closed once.
                    unsafe { libc::close(c.fd) };
                    c.fd = -1;
                }
                c.reap();
            }
        }

        /// `sig` to every copy whose pipe is open.
        fn signal(&self, sig: i32) {
            for c in self.list.iter().filter(|c| c.fd >= 0) {
                // SAFETY: a child of this process, not reaped, so its pid is still its own.
                unsafe { libc::kill(c.pid, sig) };
            }
        }

        /// Until `deadline`, wait for the copies' pipes to close (each copy's end), reaping each;
        /// what they still say is dropped.
        fn wait_ends(&mut self, deadline: Instant) {
            loop {
                let mut fds: Vec<libc::pollfd> = self.list.iter().filter(|c| c.fd >= 0).map(|c| libc::pollfd { fd: c.fd, events: libc::POLLIN, revents: 0 }).collect();
                let left = deadline.saturating_duration_since(Instant::now());
                if fds.is_empty() || left.is_zero() {
                    return;
                }
                // SAFETY: a valid array of pollfds.
                if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, left.as_millis().max(1) as i32) } <= 0 {
                    continue;
                }
                for p in fds.iter().filter(|p| p.revents != 0) {
                    let c = self.list.iter_mut().find(|c| c.fd == p.fd).unwrap();
                    let mut chunk = [0u8; 4096];
                    // SAFETY: reading into the chunk's own memory.
                    let got = unsafe { libc::read(c.fd, chunk.as_mut_ptr().cast(), chunk.len()) };
                    if got == 0 || (got < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)) {
                        // SAFETY: the pipe's read end, closed once.
                        unsafe { libc::close(c.fd) };
                        c.fd = -1;
                        c.reap();
                    }
                }
            }
        }
    }

    impl Copy {
        /// Wait for the copy's end, once: its pipe is closed, so it is ending or killed.
        fn reap(&mut self) {
            while self.status.is_none() {
                let mut st = 0;
                // SAFETY: a child of this process, not reaped yet.
                let r = unsafe { libc::waitpid(self.pid, &mut st, 0) };
                if r == self.pid || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    self.status = Some(st);
                    process::copy_reaped(self.pid);
                }
            }
        }
    }

    /// What a copy said about an item.
    struct Said {
        kind: u8,
        body: Vec<u8>,
        out: Vec<u8>,
        err: Vec<u8>,
    }

    fn describe(status: Option<i32>) -> String {
        let info = match status {
            Some(st) if libc::WIFSIGNALED(st) => process::ExitInfo { code: None, signal: Some(libc::WTERMSIG(st)) },
            Some(st) if libc::WIFEXITED(st) => process::ExitInfo { code: Some(libc::WEXITSTATUS(st)), signal: None },
            _ => return "ended without its result".into(),
        };
        format!("ended without its result ({})", info.describe())
    }

    pub(super) fn run(it: &mut Interp, items: Vec<Value>, f: &Value, workers: Option<u64>, at: Span) -> Exec<Value> {
        let n = items.len();
        let cores = std::thread::available_parallelism().map_or(1, |c| c.get()) as u64;
        let w = workers.unwrap_or(cores).min(n as u64) as usize;
        // What the program printed goes out now, as before a child starts (6.5: a reader that went
        // away stops the run; another failure waits for the run's end); each copy drops what
        // the run still holds.
        it.out.flush_or_stop();
        let board = match Board::new(w) {
            Ok(b) => b,
            Err(e) => return fail("Error", format!("parallel() cannot start its copies: {}", crate::syntax::span::os_message(&e))),
        };
        let same = crate::runtime::builtins::same_stream();
        let mut copies = Copies { list: Vec::with_capacity(w), board };
        let mut failed = None;
        {
            // No helper thread may hold these while a copy is made: the copy has no such thread
            // to let go of them.
            let program = crate::build::carried::fork_lock();
            let err_lock = std::io::stderr().lock();
            let pending = crate::runtime::builtins::fork_lock();
            let watch = process::fork_lock();
            // SAFETY: getpid has no preconditions.
            let parent = unsafe { libc::getpid() };
            for k in 0..w {
                let mut fds = [0; 2];
                // SAFETY: a new pipe into a two-int array.
                if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                    failed = Some(std::io::Error::last_os_error());
                    break;
                }
                // SAFETY: the copy runs only `copy_main`, which never returns.
                match unsafe { libc::fork() } {
                    0 => {
                        let others: Vec<i32> = copies.list.iter().map(|c| c.fd).chain([fds[0]]).collect();
                        copy_main(it, &items, f, at, k, fds[1], &copies.board, same, parent, &others, (program, err_lock, pending, watch))
                    }
                    -1 => {
                        failed = Some(std::io::Error::last_os_error());
                        // SAFETY: the pipe just made.
                        unsafe {
                            libc::close(fds[0]);
                            libc::close(fds[1]);
                        }
                        break;
                    }
                    pid => {
                        // SAFETY: the copy's end, which only it writes.
                        unsafe { libc::close(fds[1]) };
                        copies.list.push(Copy { pid, fd: fds[0], buf: Vec::new(), status: None, signalled: false });
                    }
                }
            }
        }
        for c in &copies.list {
            process::copy_started(c.pid);
        }
        // Fewer copies than asked share the items; none is an error.
        if copies.list.is_empty() {
            let why = failed.map_or_else(String::new, |e| format!(": {}", crate::syntax::span::os_message(&e)));
            return fail("Error", format!("parallel() cannot start a copy of the program{why}"));
        }
        let mut said: Vec<Option<Said>> = (0..n).map(|_| None).collect();
        // Items whose output is written, and the first item known to have failed.
        let mut shown = 0;
        let mut first: Option<usize> = None;
        loop {
            while shown < n && first.is_none_or(|f| shown <= f) && !process::interrupted() {
                let Some(s) = &said[shown] else { break };
                if !s.out.is_empty() {
                    it.out.write_bytes(&s.out)?;
                }
                if !s.err.is_empty() {
                    crate::runtime::builtins::to_stderr(it, &s.err)?;
                }
                shown += 1;
            }
            // An interrupt (6.5): the copies stop with the run, what they started with them.
            if process::interrupted() {
                copies.stop_all(false);
                process::stop_if_interrupted();
            }
            match first {
                Some(f) if shown > f => break,
                None if shown == n => break,
                _ => {}
            }
            if copies.list.iter().all(|c| c.fd < 0) {
                // Every copy has ended, and an item has no word: a copy ended between taking it
                // and saying so.
                let i = (shown..n).find(|&i| said[i].is_none()).unwrap_or(shown);
                let status = copies.list.iter().filter_map(|c| c.status).find(|&st| st != 0);
                said[i] = Some(Said { kind: LOST, body: describe(status).into_bytes(), out: Vec::new(), err: Vec::new() });
                first = Some(first.map_or(i, |f| f.min(i)));
                continue;
            }
            listen(&mut copies, &mut said, &mut first, n);
            // A failure: no copy takes another item, and those busy with later items stop.
            if let Some(f) = first {
                copies.board.stop().store(1, Ordering::SeqCst);
                for (k, c) in copies.list.iter_mut().enumerate() {
                    let cur = copies.board.cur(k).load(Ordering::SeqCst);
                    if c.status.is_none() && !c.signalled && cur != u64::MAX && cur as usize > f {
                        // SAFETY: a child not reaped yet.
                        unsafe { libc::kill(c.pid, libc::SIGTERM) };
                        c.signalled = true;
                    }
                }
            }
        }
        copies.stop_all(first.is_none());
        let Some(f) = first else {
            let results = said.into_iter().map(|s| Reader(&s.map(|s| s.body).unwrap_or_default()).value()).collect();
            return Ok(Value::list(results));
        };
        let s = said[f].take().unwrap();
        match s.kind {
            RAISED => {
                let Value::Error(e) = Reader(&s.body).value() else { unreachable!("a copy's error") };
                Err(Flow::Error(e))
            }
            EXITED => Err(Flow::Exit(i32::from_le_bytes(s.body[..4].try_into().unwrap()))),
            // The copy's panic hook wrote its line, which went out with the item's stderr.
            PANICKED => std::panic::resume_unwind(Box::new(String::from_utf8_lossy(&s.body).into_owned())),
            _ => {
                let msg = format!("parallel(): the copy of the program running items[{f}] {}", String::from_utf8_lossy(&s.body));
                Err(it.raise(Flow::Error(Rc::new(ErrorValue::new("Error", msg))), at))
            }
        }
    }

    /// Wait up to 100 ms for the copies, and take what they said; a copy that ended without its
    /// item's word failed that item.
    fn listen(copies: &mut Copies, said: &mut [Option<Said>], first: &mut Option<usize>, n: usize) {
        let mut fds: Vec<libc::pollfd> = copies.list.iter().filter(|c| c.fd >= 0).map(|c| libc::pollfd { fd: c.fd, events: libc::POLLIN, revents: 0 }).collect();
        // SAFETY: a valid array of pollfds.
        let r = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 100) };
        if r <= 0 {
            return;
        }
        for p in fds.iter().filter(|p| p.revents != 0) {
            let k = copies.list.iter().position(|c| c.fd == p.fd).unwrap();
            let c = &mut copies.list[k];
            let mut chunk = vec![0u8; 1 << 16];
            // SAFETY: reading into the chunk's own memory.
            let got = unsafe { libc::read(c.fd, chunk.as_mut_ptr().cast(), chunk.len()) };
            if got < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if got > 0 {
                c.buf.extend_from_slice(&chunk[..got as usize]);
                while c.buf.len() >= HEAD {
                    let len = |at: usize| u64::from_le_bytes(c.buf[at..at + 8].try_into().unwrap()) as usize;
                    let (body, out, err) = (len(5), len(13), len(21));
                    if c.buf.len() < HEAD + body + out + err {
                        break;
                    }
                    let i = u32::from_le_bytes(c.buf[..4].try_into().unwrap()) as usize;
                    let kind = c.buf[4];
                    let mut rest = c.buf.drain(..HEAD + body + out + err).skip(HEAD);
                    let body: Vec<u8> = rest.by_ref().take(body).collect();
                    let out: Vec<u8> = rest.by_ref().take(out).collect();
                    let err: Vec<u8> = rest.collect();
                    if kind != DONE {
                        *first = Some(first.map_or(i, |f| f.min(i)));
                    }
                    said[i] = Some(Said { kind, body, out, err });
                }
                continue;
            }
            // Its end: reaped, and its item failed if it said nothing about it.
            // SAFETY: the read end, closed once; then a wait for the child that closed the other.
            unsafe { libc::close(c.fd) };
            c.fd = -1;
            c.reap();
            let st = c.status.unwrap_or(0);
            let cur = copies.board.cur(k).load(Ordering::SeqCst);
            if (cur as usize) < n && said[cur as usize].is_none() {
                let cur = cur as usize;
                said[cur] = Some(Said { kind: LOST, body: describe(Some(st)).into_bytes(), out: Vec::new(), err: Vec::new() });
                *first = Some(first.map_or(cur, |f| f.min(cur)));
            }
        }
    }

    /// What a descriptor's file holds, which is then emptied (a copy's stdout or stderr).
    fn take(fd: i32) -> Vec<u8> {
        // SAFETY: fstat fills a zeroed struct; pread reads into the vector's own memory; the
        // file is a memfd of this copy.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 || st.st_size == 0 {
                return Vec::new();
            }
            let mut b = vec![0u8; st.st_size as usize];
            let mut done = 0;
            while done < b.len() {
                let r = libc::pread(fd, b[done..].as_mut_ptr().cast(), b.len() - done, done as libc::off_t);
                if r <= 0 {
                    break;
                }
                done += r as usize;
            }
            b.truncate(done);
            libc::ftruncate(fd, 0);
            libc::lseek(fd, 0, libc::SEEK_SET);
            b
        }
    }

    /// Write all of `b` to `fd`; a run that went away ends the copy.
    fn send(fd: i32, b: &[u8]) {
        let mut done = 0;
        while done < b.len() {
            // SAFETY: writing from the slice's own memory.
            let r = unsafe { libc::write(fd, b[done..].as_ptr().cast(), b.len() - done) };
            if r < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            if r <= 0 {
                // SAFETY: the copy ends here, with nothing of the run's to clean up.
                unsafe { libc::_exit(1) };
            }
            done += r as usize;
        }
    }

    /// A copy: take items until none are left (or the run says stop), call `f` on each, and say
    /// what came of it with what it printed. Never returns: the copy ends with `_exit`, so
    /// nothing of the run it was copied from (its workers, its run dir, its copies) is touched.
    #[allow(clippy::too_many_arguments)]
    fn copy_main(
        it: &mut Interp,
        items: &[Value],
        f: &Value,
        at: Span,
        k: usize,
        pipe: i32,
        board: &Board,
        same: bool,
        parent: libc::pid_t,
        others: &[i32],
        locks: (crate::build::carried::ForkLock, std::io::StderrLock<'static>, std::sync::MutexGuard<'static, Vec<u8>>, process::ForkLock),
    ) -> ! {
        let (program, err_lock, pending, watch) = locks;
        drop(err_lock);
        drop(pending);
        program.in_copy();
        it.out.discard();
        IN_COPY.store(true, Ordering::Relaxed);
        // SAFETY: plain calls on this process's own descriptors and settings.
        unsafe {
            // Ends with the run that made it (its watchdog stops what it started).
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if libc::getppid() != parent {
                libc::_exit(1);
            }
            let own = OWN_PIPE.swap(pipe, Ordering::Relaxed);
            for &fd in others.iter().chain([own].iter()).filter(|&&fd| fd >= 0) {
                libc::close(fd);
            }
            let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC);
            if null >= 0 {
                libc::dup2(null, 0);
                libc::close(null);
            }
        }
        watch.in_copy();
        // What the run had read ahead of input() isn't the copy's.
        {
            use std::io::BufRead;
            let mut stdin = std::io::stdin().lock();
            while let Ok(n) = stdin.fill_buf().map(<[u8]>::len) {
                if n == 0 {
                    break;
                }
                stdin.consume(n);
            }
        }
        // SAFETY: new memfds, put in place of stdout and stderr.
        let (out, err) = unsafe {
            let out = libc::memfd_create(c"v2-out".as_ptr(), libc::MFD_CLOEXEC);
            let err = if same { out } else { libc::memfd_create(c"v2-err".as_ptr(), libc::MFD_CLOEXEC) };
            if out < 0 || err < 0 {
                libc::_exit(1);
            }
            libc::dup2(out, 1);
            libc::dup2(err, 2);
            (out, err)
        };
        let n = items.len() as u64;
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| loop {
            if board.stop().load(Ordering::SeqCst) != 0 {
                break;
            }
            let i = board.next().fetch_add(1, Ordering::SeqCst);
            if i >= n {
                break;
            }
            board.cur(k).store(i, Ordering::SeqCst);
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                // Debug builds only: a copy's deliberate panic, for the exit-101 test (22.2).
                #[cfg(debug_assertions)]
                if std::env::var_os("V2_TEST_PANIC_COPY").is_some() {
                    panic!("V2_TEST_PANIC_COPY is set");
                }
                it.call_value(f, vec![items[i as usize].clone()], Vec::new(), at)
            }));
            let mut body = Vec::new();
            let kind = match r {
                Ok(Ok(v)) => match encode(&v, &mut body, 0) {
                    Ok(()) => DONE,
                    Err(bad) => {
                        let flow = match bad {
                            Bad::Type(t, path) => {
                                let at_path = if path.is_empty() { String::new() } else { format!(" at {path}") };
                                ErrorValue::new("TypeError", format!("parallel(): f(items[{i}]) returned a {t}{at_path}: only data comes back from a copy of the program (null, bool, int, float, str, bytes, list, dict, error)"))
                            }
                            Bad::Deep => ErrorValue::new("ValueError", format!("parallel(): f(items[{i}]) returned a value nested deeper than {MAX_DEPTH} levels (a list or dict that holds itself?)")),
                        };
                        body.clear();
                        raised(it, Flow::Error(Rc::new(flow)), at, &mut body)
                    }
                },
                Ok(Err(Flow::Exit(code))) => {
                    body.extend_from_slice(&code.to_le_bytes());
                    EXITED
                }
                Ok(Err(flow)) => raised(it, flow, at, &mut body),
                Err(p) => {
                    let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "unknown panic".into());
                    body.extend_from_slice(msg.as_bytes());
                    PANICKED
                }
            };
            let _ = it.out.flush();
            let o = take(out);
            let e = if same { Vec::new() } else { take(err) };
            let mut frame = Vec::with_capacity(HEAD + body.len() + o.len() + e.len());
            frame.extend_from_slice(&(i as u32).to_le_bytes());
            frame.push(kind);
            for len in [body.len(), o.len(), e.len()] {
                frame.extend_from_slice(&(len as u64).to_le_bytes());
            }
            frame.extend_from_slice(&body);
            frame.extend_from_slice(&o);
            frame.extend_from_slice(&e);
            send(pipe, &frame);
            if kind != DONE {
                break;
            }
        }));
        // SAFETY: the copy ends; what it printed went with its items.
        unsafe { libc::_exit(0) }
    }

    /// An error `f` raised, placed at the call if it has no place yet, as bytes.
    fn raised(it: &mut Interp, flow: Flow, at: Span, body: &mut Vec<u8>) -> u8 {
        match it.raise(flow, at) {
            Flow::Error(e) => {
                // Its data or cause can't come back: the error comes without them.
                if encode_error(&e, body, 0).is_err() {
                    body.clear();
                    let mut bare = ErrorValue::with_data(e.kind.clone(), e.message.clone(), Value::Null);
                    bare.lang = e.lang.clone();
                    bare.foreign_type = e.foreign_type.clone();
                    if let Some(s) = e.span.get() {
                        let _ = bare.span.set(*s);
                    }
                    if let Some(t) = e.trace.get() {
                        let _ = bare.trace.set(t.clone());
                    }
                    if let Some(h) = e.hint.get() {
                        let _ = bare.hint.set(h.clone());
                    }
                    if let Some(d) = e.detail.get() {
                        let _ = bare.detail.set(d.clone());
                    }
                    let _ = encode_error(&bare, body, 0);
                }
                RAISED
            }
            Flow::Exit(code) => {
                body.extend_from_slice(&code.to_le_bytes());
                EXITED
            }
            // `call_value` gives no other flow.
            _ => {
                body.push(T_NULL);
                DONE
            }
        }
    }
}
