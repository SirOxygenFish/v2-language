//! Standard input, which `input()`, `read_file("/dev/stdin")` and the blocks share: each takes what comes next (INTERNALS
//! 5.10, 9.9). What was read and not given out yet is held here; in a built program its compiled code holds it
//! (v2rt/io.c), as its `input()` is its own.

use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::{self, BufRead, ErrorKind, PipeReader, PipeWriter, Read, Seek, SeekFrom};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileExt;
use std::process::ChildStdin;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::thread::JoinHandle;

use super::builtins::{lend_terminal, terminal_back, wait_for_foreground, BuiltinDef};
use super::call::ParamSpec;
use super::error::fail;
use super::value::Value;
use crate::build::carried;
use crate::engines::process::{self, Pipe};
use crate::sys;

/// The most that a block is given at once, and the room that a read has: with less, the rest of a packet would be lost (5.10).
const CHUNK: usize = 1 << 16;

/// The same after some went back: turns of a line each don't move a whole chunk each time.
const LITTLE: usize = 1 << 12;

/// `buf[at..]` was read and not given out yet.
struct Held {
    buf: Vec<u8>,
    at: usize,
    /// How much a block gets next: from `LITTLE` twice as much each time.
    next: usize,
    /// The position of the file behind `buf`, when `settle` has put it back to `at`.
    end: Option<u64>,
}

thread_local! {
    static HELD: RefCell<Held> = const { RefCell::new(Held { buf: Vec::new(), at: 0, next: CHUNK, end: None }) };
    /// Whether the worker that asked last was told that there is nothing yet, and waits for it itself.
    static WAITS: Cell<Option<bool>> = const { Cell::new(None) };
}

impl Held {
    fn next(&mut self) -> usize {
        let next = self.next;
        self.next = CHUNK.min(next * 2);
        next
    }

    /// After `settle`: the file's position goes behind `buf` again. If somebody has read the descriptor itself, what is there
    /// comes next, not `buf`.
    fn resume(&mut self) {
        let Some((end, mut file)) = self.end.take().zip(file()) else { return };
        let held = (self.buf.len() - self.at) as i64;
        if file.seek(SeekFrom::Current(held)).ok() != Some(end) {
            let _ = file.seek(SeekFrom::Current(-held));
            self.at = self.buf.len();
        }
    }
}

impl Read for Held {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let n = self.fill_buf()?.read(out)?;
        self.consume(n);
        Ok(n)
    }
}

impl BufRead for Held {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.resume();
        if self.at == self.buf.len() {
            self.at = 0;
            self.buf.resize(CHUNK, 0);
            let read = read(&mut self.buf);
            self.buf.truncate(*read.as_ref().unwrap_or(&0));
            read?;
        }
        Ok(&self.buf[self.at..])
    }

    fn consume(&mut self, n: usize) {
        self.at += n;
    }
}

/// One read, which waits: nothing at the end, and when stdin isn't open for reading.
fn read(buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match sys::read(sys::STDIN, buf) {
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            // A program that had it too made it non-blocking, as Node does with a pipe.
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                let _ = sys::poll(sys::STDIN, libc::POLLIN, -1);
            }
            Err(e) if e.raw_os_error() == Some(libc::EBADF) => return Ok(0),
            done => return done,
        }
    }
}

/// The next line, with its line break, added to `line`: how many bytes (0: the input has ended).
pub fn line(line: &mut Vec<u8>) -> io::Result<usize> {
    HELD.with_borrow_mut(|h| h.read_until(b'\n', line))
}

/// Everything up to the end (`process::read_capped`).
pub fn rest(cap: usize, out: &mut Vec<u8>) -> io::Result<bool> {
    HELD.with_borrow_mut(|h| process::read_capped(h, cap, 0, out))
}

/// What is held, no more than `most` bytes of it: given out now.
pub fn take(most: usize) -> Vec<u8> {
    carried::stdin_take(most).unwrap_or_else(|| {
        HELD.with_borrow_mut(|h| {
            h.resume();
            let from = h.at;
            h.at = h.buf.len().min(from.saturating_add(most));
            h.buf[from..h.at].to_vec()
        })
    })
}

/// In a copy that `parallel` made: what is held isn't its own. Both share the file's position, so nothing seeks here.
pub fn forget() {
    HELD.with_borrow_mut(|h| h.at = h.buf.len());
}

/// `bytes` come next, before what is held.
pub fn give(bytes: &[u8]) {
    let theirs = carried::stdin_give(bytes);
    HELD.with_borrow_mut(|h| {
        h.resume();
        h.next = LITTLE;
        match h.at.checked_sub(bytes.len()) {
            _ if theirs => {}
            Some(at) => {
                h.buf[at..h.at].copy_from_slice(bytes);
                h.at = at;
            }
            None => (h.buf, h.at) = ([bytes, &h.buf[h.at..]].concat(), 0),
        }
    });
}

/// What a block gets: what is held, else what one read gives, nothing at the end. Without `wait`, `None` when nothing is
/// there yet.
fn some(wait: bool) -> io::Result<Option<Vec<u8>>> {
    let most = HELD.with_borrow_mut(Held::next);
    let mut got = take(most);
    if got.is_empty() {
        // (Never anything on a pipe's other end, `<&1`: `read` says that it is the end.)
        if !wait && sys::poll(sys::STDIN, libc::POLLIN, 0)? == 0 && sys::open_for_reading(sys::STDIN) {
            return Ok(None);
        }
        got.resize(CHUNK, 0);
        let n = read(&mut got)?;
        got.truncate(n);
        if n > most {
            give(&got.split_off(most));
        }
    }
    Ok(Some(got))
}

/// The file that it is (`v2 x.v2 < data.txt`), by a descriptor of its own; `None`: a terminal or a pipe.
pub fn file() -> Option<&'static File> {
    static FILE: OnceLock<Option<File>> = OnceLock::new();
    let open = || sys::STDIN.try_clone_to_owned().ok().map(File::from).filter(|f| f.metadata().is_ok_and(|m| m.is_file()));
    FILE.get_or_init(open).as_ref()
}

/// Before a worker or a program may read the descriptor itself (9.9): a file's position goes back to where V2 has given it
/// out to. What is held stays, for when nobody does. Whether the descriptor gives what comes next: not where a program that
/// a block started has read on from behind what is held, which then isn't what the file has there.
pub fn settle() -> bool {
    carried::stdin_settle().unwrap_or_else(|| {
        HELD.with_borrow_mut(|h| {
            let held = &h.buf[h.at..];
            if !held.is_empty() && h.end.is_none() {
                h.end = file().and_then(|f| seek_back(f, held));
            }
            h.at == h.buf.len() || h.end.is_some()
        })
    })
}

/// The position of `f` goes back to where `held` was read, if it is there: where it was before.
fn seek_back(mut f: &File, held: &[u8]) -> Option<u64> {
    let at = f.seek(SeekFrom::Current(-(held.len() as i64))).ok()?;
    let mut there = vec![0; held.len().min(512)];
    if f.read_exact_at(&mut there, at).is_ok() && held.starts_with(&there) {
        return Some(at + held.len() as u64);
    }
    let _ = f.seek(SeekFrom::Current(held.len() as i64));
    None
}

/// What a program that a block starts gets as its stdin (17.3): V2's own; a pipe for a `Relay` when V2 holds some of it,
/// which this takes; and none in the terminal's background, as a worker (9.9).
pub fn for_program() -> (Pipe, Vec<u8>) {
    process::remember_terminal();
    let settled = settle();
    if sys::in_foreground(sys::STDIN) == Some(false) {
        (Pipe::Null, Vec::new())
    } else if settled {
        (Pipe::Inherit, Vec::new())
    } else {
        (Pipe::Piped, take(usize::MAX))
    }
}

/// A thread that moves what V2 held, then what comes on stdin after it, to a program's pipe, until the program has ended.
pub struct Relay {
    stop: PipeWriter,
    thread: JoinHandle<Vec<u8>>,
    /// The program's end of the pipe, for what it leaves there.
    left: File,
}

impl Relay {
    pub fn start(to: ChildStdin, held: Vec<u8>) -> io::Result<Relay> {
        let left = File::open(format!("/proc/self/fd/{}", to.as_raw_fd()))?;
        let (stopped, stop) = io::pipe()?;
        let thread = process::spawn_helper(std::thread::Builder::new(), move || pass_on(to, held, stopped))?;
        Ok(Relay { stop, thread, left })
    }

    /// The program has ended: what it didn't read comes next.
    pub fn end(mut self) {
        drop(self.stop);
        let rest = self.thread.join().unwrap_or_default();
        let mut back = vec![0; sys::waiting(self.left.as_fd())];
        if !back.is_empty() && self.left.read_exact(&mut back).is_err() {
            back.clear(); // a process that outlived the program took it
        }
        give(&[back, rest].concat());
    }
}

/// `next`, then what is read, as far as the pipe has room, up to the end of the input or `stopped`: what is left of it.
fn pass_on(to: ChildStdin, mut next: Vec<u8>, stopped: PipeReader) -> Vec<u8> {
    loop {
        let wait = if next.is_empty() { (sys::STDIN, libc::POLLIN) } else { (to.as_fd(), libc::POLLOUT) };
        match sys::poll_each(&[(stopped.as_fd(), libc::POLLIN), wait], -1) {
            Ok(ready) if ready[0] == 0 => {}
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            _ => return next,
        }
        if next.is_empty() {
            next.resize(CHUNK, 0);
            let n = read(&mut next).unwrap_or(0);
            next.truncate(n);
            if n == 0 {
                return next;
            }
        } else {
            // As much as goes in without waiting once there is room for any.
            match sys::write(to.as_fd(), &next[..next.len().min(libc::PIPE_BUF)]) {
                Ok(n) => drop(next.drain(..n)),
                Err(_) => return next,
            }
        }
    }
}

/// Whether the worker whose call V2 has just run waits for input itself from now on (8.5); `None`: it called something else.
pub fn waits() -> Option<bool> {
    WAITS.take()
}

/// It has some, needs none any more, or is gone.
pub fn wait_over() {
    process::stop_if_interrupted();
    terminal_back(false);
}

/// What an adapter gets in `init` as `stdin` (9.3): `"some"` gives what comes next, as bytes, empty at the end; `"ready"`
/// the same, or null when there is nothing yet; bytes that it gives back come next again; and js says with true that it is to
/// set raw mode, with false that it has ended it.
pub static FOR_BLOCKS: BuiltinDef = BuiltinDef {
    name: "stdin",
    params: &[ParamSpec::req("what")],
    f: |it, args, _| {
        process::remember_terminal();
        if let Value::Bool(raw) = args[0] {
            process::RAW_MODE.store(raw, Ordering::SeqCst);
            return Ok(Value::Null);
        }
        WAITS.set(Some(false));
        let wait = match &args[0] {
            Value::Bytes(back) => {
                give(back);
                wait_over();
                return Ok(Value::Null);
            }
            Value::Str(s) if &**s == "some" => true,
            Value::Str(s) if &**s == "ready" => false,
            _ => return fail("ValueError", "stdin() takes \"some\", \"ready\" or the bytes to give back".to_string()),
        };
        wait_for_foreground(); // (the worker, in a session of its own, wouldn't be stopped for reading)
        // Still behind, where SIGTTOU is ignored or no shell is left: V2's own read fails there or stops it, as any program's.
        let wait = wait || sys::in_foreground(sys::STDIN) == Some(false);
        lend_terminal(true);
        // A prompt that the block printed shows first.
        it.out.flush_or_stop();
        let read = some(wait);
        process::stop_if_interrupted();
        if matches!(read, Ok(None)) {
            WAITS.set(Some(true));
        } else {
            terminal_back(false);
        }
        match read {
            Ok(got) => Ok(got.map_or(Value::Null, |b| Value::Bytes(b.into()))),
            Err(e) => fail("IOError", format!("cannot read from stdin: {}", crate::syntax::span::os_message(&e))),
        }
    },
};
