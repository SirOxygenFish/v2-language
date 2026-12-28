//! Memory for small objects (INTERNALS 5.1): blocks of up to 128 bytes come from lists of freed
//! ones, one for each size in 16 bytes. A V2 program makes and drops small values all the time (a
//! list, a string, a closure's frame), and glibc's malloc and free were most of what one costs.
//!
//! The interpreter's thread has lists of its own (`mine`). Every other thread uses the shared ones,
//! under a lock. A list that is full goes to the shared ones whole, and an empty one takes such a
//! batch back, so blocks that one thread makes and another drops go round.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::iter::successors;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub struct Small;

const LARGEST: usize = 128;
const CLASSES: usize = LARGEST / 16 + 1;
/// How many blocks a list holds.
const FULL: u32 = 1024;
/// Where new blocks are cut from: 64 KB, at a multiple of that, which begin with this.
struct Chunk {
    next: *mut Chunk,
    /// The bytes cut from it (1 until no more are), and, in `give_back`, those that are free again and where their blocks are,
    /// a bit for each 16 bytes.
    cut: u32,
    free: u32,
    at: [u64; CHUNK / 1024],
}
const CHUNK: usize = 1 << 16;
/// (malloc's own 16 bytes: the next one lies right behind.)
const ROOM: usize = CHUNK - 16 - size_of::<Chunk>();

fn chunk_of<T>(p: *mut T) -> *mut Chunk {
    p.map_addr(|a| a & !(CHUNK - 1)).cast()
}

struct Chunks {
    first: *mut Chunk,
    len: usize,
    /// With so many, `give_back` looks at them.
    look_at: usize,
    /// malloc takes one at a multiple of 64 KB from its heap too.
    taught: bool,
}

impl Chunks {
    fn look_later(&mut self) {
        self.look_at = 128.max(self.len * 2);
    }
}

/// A freed block: the next one of its list, and, in a batch's first block, the next batch. 16 bytes.
struct Block {
    next: *mut Block,
    batch: *mut Block,
}

struct Lists {
    first: [*mut Block; CLASSES],
    len: [u32; CLASSES],
    fresh: *mut u8,
    left: usize,
}

impl Lists {
    /// `len` full: nothing is put in, so a thread that hasn't called `mine` always takes `slow_free`.
    const fn new(len: u32) -> Lists {
        Lists { first: [null_mut(); CLASSES], len: [len; CLASSES], fresh: null_mut(), left: 0 }
    }

    #[inline(always)]
    unsafe fn take(&mut self, class: usize) -> *mut u8 {
        let b = self.first[class];
        if !b.is_null() {
            self.first[class] = unsafe { (*b).next };
            self.len[class] -= 1;
        }
        b.cast()
    }

    #[inline(always)]
    unsafe fn put(&mut self, class: usize, p: *mut u8) {
        let b = p.cast::<Block>();
        unsafe { (*b).next = self.first[class] };
        self.first[class] = b;
        self.len[class] += 1;
    }

    /// The list, full, becomes a batch.
    fn keep(&mut self, class: usize, batches: &mut [*mut Block; CLASSES]) {
        let b = std::mem::replace(&mut self.first[class], null_mut());
        // SAFETY: a freed block, the first of the list.
        unsafe { (*b).batch = batches[class] };
        batches[class] = b;
        self.len[class] = 0;
    }

    /// No more is cut from the chunk at hand.
    unsafe fn leave(&mut self) {
        if !self.fresh.is_null() {
            unsafe { (*chunk_of(self.fresh)).cut = (ROOM - self.left) as u32 };
            (self.fresh, self.left) = (null_mut(), 0);
        }
    }

    /// A block no one had before, or null when there is no memory.
    unsafe fn cut(&mut self, class: usize, chunks: &mut Chunks) -> *mut u8 {
        let n = class * 16;
        if self.left < n && !unsafe { self.new_chunk(chunks) } {
            return null_mut();
        }
        let p = self.fresh;
        self.fresh = unsafe { p.add(n) };
        self.left -= n;
        p
    }

    /// The next blocks of the class too, up to 31, into its list, in the order they lie in: each one that `slow_alloc` gives takes
    /// the lock.
    unsafe fn more(&mut self, class: usize) {
        let (n, p) = (class * 16, self.fresh);
        let count = (self.left / n).min(31);
        for i in (0..count).rev() {
            unsafe { self.put(class, p.add(i * n)) };
        }
        self.fresh = unsafe { p.add(count * n) };
        self.left -= count * n;
    }

    /// (By itself: each block no one had before comes through `cut`.)
    #[cold]
    #[inline(never)]
    unsafe fn new_chunk(&mut self, chunks: &mut Chunks) -> bool {
        unsafe { self.leave() };
        // (Asked for a multiple of 64 KB, malloc looks for twice as much, so the hole that one chunk left would never serve
        // again. The first holes it finds may be others': those are held while it looks on.)
        let any = unsafe { Layout::from_size_align_unchecked(CHUNK - 16, 16) };
        let (mut p, mut others) = (null_mut(), [null_mut::<u8>(); 3]);
        for other in &mut others {
            p = unsafe { System.alloc(any) };
            if p.addr() % CHUNK == 0 {
                break;
            }
            *other = std::mem::replace(&mut p, null_mut());
        }
        for other in others.into_iter().filter(|p| !p.is_null()) {
            unsafe { System.dealloc(other, any) };
        }
        if p.is_null() {
            // (Twice as much is more than 128 KB: it would map each by itself. A page more than it looks for: what is free in its heap
            // may do for the lesson, which teaches it nothing then, but never for the lesson alone.)
            chunks.taught = chunks.taught || at_hand(2 * CHUNK + 4096);
            p = or_none(unsafe { System.alloc(Layout::from_size_align_unchecked(CHUNK - 16, CHUNK)) });
            // An older glibc (Ubuntu 22.04's) sets the few bytes behind it apart, up to 1 KB by where the place it found began, and
            // the next chunk wouldn't lie there. Made longer than what it sets apart, they join what follows.
            let few = others[0].addr() % CHUNK + 40;
            if few <= 1032 {
                // SAFETY: a block of malloc's own, held here alone.
                unsafe {
                    let mut behind = std::hint::black_box(libc::malloc(few));
                    if behind.addr() == p.addr() + CHUNK {
                        behind = std::hint::black_box(libc::realloc(behind, 2000));
                    }
                    libc::free(behind);
                }
            }
        }
        if p.is_null() {
            return false;
        }
        let p = p.cast::<Chunk>();
        unsafe { p.write(Chunk { next: chunks.first, cut: 1, free: 0, at: [0; _] }) };
        (chunks.first, chunks.len) = (p, chunks.len + 1);
        (self.fresh, self.left) = (unsafe { p.add(1) }.cast(), ROOM);
        true
    }
}

thread_local! {
    static MINE: UnsafeCell<Lists> = const { UnsafeCell::new(Lists::new(FULL)) };
    static IS_MINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The other threads' lists, and the full lists and the chunks of all.
struct Shared {
    lists: Lists,
    batches: [*mut Block; CLASSES],
    chunks: Chunks,
}

struct Locked(UnsafeCell<Shared>);
// SAFETY: reached only through `shared`, which holds `LOCK`.
unsafe impl Sync for Locked {}
static SHARED: Locked = Locked(UnsafeCell::new(Shared {
    lists: Lists::new(0),
    batches: [null_mut(); CLASSES],
    chunks: Chunks { first: null_mut(), len: 0, look_at: 128, taught: false },
}));
/// Not a `Mutex`: `fork` takes it in one process and lets it go in two (`shared`).
static LOCK: AtomicBool = AtomicBool::new(false);

extern "C" fn lock() {
    while LOCK.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        std::thread::yield_now();
    }
}

extern "C" fn unlock() {
    LOCK.store(false, Ordering::Release);
}

/// In a copy of the process, which would get its own copy of all the free blocks it was given if it looked at them.
extern "C" fn copied() {
    // SAFETY: this process's only thread holds the lock.
    unsafe { (*SHARED.0.get()).chunks.look_later() };
    unlock();
}

fn shared<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    // A copy of the process (`parallel()`) has only the thread that made it: another one's lock
    // would stay taken there.
    static FORKS: std::sync::Once = std::sync::Once::new();
    // SAFETY: three functions that take and let go of the lock.
    FORKS.call_once(|| unsafe {
        libc::pthread_atfork(Some(lock), Some(unlock), Some(copied));
    });
    lock();
    // SAFETY: this thread holds the lock, and `f` allocates nothing through here.
    let r = f(unsafe { &mut *SHARED.0.get() });
    unlock();
    r
}

impl Shared {
    /// The blocks waiting here, a batch or else what the other threads freed: `to` was empty.
    fn refill(&mut self, class: usize, to: &mut Lists) {
        let b = self.batches[class];
        if b.is_null() {
            to.first[class] = std::mem::replace(&mut self.lists.first[class], null_mut());
            to.len[class] = std::mem::take(&mut self.lists.len[class]);
        } else {
            // SAFETY: a batch's first block, freed.
            self.batches[class] = unsafe { (*b).batch };
            to.first[class] = b;
            to.len[class] = FULL;
        }
    }

    /// `f` gets each freed block of a class: `own` ones, those here and the batches'. It may write to them: what comes next is
    /// read before.
    unsafe fn each(&self, class: usize, own: &Lists, mut f: impl FnMut(*mut Block)) {
        let batches = successors(Some(self.batches[class]), |&b| (!b.is_null()).then(|| unsafe { (*b).batch }));
        for mut b in [own.first[class], self.lists.first[class]].into_iter().chain(batches) {
            while !b.is_null() {
                let next = unsafe { (*b).next };
                f(b);
                b = next;
            }
        }
    }

    /// A freed block serves its own size only, so each time the chunks have doubled those that are free again go back to
    /// malloc. The free blocks of the others come back into the lists in the order they lie in: in any other one each is a
    /// cache miss, for the values made of them and at the next look. In each 64 MB (malloc's heap for a thread is made of such
    /// pieces) the free one that lies last stays: malloc would give the end of its heap to the kernel, a page fault for each 4 KB
    /// when the next values need it. `own`: the lists of the interpreter's thread, which this is.
    unsafe fn give_back(&mut self, own: &mut Lists) {
        unsafe {
            for class in 1..CLASSES {
                self.each(class, own, |b| {
                    let (c, i) = (&mut *chunk_of(b), b.addr() % CHUNK / 16);
                    c.at[i / 64] |= 1 << (i % 64);
                    c.free += class as u32 * 16;
                    (*b).batch = std::ptr::without_provenance_mut(class);
                });
            }
            *own = Lists::new(0);
            (self.batches, self.lists.first, self.lists.len) = ([null_mut(); CLASSES], [null_mut(); CLASSES], [0; CLASSES]);
            let piece = |c: *mut Chunk| c.addr() >> 26 & 63;
            let (mut last, mut c) = ([null_mut(); 64], self.chunks.first);
            while !c.is_null() {
                if (*c).free == (*c).cut {
                    last[piece(c)] = c.max(last[piece(c)]);
                }
                c = (*c).next;
            }
            let mut at = &raw mut self.chunks.first;
            while !(*at).is_null() {
                let c = *at;
                if (*c).free == (*c).cut && c != last[piece(c)] {
                    *at = (*c).next;
                    System.dealloc(c.cast(), Layout::from_size_align_unchecked(CHUNK - 16, CHUNK));
                    self.chunks.len -= 1;
                    continue;
                }
                for i in (0..CHUNK / 1024).rev() {
                    while let Some(bit) = (*c).at[i].checked_ilog2() {
                        (*c).at[i] ^= 1 << bit;
                        let b = c.cast::<Block>().add(i * 64 + bit as usize);
                        let class = (*b).batch.addr();
                        if own.len[class] == FULL {
                            own.keep(class, &mut self.batches);
                        }
                        own.put(class, b.cast());
                    }
                }
                (*c).free = 0;
                at = &raw mut (*c).next;
            }
            self.chunks.look_later();
        }
    }
}

/// The calling thread is the interpreter's: it gets lists of its own.
pub fn mine() {
    if !IS_MINE.replace(true) {
        // SAFETY: this thread's own, empty until now.
        MINE.with(|l| unsafe { (*l.get()).len = [0; CLASSES] });
    }
}

#[cold]
#[inline(never)]
fn slow_alloc(class: usize) -> *mut u8 {
    if !IS_MINE.get() {
        return shared(|s| unsafe {
            if s.lists.first[class].is_null() && !s.batches[class].is_null() {
                let mut l = Lists::new(0);
                s.refill(class, &mut l);
                (s.lists.first[class], s.lists.len[class]) = (l.first[class], l.len[class]);
            }
            let p = s.lists.take(class);
            if p.is_null() { s.lists.cut(class, &mut s.chunks) } else { p }
        });
    }
    // SAFETY: this thread's own, and nothing below allocates through here.
    MINE.with(|l| unsafe {
        let l = &mut *l.get();
        shared(|s| {
            s.refill(class, l);
            let p = l.take(class);
            if !p.is_null() {
                return p;
            }
            if l.left < class * 16 && s.chunks.len >= s.chunks.look_at {
                l.leave();
                s.give_back(l);
            }
            let p = l.cut(class, &mut s.chunks);
            l.more(class);
            p
        })
    })
}

#[cold]
#[inline(never)]
unsafe fn slow_free(class: usize, p: *mut u8) {
    unsafe {
        if !IS_MINE.get() {
            return shared(|s| {
                if s.lists.len[class] == FULL {
                    s.lists.keep(class, &mut s.batches);
                }
                s.lists.put(class, p);
            });
        }
        MINE.with(|l| {
            let l = &mut *l.get();
            shared(|s| l.keep(class, &mut s.batches));
            l.put(class, p);
        });
    }
}

/// Whether malloc mapped the block at `p` by itself: it begins 16 bytes into a page, with glibc's mark for that in the word before.
/// (One of its heap may lie there too.)
fn mapped(p: *mut u8) -> bool {
    // SAFETY: the word is in the same page as what it is before.
    p as usize % 4096 == 16 && unsafe { std::hint::black_box(p).cast::<usize>().wrapping_sub(1).read_volatile() } & 2 != 0
}

/// malloc asks the kernel for each big block by itself and gives it the free end of its
/// heap back: a loop's values then cost a page fault for every 4 KB, each round. Once a block that it mapped so is let go of
/// whole, those of up to its size come from the heap, and twice as much stays there. But `p`'s `n` bytes may never be let go
/// of whole (a text is cut to its length), or the next block is longer, or there are two: so where one came mapped, an empty
/// one of four times its size is let go of (twice as much may be free in the heap, which would teach nothing), of up to
/// 32 MB, where malloc stops learning.
fn big(p: *mut u8, n: usize) -> *mut u8 {
    const MOST: usize = (32 << 20) - 8192;
    if (1 << 17..MOST).contains(&n) && mapped(p) {
        at_hand((4 * n).min(MOST));
    }
    p
}

/// The biggest block of its own that malloc was taught (`at_hand`), and the biggest that was let go of.
static TAUGHT: AtomicUsize = AtomicUsize::new(0);
static GONE: AtomicUsize = AtomicUsize::new(1 << 16);

/// Whether malloc mapped the empty block of `n` bytes: one from a hole in its heap teaches it nothing.
fn at_hand(n: usize) -> bool {
    TAUGHT.fetch_max(n, Ordering::Relaxed);
    // SAFETY: what malloc gives, a block or null.
    unsafe {
        let p = std::hint::black_box(libc::malloc(n));
        let own = mapped(p.cast());
        libc::free(p);
        own
    }
}

/// Whether malloc had none left once: Rust ends the program with abort() then, as glibc does when it finds its heap damaged.
pub static NONE_LEFT: AtomicBool = AtomicBool::new(false);

fn or_none(p: *mut u8) -> *mut u8 {
    if p.is_null() {
        NONE_LEFT.store(true, Ordering::Relaxed);
    }
    p
}

// (Not in line: they would be in all the places that take memory.)
#[inline(never)]
unsafe fn large(l: Layout) -> *mut u8 {
    big(or_none(unsafe { System.alloc(l) }), l.size())
}
/// One that grows past twice the biggest that was let go of gets a block of its own, as if malloc had been taught nothing: there it
/// grows without a copy, and many side by side leave no holes. (One over malloc's limit is cut, before any of it is touched.)
#[inline(never)]
unsafe fn larger(p: *mut u8, l: Layout, size: usize) -> *mut u8 {
    unsafe {
        let taught = TAUGHT.load(Ordering::Relaxed);
        if size < l.size() {
            big(p, l.size());
        } else if size < taught && size > 2 * GONE.load(Ordering::Relaxed) && !mapped(p) && l.align() <= 16 {
            let q = std::hint::black_box(libc::malloc(taught + 4096));
            if !q.is_null() {
                let q = libc::realloc(q, size) as *mut u8;
                std::ptr::copy_nonoverlapping(p, q, l.size());
                System.dealloc(p, l);
                return q;
            }
        }
        or_none(System.realloc(p, l, size))
    }
}
/// Once 4 MB of malloc's blocks were let go of, 4 MB stay at the end of its heap, for a program that makes many values anew (a
/// table in each round). Not from the start: lists that only grow, side by side, take less while they are mapped.
#[inline(never)]
unsafe fn gone(p: *mut u8, l: Layout) {
    static SUM: AtomicUsize = AtomicUsize::new(0);
    unsafe { System.dealloc(p, l) };
    if l.size() > GONE.load(Ordering::Relaxed) {
        GONE.store(l.size(), Ordering::Relaxed);
    }
    let sum = SUM.load(Ordering::Relaxed);
    if sum < 4 << 20 {
        let sum = sum + l.size();
        SUM.store(if sum >= 4 << 20 && !at_hand(2 << 20) { 0 } else { sum }, Ordering::Relaxed);
    }
}

#[inline(always)]
fn class(l: Layout) -> Option<usize> {
    (l.size() <= LARGEST && l.align() <= 16).then(|| l.size().div_ceil(16))
}

// SAFETY: a block is at least as big as its layout asks (its class rounds up) and aligned to 16, it
// is in one list or in use, and a layout gives the same class when its block comes back.
unsafe impl GlobalAlloc for Small {
    #[inline]
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let Some(class) = class(l) else { return unsafe { large(l) } };
        let p = MINE.with(|l| unsafe { (*l.get()).take(class) });
        if p.is_null() { slow_alloc(class) } else { p }
    }

    #[inline]
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        let Some(class) = class(l) else { return unsafe { gone(p, l) } };
        MINE.with(|l| unsafe {
            let l = &mut *l.get();
            if l.len[class] < FULL {
                l.put(class, p);
            } else {
                slow_free(class, p);
            }
        });
    }

    #[inline]
    unsafe fn realloc(&self, p: *mut u8, l: Layout, size: usize) -> *mut u8 {
        unsafe {
            let new = Layout::from_size_align_unchecked(size, l.align());
            match (class(l), class(new)) {
                (None, None) => larger(p, l, size),
                (Some(a), Some(b)) if a == b => p,
                _ => {
                    let q = self.alloc(new);
                    if !q.is_null() {
                        std::ptr::copy_nonoverlapping(p, q, l.size().min(size));
                        self.dealloc(p, l);
                    }
                    q
                }
            }
        }
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        unsafe {
            if class(l).is_none() {
                return or_none(System.alloc_zeroed(l));
            }
            let p = self.alloc(l);
            if !p.is_null() {
                std::ptr::write_bytes(p, 0, l.size());
            }
            p
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(n: usize) -> Layout {
        Layout::from_size_align(n, 8).unwrap()
    }

    /// The tests that count blocks or chunks take turns: one's thread would give the other's back.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Every size around each class, made, grown and shrunk, keeps its bytes and its alignment.
    fn sizes_keep_their_bytes() {
        let a = Small;
        for from in 1..=200usize {
            for to in [1, 15, 16, 17, 127, 128, 129, 200, from + 1] {
                unsafe {
                    let p = a.alloc(layout(from));
                    assert_eq!(p as usize % 16, 0);
                    let other = a.alloc(layout(from));
                    for i in 0..from {
                        p.add(i).write(i as u8);
                        other.add(i).write(0xEE);
                    }
                    let q = a.realloc(p, layout(from), to);
                    assert_eq!(q as usize % 16, 0);
                    assert!((0..from.min(to)).all(|i| q.add(i).read() == i as u8), "{from} to {to}");
                    a.dealloc(q, layout(to));
                    let z = a.alloc_zeroed(layout(from));
                    assert!((0..from).all(|i| z.add(i).read() == 0), "{from} zeroed");
                    a.dealloc(z, layout(from));
                    a.dealloc(other, layout(from));
                }
            }
        }
    }

    #[test]
    fn small_blocks_are_whole_on_any_thread() {
        sizes_keep_their_bytes();
        std::thread::spawn(|| {
            mine();
            sizes_keep_their_bytes();
        })
        .join()
        .unwrap();
    }

    /// Five times 512 chunks' worth of blocks, each time of another size, take the chunks of about two of them, and a few
    /// blocks that stay in use are left alone.
    #[test]
    fn chunks_that_are_free_again_serve_other_sizes() {
        let _turn = TURN.lock();
        std::thread::spawn(|| {
            mine();
            let chunks = || shared(|s| s.chunks.len);
            let (before, mut kept) = (chunks(), vec![]);
            for size in [16, 112, 32, 128, 48] {
                let blocks: Vec<usize> = (0..512 * CHUNK / size).map(|i| unsafe {
                    let p = Small.alloc(layout(size)).cast::<usize>();
                    p.write(i);
                    p as usize
                }).collect();
                for (i, &p) in blocks.iter().enumerate() {
                    assert_eq!(unsafe { (p as *const usize).read() }, i);
                    if i % 50_000 == 7 {
                        kept.push((p, i, size));
                    } else {
                        unsafe { Small.dealloc(p as *mut u8, layout(size)) };
                    }
                }
            }
            let more = chunks() - before;
            assert!(more < 1_700, "{more} chunks more");
            // Then these go too, and no block is given out twice.
            for (p, i, size) in kept {
                assert_eq!(unsafe { (p as *const usize).read() }, i);
                unsafe { Small.dealloc(p as *mut u8, layout(size)) };
            }
            let mut seen = std::collections::HashSet::new();
            for size in [16, 112, 32, 128, 48] {
                assert!((0..100_000).all(|_| seen.insert(unsafe { Small.alloc(layout(size)) } as usize)), "{size}");
            }
        })
        .join()
        .unwrap();
    }

    /// Runs a test again for each of `ways`, in a process of its own: what the others let go of teaches malloc, and a thread may get the
    /// heap that one of theirs had. Gives the way there, and None here.
    fn alone(test: &str, ways: &[&str]) -> Option<String> {
        if let Ok(way) = std::env::var("V2_ALLOC_WAY") {
            return Some(way);
        }
        for way in ways {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            let out = cmd.args(["--exact", &format!("alloc::tests::{test}"), "--nocapture"]).env("V2_ALLOC_WAY", way).output().unwrap();
            let said = String::from_utf8_lossy(&out.stdout);
            assert!(out.status.success() && said.contains("1 passed"), "{test} {way}: {said}{}", String::from_utf8_lossy(&out.stderr));
        }
        None
    }

    /// Blocks of malloc's heap lie 16 bytes into a page too, 1 in 256: they don't count as mapped by themselves.
    #[test]
    fn a_block_of_the_heap_is_not_a_mapped_one() {
        unsafe {
            // (malloc maps each block over 32 MB.)
            let big = libc::malloc(64 << 20);
            assert!(mapped(big.cast()));
            libc::free(big);
            // (With malloc's own word each takes 4,112 bytes, so it lies 16 further into its page than the one before.)
            let blocks: Vec<_> = (0..2000).map(|_| libc::malloc(4104)).collect();
            let there: Vec<_> = blocks.iter().filter(|&&p| p as usize % 4096 == 16).map(|&p| mapped(p.cast())).collect();
            blocks.into_iter().for_each(|p| libc::free(p));
            assert!(!there.is_empty() && !there.contains(&true), "{there:?}");
        }
    }

    /// No chunk is mapped by itself, however much is free at the end of malloc's heap: 32 bytes less each time, 256 KB in all, so
    /// malloc makes its heap longer meanwhile.
    #[test]
    fn a_chunk_comes_from_the_heap_whatever_is_free_there() {
        if alone("a_chunk_comes_from_the_heap_whatever_is_free_there", &[""]).is_none() {
            return;
        }
        let own = std::thread::spawn(|| unsafe {
            let mut chunks = Chunks { first: null_mut(), len: 0, look_at: 128, taught: false };
            let mut own = vec![];
            for i in 0..8000 {
                assert!(Lists::new(FULL).new_chunk(&mut chunks));
                let p = std::mem::replace(&mut chunks.first, null_mut()).cast::<usize>();
                if std::hint::black_box(p).wrapping_sub(1).read_volatile() & 2 != 0 {
                    own.push(i);
                }
                System.dealloc(p.cast(), Layout::from_size_align_unchecked(CHUNK - 16, CHUNK));
                std::hint::black_box(libc::malloc(8));
            }
            own
        });
        assert_eq!(own.join().unwrap(), Vec::<i32>::new());
    }

    /// 100 MB of blocks, each time of another size, take the pages of those before: malloc has them in two heaps, and gives the end
    /// of neither back to the kernel. So too where the first holes it finds have no multiple of 64 KB.
    #[test]
    fn chunks_in_two_heaps_keep_their_pages() {
        let Some(holes) = alone("chunks_in_two_heaps_keep_their_pages", &["0", "3"]) else {
            return;
        };
        let pages = std::thread::spawn(move || unsafe {
            mine();
            // (What lies between them stays.)
            let holes: Vec<_> = (0..holes.parse().unwrap())
                .map(|_| (System.alloc(layout(100_000)), std::hint::black_box(System.alloc(layout(2_000)))).0)
                .collect();
            for hole in holes {
                System.dealloc(hole, layout(100_000));
            }
            // (A huge page counts as one, or as 512 small ones if the kernel has none at hand.)
            libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
            let new_pages = || {
                let mut u = std::mem::zeroed::<libc::rusage>();
                libc::getrusage(libc::RUSAGE_THREAD, &mut u);
                u.ru_minflt
            };
            let mut before = 0;
            for (i, size) in [128, 112, 96, 80].into_iter().cycle().take(24).enumerate() {
                // (Then it has all the memory it takes: two rounds'.)
                if i == 12 {
                    before = new_pages();
                }
                let mut last = null_mut::<Block>();
                for _ in 0..(100 << 20) / size {
                    let p = Small.alloc(layout(size)).cast::<Block>();
                    (*p).next = last;
                    last = p;
                }
                while !last.is_null() {
                    let next = (*last).next;
                    Small.dealloc(last.cast(), layout(size));
                    last = next;
                }
            }
            new_pages() - before
        });
        let pages = pages.join().unwrap();
        assert!(pages < 5000, "{pages} new pages");
    }

    /// Blocks made by one thread and dropped by the other come back to the first: in 200 rounds of
    /// 5,000 blocks, the two threads never hold more than a few rounds' worth of different ones.
    #[test]
    fn blocks_handed_to_another_thread_come_back() {
        let _turn = TURN.lock();
        for maker_is_mine in [false, true] {
            let (to, from) = std::sync::mpsc::sync_channel::<Vec<usize>>(1);
            let maker = std::thread::spawn(move || {
                if maker_is_mine {
                    mine();
                }
                let mut seen = std::collections::HashSet::<usize>::new();
                for round in 0..200usize {
                    let blocks: Vec<usize> = (0..5000).map(|i| unsafe {
                        let p = Small.alloc(layout(120)).cast::<usize>();
                        p.write(round * 5000 + i);
                        p as usize
                    }).collect();
                    seen.extend(&blocks);
                    to.send(blocks).unwrap();
                }
                seen.len()
            });
            if !maker_is_mine {
                mine();
            }
            for (round, blocks) in from.iter().enumerate() {
                for (i, &p) in blocks.iter().enumerate() {
                    unsafe {
                        assert_eq!((p as *mut usize).read(), round * 5000 + i);
                        Small.dealloc(p as *mut u8, layout(120));
                    }
                }
            }
            let seen = maker.join().unwrap();
            assert!(seen < 40_000, "{seen} different blocks for 5,000 at a time");
        }
    }
}
