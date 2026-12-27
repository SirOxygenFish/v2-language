//! Memory for small objects (INTERNALS 5.1): blocks of up to 128 bytes come from lists of freed
//! ones, one for each size in 16 bytes. A V2 program makes and drops small values all the time (a
//! list, a string, a closure's frame), and glibc's malloc and free were most of what one costs.
//!
//! The interpreter's thread has lists of its own (`mine`). Every other thread uses the shared ones,
//! under a lock. A list that is full goes to the shared ones whole, and an empty one takes such a
//! batch back, so blocks that one thread makes and another drops go round.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::UnsafeCell;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub struct Small;

const LARGEST: usize = 128;
const CLASSES: usize = LARGEST / 16 + 1;
/// How many blocks a list holds.
const FULL: u32 = 1024;
/// Where new blocks are cut from.
const CHUNK: usize = 1 << 16;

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

    /// A block no one had before, or null when there is no memory.
    unsafe fn cut(&mut self, class: usize) -> *mut u8 {
        let n = class * 16;
        if self.left < n {
            let p = unsafe { System.alloc(Layout::from_size_align_unchecked(CHUNK, 16)) };
            if p.is_null() {
                return p;
            }
            (self.fresh, self.left) = (p, CHUNK);
        }
        let p = self.fresh;
        self.fresh = unsafe { p.add(n) };
        self.left -= n;
        p
    }
}

thread_local! {
    static MINE: UnsafeCell<Lists> = const { UnsafeCell::new(Lists::new(FULL)) };
    static IS_MINE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The other threads' lists, and the full lists of all.
struct Shared {
    lists: Lists,
    batches: [*mut Block; CLASSES],
}

struct Locked(UnsafeCell<Shared>);
// SAFETY: reached only through `shared`, which holds `LOCK`.
unsafe impl Sync for Locked {}
static SHARED: Locked = Locked(UnsafeCell::new(Shared { lists: Lists::new(0), batches: [null_mut(); CLASSES] }));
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

fn shared<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    // A copy of the process (`parallel()`) has only the thread that made it: another one's lock
    // would stay taken there.
    static FORKS: std::sync::Once = std::sync::Once::new();
    // SAFETY: three functions that only take or let go of the lock.
    FORKS.call_once(|| unsafe {
        libc::pthread_atfork(Some(lock), Some(unlock), Some(unlock));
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

    /// `from`'s list, full, becomes a batch.
    fn keep(&mut self, class: usize, from: &mut Lists) {
        let b = std::mem::replace(&mut from.first[class], null_mut());
        // SAFETY: a freed block, the first of the list.
        unsafe { (*b).batch = self.batches[class] };
        self.batches[class] = b;
        from.len[class] = 0;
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
            if p.is_null() { s.lists.cut(class) } else { p }
        });
    }
    // SAFETY: this thread's own, and nothing below allocates through here.
    MINE.with(|l| unsafe {
        let l = &mut *l.get();
        shared(|s| s.refill(class, l));
        let p = l.take(class);
        if p.is_null() { l.cut(class) } else { p }
    })
}

#[cold]
#[inline(never)]
unsafe fn slow_free(class: usize, p: *mut u8) {
    unsafe {
        if !IS_MINE.get() {
            return shared(|s| {
                if s.lists.len[class] == FULL {
                    let mut l = Lists::new(0);
                    std::mem::swap(&mut l.first[class], &mut s.lists.first[class]);
                    s.lists.len[class] = 0;
                    s.keep(class, &mut l);
                }
                s.lists.put(class, p);
            });
        }
        MINE.with(|l| {
            let l = &mut *l.get();
            shared(|s| s.keep(class, l));
            l.put(class, p);
        });
    }
}

/// malloc asks the kernel for each big block by itself (its data is 16 bytes into a page) and gives it the free end of its
/// heap back: a loop's values then cost a page fault for every 4 KB, each round. Once a block that it mapped so is let go of
/// whole, those of up to its size come from the heap, and twice as much stays there. But `p`'s `n` bytes may never be let go
/// of whole (a text is cut to its length), or the next block is longer, or there are two: so where one came mapped, an empty
/// one of four times its size is let go of (twice as much may be free in the heap, which would teach nothing), of up to
/// 32 MB, where malloc stops learning.
fn big(p: *mut u8, n: usize) -> *mut u8 {
    const MOST: usize = (32 << 20) - 8192;
    if (1 << 17..MOST).contains(&n) && p as usize % 4096 == 16 {
        at_hand((4 * n).min(MOST));
    }
    p
}

fn at_hand(n: usize) {
    // SAFETY: what malloc gives, a block or null.
    unsafe { libc::free(std::hint::black_box(libc::malloc(n))) }
}

// (Not in line: they would be in all the places that take memory.)
#[inline(never)]
unsafe fn large(l: Layout) -> *mut u8 {
    big(unsafe { System.alloc(l) }, l.size())
}
#[inline(never)]
unsafe fn larger(p: *mut u8, l: Layout, size: usize) -> *mut u8 {
    if size < l.size() {
        big(p, l.size());
    }
    unsafe { System.realloc(p, l, size) }
}
/// Once 4 MB of malloc's blocks were let go of, 4 MB stay at the end of its heap, for a program that makes many values anew (a
/// table in each round). Not from the start: lists that only grow, side by side, take less while they are mapped.
#[inline(never)]
unsafe fn gone(p: *mut u8, l: Layout) {
    static SUM: AtomicUsize = AtomicUsize::new(0);
    unsafe { System.dealloc(p, l) };
    let sum = SUM.load(Ordering::Relaxed);
    if sum < 4 << 20 {
        SUM.store(sum + l.size(), Ordering::Relaxed);
        if sum + l.size() >= 4 << 20 {
            at_hand(2 << 20);
        }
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
                return System.alloc_zeroed(l);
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

    /// Blocks made by one thread and dropped by the other come back to the first: in 200 rounds of
    /// 5,000 blocks, the two threads never hold more than a few rounds' worth of different ones.
    #[test]
    fn blocks_handed_to_another_thread_come_back() {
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
