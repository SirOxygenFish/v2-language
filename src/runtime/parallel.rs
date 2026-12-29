//! `parallel(items, f, workers: null)` (INTERNALS 5.15, DOCS 3.11): `f` over a list's items in
//! forked copies of the run, with the results, the output and the first failure a loop calling
//! `f` on each item in turn would give.

use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::error::{fail, flow, type_error, value_error, ErrorValue, Exec, Flow};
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
    flow("Error", format!("parallel(): a copy of the program can't {what}")).hint(Some("do that part before or after parallel(): a copy can't run blocks or reach another language's process"))
}

pub(crate) use copies::{crashed, died, error_bytes};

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

/// `e` met one step further in, at `step`.
fn at(e: Bad, step: String) -> Bad {
    match e {
        Bad::Type(t, path) => Bad::Type(t, step + &path),
        deep => deep,
    }
}

fn encode(v: &Value, b: &mut Vec<u8>, depth: usize) -> Result<(), Bad> {
    if depth > MAX_DEPTH {
        return Err(Bad::Deep);
    }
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
                encode(x, b, depth + 1).map_err(|e| at(e, format!("[{}]", super::value::quoted_text(k))))?;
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
    encode(&e.data, b, depth + 1).map_err(|x| at(x, ".data".to_string()))?;
    encode(&e.cause, b, depth + 1).map_err(|x| at(x, ".cause".to_string()))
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
        let mut e = ErrorValue::with_data(kind, message.into(), Value::Null);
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
    use std::fs::File;
    use std::io::{ErrorKind, PipeReader, PipeWriter, Read, Seek, SeekFrom, Write};
    use std::os::fd::AsFd;
    use std::os::unix::{fs::FileExt, process::ExitStatusExt};
    use std::sync::atomic::AtomicU64;
    use std::sync::{Mutex, MutexGuard};
    use std::time::{Duration, Instant};

    use crate::engines::process;
    use crate::sys;

    /// What a copy says about an item: its result, the error it raised, the code it exited with,
    /// native code's crash, a panic of V2's; and here, that it ended without saying.
    const DONE: u8 = 0;
    const RAISED: u8 = 1;
    const EXITED: u8 = 2;
    const CRASHED: u8 = 3;
    const LOST: u8 = 4;

    /// A frame's head: the item (u32), the kind, and the lengths of its body, its stdout and its
    /// stderr (u64 each).
    const HEAD: usize = 4 + 1 + 8 * 3;

    /// How long a stopped copy gets to end on its own (its watchdog stopping what it started)
    /// before it is killed, as the interrupt path waits for its children (6.5).
    const STOP_WAIT: Duration = Duration::from_millis(500);

    /// In a copy: the write end of the pipe to the run it belongs to, the item it is at, the files that take its stdout
    /// and stderr (`None`: the same one), and how much of each the run has.
    struct Own {
        pipe: PipeWriter,
        item: u32,
        out: File,
        err: Option<File>,
        sent: [u64; 2],
    }

    /// A copy this one makes closes this one's (it would hold the pipe open past this copy's end).
    static OWN: Mutex<Option<Own>> = Mutex::new(None);

    fn own() -> MutexGuard<'static, Option<Own>> {
        OWN.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The page the copies and the run share: the next item to take, whether to stop taking
    /// them, and each copy's item (`u64::MAX`: none).
    struct Board(sys::SharedWords);

    impl Board {
        fn new(copies: usize) -> std::io::Result<Board> {
            let b = Board(sys::SharedWords::new(2 + copies)?);
            for k in 0..copies {
                b.cur(k).store(u64::MAX, Ordering::SeqCst);
            }
            Ok(b)
        }

        fn next(&self) -> &AtomicU64 {
            &self.0[0]
        }

        fn stop(&self) -> &AtomicU64 {
            &self.0[1]
        }

        fn cur(&self, k: usize) -> &AtomicU64 {
            &self.0[2 + k]
        }
    }

    /// One copy, as the run sees it.
    struct Copy {
        pid: libc::pid_t,
        /// The read end of its pipe, until that has reached its end.
        pipe: Option<PipeReader>,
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
            self.list.iter_mut().for_each(Copy::reap);
        }

        /// `sig` to every copy whose pipe is open.
        fn signal(&self, sig: i32) {
            for c in self.list.iter().filter(|c| c.pipe.is_some()) {
                // (It isn't reaped, so its pid is still its own.)
                let _ = sys::kill(c.pid, sig);
            }
        }

        /// Wait up to `ms` for the copies whose pipe is open: the places of those that say something, or have ended.
        fn heard(&self, ms: i32) -> Vec<usize> {
            let (at, pipes): (Vec<_>, Vec<_>) = self.list.iter().enumerate().filter_map(|(k, c)| Some((k, c.pipe.as_ref()?.as_fd()))).unzip();
            let heard = sys::readable(&pipes, ms).unwrap_or_default();
            if heard.is_empty() {
                process::wake_copies();
            }
            heard.into_iter().map(|i| at[i]).collect()
        }

        /// Until `deadline`, wait for the copies' pipes to close (each copy's end), reaping each;
        /// what they still say is dropped.
        fn wait_ends(&mut self, deadline: Instant) {
            loop {
                let left = deadline.saturating_duration_since(Instant::now());
                if self.list.iter().all(|c| c.pipe.is_none()) || left.is_zero() {
                    return;
                }
                for k in self.heard(left.as_millis().clamp(1, 100) as i32) {
                    if self.list[k].read(&mut [0; 4096]) == Some(0) {
                        self.list[k].reap();
                    }
                }
            }
        }
    }

    impl Copy {
        /// What it says next, into `chunk`: how much, 0 at its end; `None` when a signal came first.
        fn read(&mut self, chunk: &mut [u8]) -> Option<usize> {
            match self.pipe.as_mut()?.read(chunk) {
                Err(e) if e.kind() == ErrorKind::Interrupted => None,
                got => Some(got.unwrap_or(0)),
            }
        }

        /// Close its pipe and wait for the copy's end, once: it is ending or killed.
        fn reap(&mut self) {
            self.pipe = None;
            while self.status.is_none() {
                match sys::wait_pid(self.pid, 0) {
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    ended => {
                        self.status = Some(ended.map_or(0, |(_, status)| status));
                        process::copy_reaped(self.pid);
                    }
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
        status.map_or("ended without its result".into(), |st| format!("ended without its result ({})", process::ExitInfo::from_status(ExitStatusExt::from_raw(st)).describe()))
    }

    pub(super) fn run(it: &mut Interp, items: Vec<Value>, f: &Value, workers: Option<u64>, at: Span) -> Exec<Value> {
        let n = items.len();
        let cores = std::thread::available_parallelism().map_or(1, |c| c.get()) as u64;
        let w = workers.unwrap_or(cores).min(n as u64) as usize;
        // What the program printed goes out now, as before a child starts (6.5: a reader that went
        // away stops the run; another failure waits for the run's end); each copy drops what
        // the run still holds.
        it.out.flush_or_stop();
        // A block that a copy loads may need the run dir: one for all of them, and the run removes it.
        crate::config::rundir::fix();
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
            let parent = std::process::id();
            for k in 0..w {
                let (reader, pipe) = match std::io::pipe() {
                    Ok(ends) => ends,
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                };
                #[allow(unsafe_code)] // Not in `sys`: only the locks above make it safe.
                // SAFETY: the copy runs only `copy_main`, which never returns. It has this thread alone: what V2's
                // others lock is held above, and the allocator and libc let go of their own locks in it.
                let pid = unsafe { libc::fork() };
                match pid {
                    0 => {
                        let others = copies.list.iter_mut().filter_map(|c| c.pipe.take()).chain([reader]).collect();
                        copy_main(it, &items, f, at, k, pipe, &copies.board, same, parent, others, (program, err_lock, pending, watch))
                    }
                    -1 => {
                        failed = Some(std::io::Error::last_os_error());
                        break;
                    }
                    // (Its end of the pipe is closed here, so only it writes there.)
                    pid => copies.list.push(Copy { pid, pipe: Some(reader), buf: Vec::new(), status: None, signalled: false }),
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
            if copies.list.iter().all(|c| c.pipe.is_none()) {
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
                        let _ = sys::kill(c.pid, libc::SIGTERM);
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
            CRASHED => {
                let text = String::from_utf8_lossy(&s.body);
                let (signal, what) = text.split_once(": ").unwrap_or(("", &text));
                let mut e = ErrorValue::new("ForeignError", what);
                e.foreign_type = Some(signal.into());
                Err(it.raise(Flow::Error(Rc::new(e)), at))
            }
            _ => {
                let msg = format!("parallel(): the copy of the program running items[{f}] {}", String::from_utf8_lossy(&s.body));
                it.fail_at("Error", msg, at)
            }
        }
    }

    /// Wait up to 100 ms for the copies, and take what they said; a copy that ended without its
    /// item's word failed that item.
    fn listen(copies: &mut Copies, said: &mut [Option<Said>], first: &mut Option<usize>, n: usize) {
        for k in copies.heard(100) {
            let c = &mut copies.list[k];
            let mut chunk = vec![0u8; 1 << 16];
            let Some(got) = c.read(&mut chunk) else { continue };
            if got > 0 {
                c.buf.extend_from_slice(&chunk[..got]);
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
            c.reap();
            let st = c.status;
            let cur = copies.board.cur(k).load(Ordering::SeqCst);
            if (cur as usize) < n && said[cur as usize].is_none() {
                let cur = cur as usize;
                said[cur] = Some(Said { kind: LOST, body: describe(st).into_bytes(), out: Vec::new(), err: Vec::new() });
                *first = Some(first.map_or(cur, |f| f.min(cur)));
            }
        }
    }

    /// This copy's word on its item, with what the item printed; a run that went away ends the copy. (Without the heap,
    /// which a crash may have damaged.)
    fn say(kind: u8, body: &[u8]) {
        let mut own = own();
        let Some(Own { pipe, item, out, err, sent }) = own.as_mut() else { sys::hard_exit(1) };
        let ends = [Some(&*out), err.as_ref()].map(|f| f.map_or(0, |mut f| f.seek(SeekFrom::End(0)).unwrap_or(0)));
        let printed = [0, 1].map(|i| ends[i].saturating_sub(sent[i]));
        // A small body goes with its head, in one write.
        let mut head = [0; 512];
        head[..4].copy_from_slice(&item.to_le_bytes());
        head[4] = kind;
        for (i, len) in [body.len() as u64, printed[0], printed[1]].into_iter().enumerate() {
            head[5 + 8 * i..][..8].copy_from_slice(&len.to_le_bytes());
        }
        let (first, rest) = body.split_at(body.len().min(head.len() - HEAD));
        head[HEAD..][..first.len()].copy_from_slice(first);
        let mut told = pipe.write_all(&head[..HEAD + first.len()]).and_then(|()| pipe.write_all(rest));
        for (i, f) in [Some(&*out), err.as_ref()].into_iter().enumerate() {
            if let Some(f) = f.filter(|_| printed[i] > 0) {
                told = told.and_then(|()| pour(f, sent[i], ends[i], pipe));
            }
        }
        *sent = ends;
        if told.is_err() {
            sys::hard_exit(1);
        }
    }

    /// What `f` (a copy's stdout or stderr) holds from `at` to `end` goes to the run. The file isn't emptied: a thread or a
    /// child of the native code's may be writing there, which goes with the next item.
    fn pour(f: &File, mut at: u64, end: u64, pipe: &mut PipeWriter) -> std::io::Result<()> {
        let mut chunk = [0; 1 << 14];
        while at < end {
            let n = chunk.len().min((end - at) as usize);
            f.read_exact_at(&mut chunk[..n], at)?;
            pipe.write_all(&chunk[..n])?;
            at += n as u64;
        }
        let _ = sys::free_start(f, end);
        Ok(())
    }

    /// Native code ends this copy (16.7), and its item raised `error`, as `error_bytes` has it.
    pub(crate) fn died(error: &[u8]) -> ! {
        say(RAISED, error);
        sys::hard_exit(0)
    }

    /// The same where that error can't be made: `line` is the signal's name and what happened.
    pub(crate) fn crashed(line: &[u8]) -> ! {
        say(CRASHED, line);
        sys::hard_exit(0)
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
        pipe: PipeWriter,
        board: &Board,
        same: bool,
        parent: u32,
        others: Vec<PipeReader>,
        locks: (crate::build::carried::ForkLock, std::io::StderrLock<'static>, MutexGuard<'static, Vec<u8>>, process::ForkLock),
    ) -> ! {
        let (program, err_lock, pending, watch) = locks;
        drop(err_lock);
        drop(pending);
        program.in_copy();
        it.out.in_copy();
        IN_COPY.store(true, Ordering::Relaxed);
        // Ends with the run that made it (its watchdog stops what it started).
        let _ = sys::die_with_parent(libc::SIGTERM);
        if std::os::unix::process::parent_id() != parent {
            sys::hard_exit(1);
        }
        drop(others);
        if let Ok(null) = File::open("/dev/null") {
            let _ = sys::redirect(sys::STDIN, null);
        }
        // What the run had read ahead of input() isn't the copy's.
        let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
        // (No second file for one stream.)
        let (Ok(out), Ok(err)) = (sys::memory_file(c"v2-out"), (!same).then(|| sys::memory_file(c"v2-err")).transpose()) else { sys::hard_exit(1) };
        let _ = sys::redirect(sys::STDOUT, &out);
        let _ = sys::redirect(sys::STDERR, err.as_ref().unwrap_or(&out));
        *own() = Some(Own { pipe, item: 0, out, err, sent: [0; 2] });
        // (Not sooner: a stop puts back the settings of the terminal it finds.)
        watch.in_copy();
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
            if let Some(own) = own().as_mut() {
                own.item = i as u32;
            }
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
                                flow("TypeError", format!("parallel(): f(items[{i}]) returned a {t}{at_path}: only data comes back from a copy of the program (null, bool, int, float, str, bytes, list, dict, error)"))
                            }
                            Bad::Deep => flow("ValueError", format!("parallel(): f(items[{i}]) returned a value nested deeper than {MAX_DEPTH} levels (a list or dict that holds itself?)")),
                        };
                        body.clear();
                        raised(it, flow, at, &mut body)
                    }
                },
                Ok(Err(flow)) => raised(it, flow, at, &mut body),
                // The panic's hook has said why, which goes with what the item printed. It is the copy's end and not the run's:
                // native code there may have written over V2's memory.
                Err(_) => {
                    body = describe(Some(101 << 8)).into_bytes();
                    LOST
                }
            };
            let _ = it.out.flush();
            say(kind, &body);
            if kind != DONE {
                break;
            }
        }));
        // (What it printed went with its items.)
        sys::hard_exit(0)
    }

    /// `e` as bytes, without its data and cause if they can't come back.
    pub(crate) fn error_bytes(e: &ErrorValue) -> Vec<u8> {
        let mut body = Vec::new();
        if encode_error(e, &mut body, 0).is_err() {
            body.clear();
            let mut bare = ErrorValue::clone(e);
            (bare.data, bare.cause) = (Value::Null, Value::Null);
            let _ = encode_error(&bare, &mut body, 0);
        }
        body
    }

    /// An error `f` raised, placed at the call if it has no place yet, as bytes.
    fn raised(it: &mut Interp, flow: Flow, at: Span, body: &mut Vec<u8>) -> u8 {
        match it.raise(flow, at) {
            Flow::Error(e) => {
                *body = error_bytes(&e);
                RAISED
            }
            Flow::Exit(code) => {
                body.extend_from_slice(&code.to_le_bytes());
                EXITED
            }
            _ => unreachable!("call_value gives no other flow"),
        }
    }
}
