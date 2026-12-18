// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! A per-thread size-class allocator (#277) shared by the Linux
//! `clojure-rs` binary and the compiled-program runtime.
//!
//! Small blocks (1 to 1024 bytes, alignment at most 16) come from
//! per-thread free lists, one per size class, else are bumped out of
//! size-scaled slabs taken from the system allocator (4 KiB minimum,
//! up to 16 KiB, 16 times the triggering block size above the floor).
//! `GlobalAlloc` passes the size back on free, so a block carries no
//! header. Larger or over-aligned blocks go to the system allocator,
//! which is also the one `alloc_zeroed` asks for large zeroed blocks
//! (fresh pages stay untouched).
//!
//! Blocks are plain memory, so any thread may free any block: it joins
//! the freeing thread's list. Once a thread has freed
//! [`DONATE_BYTES`] of one class since its last exchange, it donates
//! that list to a global pool, and a thread whose list runs dry adopts
//! a donated chain before bumping, so threads that free what others
//! allocate pass the memory back instead of hoarding it. A thread's
//! exit donates all its lists and the unused rest of its slab the same
//! way. Slabs are never returned to the system.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

const CLASSES: usize = 20;
const CLASS_SIZES: [usize; CLASSES] = [
    16, 32, 48, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 640, 768, 896, 1024,
];
const MAX_SMALL: usize = 1024;
const MIN_SLAB: usize = 4 * 1024;
const BLOCKS_PER_SLAB: usize = 16;
/// Bytes of one class a thread frees between donations.
const DONATE_BYTES: usize = 256 * 1024;
/// [`POOL_MASK`] bit for donated slab tails.
const TAILS_BIT: u32 = 1 << CLASSES;

/// The size class for `(size - 1) / 16`, sizes 1 to 1024.
const CLASS_OF: [u8; MAX_SMALL / 16] = class_table();

/// The smallest class holding each 16-byte bucket's largest size.
const fn class_table() -> [u8; MAX_SMALL / 16] {
    let mut table = [0u8; MAX_SMALL / 16];
    let (mut bucket, mut class) = (0, 0);
    while bucket < table.len() {
        while CLASS_SIZES[class] < (bucket + 1) * 16 {
            class += 1;
        }
        table[bucket] = class as u8;
        bucket += 1;
    }
    table
}

/// The size class serving `layout`, if small.
#[inline]
fn class(layout: Layout) -> Option<usize> {
    let bucket = layout.size().wrapping_sub(1) >> 4;
    (bucket < CLASS_OF.len() && layout.align() <= 16).then(|| usize::from(CLASS_OF[bucket]))
}

/// One thread's lists and current slab (addresses; 0 is none).
struct Heap {
    free: [Cell<usize>; CLASSES],
    freed: [Cell<usize>; CLASSES],
    bump: Cell<usize>,
    end: Cell<usize>,
    guarded: Cell<bool>,
}

/// Donated memory, linked through each item's second word: per class,
/// chains of free blocks; and unused slab tails (first word: the end).
struct Pool {
    chains: [usize; CLASSES],
    tails: usize,
}

static POOL: Mutex<Pool> = Mutex::new(Pool {
    chains: [0; CLASSES],
    tails: 0,
});
/// Bit `c`: `POOL` holds a class-`c` chain; [`TAILS_BIT`]: a tail.
/// Changed only under the lock; read without it as a hint.
static POOL_MASK: AtomicU32 = AtomicU32::new(0);

/// Donates the thread's memory when the thread exits.
struct ExitGuard;

impl Drop for ExitGuard {
    fn drop(&mut self) {
        HEAP.with(|heap| {
            (0..CLASSES).for_each(|c| donate(heap, c));
            donate_tail(heap);
        });
    }
}

thread_local! {
    static HEAP: Heap = const {
        Heap {
            free: [const { Cell::new(0) }; CLASSES],
            freed: [const { Cell::new(0) }; CLASSES],
            bump: Cell::new(0),
            end: Cell::new(0),
            guarded: Cell::new(false),
        }
    };
    static EXIT: ExitGuard = const { ExitGuard };
}

fn lock() -> MutexGuard<'static, Pool> {
    POOL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Word `i` of a free block or slab tail.
///
/// # Safety
/// `at` is a 16-byte-aligned free block or slab tail of this allocator.
unsafe fn word(at: usize, i: usize) -> usize {
    // SAFETY: the caller's block is ours, aligned and at least 16 bytes.
    unsafe { *(at as *const usize).add(i) }
}

/// Set word `i` of a free block or slab tail.
///
/// # Safety
/// As [`word`].
unsafe fn set_word(at: usize, i: usize, value: usize) {
    // SAFETY: as `word`.
    unsafe { *(at as *mut usize).add(i) = value }
}

/// Size-class allocator; see the module docs.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClassAlloc;

// Out of line: inlined into every allocation site, the fast paths
// add about a megabyte of text (resident, so peak RSS) for no
// measurable speed.
// SAFETY: small blocks are distinct `CLASS_SIZES[c] >= size` spans of
// slabs, 16-byte aligned (slabs are; every class is a multiple of 16),
// handed out once until freed; everything else is `System`'s.
unsafe impl GlobalAlloc for ClassAlloc {
    #[inline(never)]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        match class(layout) {
            Some(c) => alloc_small(c) as *mut u8,
            // SAFETY: the caller's layout contract, passed on.
            None => unsafe { System.alloc(layout) },
        }
    }

    #[inline(never)]
    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        match class(layout) {
            // SAFETY: `block` came from `alloc_small(c)` (same layout).
            Some(c) => unsafe { free_small(block as usize, c) },
            // SAFETY: `block` came from `System` with this layout.
            None => unsafe { System.dealloc(block, layout) },
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        match class(layout) {
            // SAFETY: a fresh block of at least `layout.size()` bytes.
            Some(c) => unsafe { zeroed(alloc_small(c) as *mut u8, layout.size()) },
            // SAFETY: the caller's layout contract, passed on.
            None => unsafe { System.alloc_zeroed(layout) },
        }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller guarantees `new_size` is a valid size for
        // this alignment.
        let new = unsafe { Layout::from_size_align_unchecked(new_size, layout.align()) };
        match (class(layout), class(new)) {
            // SAFETY: a `System` block, resized under the caller's contract.
            (None, None) => unsafe { System.realloc(block, layout, new_size) },
            (Some(a), Some(b)) if a == b => block,
            // SAFETY: a fresh block for `new`, and the caller's live
            // `block` of `layout`.
            _ => unsafe { moved(self.alloc(new), block, layout, new_size) },
        }
    }
}

/// `block` zeroed for `size` bytes (null, out of memory, stays null).
///
/// # Safety
/// `block` is null or a fresh block of at least `size` bytes.
unsafe fn zeroed(block: *mut u8, size: usize) -> *mut u8 {
    if !block.is_null() {
        // SAFETY: the caller's fresh block.
        unsafe { block.write_bytes(0, size) };
    }
    block
}

/// `realloc`'s move: `block`'s first `layout.size().min(new_size)`
/// bytes into `to`, then `block` freed; a null `to` (out of memory)
/// leaves `block` as it was.
///
/// # Safety
/// `to` is null or a fresh block of at least `new_size` bytes; `block`
/// is a live block of `layout`.
unsafe fn moved(to: *mut u8, block: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
    if !to.is_null() {
        // SAFETY: two distinct live blocks, each holding the bytes copied.
        unsafe {
            ptr::copy_nonoverlapping(block, to, layout.size().min(new_size));
            ClassAlloc.dealloc(block, layout);
        }
    }
    to
}

/// A block of class `c` (0 when out of memory).
#[inline]
fn alloc_small(c: usize) -> usize {
    HEAP.with(|heap| {
        let head = heap.free[c].get();
        if head == 0 {
            return refill(heap, c);
        }
        // SAFETY: a listed block is free and holds its successor.
        heap.free[c].set(unsafe { word(head, 0) });
        head
    })
}

/// Return a class-`c` block to this thread's list.
///
/// # Safety
/// `block` is a live block of class `c` from [`alloc_small`].
#[inline]
unsafe fn free_small(block: usize, c: usize) {
    HEAP.with(|heap| {
        // SAFETY: the caller's block is ours and no longer used.
        unsafe { set_word(block, 0, heap.free[c].get()) };
        heap.free[c].set(block);
        let freed = heap.freed[c].get() + CLASS_SIZES[c];
        heap.freed[c].set(freed);
        if freed >= DONATE_BYTES {
            donate(heap, c);
        }
    });
}

/// The empty-list path: a donated chain, else a bumped block.
#[cold]
#[inline(never)]
fn refill(heap: &Heap, c: usize) -> usize {
    if POOL_MASK.load(Ordering::Relaxed) & (1 << c) != 0 {
        let head = adopt_chain(c);
        if head != 0 {
            // SAFETY: an adopted chain is ours; its head holds its successor.
            heap.free[c].set(unsafe { word(head, 0) });
            heap.freed[c].set(0);
            return head;
        }
    }
    bump(heap, CLASS_SIZES[c], system_slab)
}

/// A new slab's address (0 when the system is out of memory).
fn system_slab(len: usize) -> usize {
    // SAFETY: a valid non-zero layout.
    unsafe { System.alloc(Layout::from_size_align(len, 16).unwrap()) as usize }
}

/// `size` bytes from the current span, starting a new one (from
/// `slab` when no tail is pooled) when it runs out; the old span's
/// last few bytes go unused. 0 when out of memory.
fn bump(heap: &Heap, size: usize, slab: fn(usize) -> usize) -> usize {
    if heap.end.get() - heap.bump.get() < size {
        let Some((start, end)) = new_span(heap, slab, size) else {
            return 0;
        };
        heap.bump.set(start);
        heap.end.set(end);
    }
    let at = heap.bump.get();
    heap.bump.set(at + size);
    at
}

/// A fresh span: a donated tail, else a new slab. The first one arms
/// the exit guard.
fn new_span(heap: &Heap, slab: fn(usize) -> usize, block_size: usize) -> Option<(usize, usize)> {
    if !heap.guarded.replace(true) {
        // A thread already tearing down its locals cannot arm it.
        let _ = EXIT.try_with(|_| ());
    }
    if POOL_MASK.load(Ordering::Relaxed) & TAILS_BIT != 0 {
        if let Some(span) = adopt_tail(block_size) {
            return Some(span);
        }
    }
    let len = (block_size * BLOCKS_PER_SLAB).max(MIN_SLAB);
    let start = slab(len);
    (start != 0).then_some((start, start + len))
}

/// Move this thread's class-`c` list to the pool.
fn donate(heap: &Heap, c: usize) {
    heap.freed[c].set(0);
    let head = heap.free[c].replace(0);
    if head != 0 {
        let mut pool = lock();
        // SAFETY: the list was ours; its head now links the pool's chains.
        unsafe { set_word(head, 1, pool.chains[c]) };
        pool.chains[c] = head;
        POOL_MASK.fetch_or(1 << c, Ordering::Relaxed);
    }
}

/// Take a donated class-`c` chain (0 when none is left).
fn adopt_chain(c: usize) -> usize {
    let mut pool = lock();
    let head = pool.chains[c];
    if head != 0 {
        // SAFETY: a pooled chain head links the next chain.
        pool.chains[c] = unsafe { word(head, 1) };
    }
    let empty = u32::from(pool.chains[c] == 0);
    POOL_MASK.fetch_and(!(empty << c), Ordering::Relaxed);
    head
}

/// Move this thread's unused slab tail to the pool.
fn donate_tail(heap: &Heap) {
    let (at, end) = (heap.bump.replace(0), heap.end.replace(0));
    if at != end {
        let mut pool = lock();
        // SAFETY: an unused tail of at least 16 bytes (every class is
        // a multiple of 16) that this thread no longer bumps.
        unsafe {
            set_word(at, 0, end);
            set_word(at, 1, pool.tails);
        }
        pool.tails = at;
        POOL_MASK.fetch_or(TAILS_BIT, Ordering::Relaxed);
    }
}

fn adopt_tail(block_size: usize) -> Option<(usize, usize)> {
    let mut pool = lock();
    let mut link = &mut pool.tails as *mut usize;
    let mut at = pool.tails;
    while at != 0 {
        let (end, next) = unsafe { (word(at, 0), word(at, 1)) }; // SAFETY: pooled tails hold both words.
        if end - at >= block_size {
            unsafe { *link = next }; // SAFETY: `link` points to this chain's head or predecessor link.
            let empty = u32::from(pool.tails == 0);
            POOL_MASK.fetch_and(!(empty << CLASSES), Ordering::Relaxed);
            return Some((at, end));
        }
        link = unsafe { (at as *mut usize).add(1) }; // SAFETY: pooled tails store their next link in word 1.
        at = next;
    }
    let empty = u32::from(pool.tails == 0);
    POOL_MASK.fetch_and(!(empty << CLASSES), Ordering::Relaxed);
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout(size: usize) -> Layout {
        Layout::from_size_align(size, 8).unwrap()
    }

    // The allocator's entry points by address, so the tests stay safe
    // code (each test frees only its own live blocks, at their sizes).
    fn alloc(l: Layout) -> usize {
        // SAFETY: a valid non-zero layout.
        unsafe { ClassAlloc.alloc(l) as usize }
    }

    fn zeroed(l: Layout) -> usize {
        // SAFETY: as `alloc`.
        unsafe { ClassAlloc.alloc_zeroed(l) as usize }
    }

    fn free(p: usize, l: Layout) {
        // SAFETY: a live block of this layout.
        unsafe { ClassAlloc.dealloc(p as *mut u8, l) }
    }

    fn resize(p: usize, l: Layout, size: usize) -> usize {
        // SAFETY: a live block of this layout, to a valid size.
        unsafe { ClassAlloc.realloc(p as *mut u8, l, size) as usize }
    }

    fn bytes(p: usize, n: usize) -> &'static mut [u8] {
        // SAFETY: a live block of at least `n` bytes, used only while live.
        unsafe { std::slice::from_raw_parts_mut(p as *mut u8, n) }
    }

    #[test]
    fn classes_fit_every_small_size() {
        assert_eq!(class_table(), CLASS_OF);
        for size in 1..=MAX_SMALL {
            let c = class(layout(size)).unwrap();
            assert!(CLASS_SIZES[c] >= size, "{size}");
            assert!(c == 0 || CLASS_SIZES[c - 1] < size, "{size}");
        }
        assert_eq!(class(layout(MAX_SMALL + 1)), None);
        assert_eq!(class(Layout::from_size_align(64, 32).unwrap()), None);
    }

    #[test]
    fn large_and_over_aligned_blocks_use_the_system() {
        let big = layout(1 << 16);
        let wide = Layout::from_size_align(64, 64).unwrap();
        let z = zeroed(big);
        assert!(bytes(z, 1 << 16).iter().all(|&b| b == 0));
        free(z, big);
        let w = alloc(wide);
        assert_eq!(w % 64, 0);
        free(w, wide);
    }

    /// The pool is process-wide and test threads donate to it when
    /// they exit, so everything that reads it runs in this one test,
    /// in order, from an emptied pool.
    #[test]
    fn blocks_cycle_through_lists_the_pool_and_threads() {
        HEAP.with(|heap| {
            (0..CLASSES).for_each(|c| donate(heap, c));
            donate_tail(heap);
        });
        *lock() = Pool {
            chains: [0; CLASSES],
            tails: 0,
        };
        POOL_MASK.store(0, Ordering::Relaxed);
        reuse_and_zeroing();
        realloc_moves();
        heavy_freeing_donates();
        exiting_threads_donate();
        stale_bits_and_failed_slabs();
    }

    fn reuse_and_zeroing() {
        let p = alloc(layout(24));
        assert_eq!(p % 16, 0);
        bytes(p, 24).fill(0xAB);
        free(p, layout(24));
        assert_eq!(alloc(layout(20)), p, "same class, last freed first");
        free(p, layout(20));
        let z = zeroed(layout(32));
        assert_eq!(z, p);
        assert!(bytes(z, 32).iter().all(|&b| b == 0));
        free(z, layout(32));
    }

    fn realloc_moves() {
        let p = alloc(layout(17));
        bytes(p, 17).fill(7);
        assert_eq!(resize(p, layout(17), 30), p, "same class");
        let q = resize(p, layout(30), 100);
        assert_ne!(q, p);
        let r = resize(q, layout(100), 5000);
        let s = resize(r, layout(5000), 9000);
        let t = resize(s, layout(9000), 10);
        assert!(bytes(t, 10).iter().all(|&b| b == 7));
        free(t, layout(10));
    }

    fn heavy_freeing_donates() {
        let n = DONATE_BYTES / 64;
        let blocks: Vec<usize> = (0..n).map(|_| alloc(layout(64))).collect();
        blocks.iter().for_each(|&p| free(p, layout(64)));
        assert_ne!(POOL_MASK.load(Ordering::Relaxed) & (1 << 3), 0);
        HEAP.with(|heap| assert_eq!(heap.free[3].get(), 0));
        // The dry list takes the whole donated chain back, in order.
        let again: Vec<usize> = (0..n).map(|_| alloc(layout(64))).collect();
        assert_eq!(POOL_MASK.load(Ordering::Relaxed) & (1 << 3), 0);
        assert_eq!(again, blocks.iter().rev().copied().collect::<Vec<_>>());
        again.iter().for_each(|&p| free(p, layout(64)));
        // Two pooled chains: adopting one leaves the other, and its bit.
        let (x, y) = (alloc(layout(64)), alloc(layout(64)));
        HEAP.with(|heap| {
            free(x, layout(64));
            donate(heap, 3);
            free(y, layout(64));
            donate(heap, 3);
        });
        assert_eq!(adopt_chain(3), y);
        assert_ne!(POOL_MASK.load(Ordering::Relaxed) & (1 << 3), 0);
        assert_eq!(adopt_chain(3), x);
        assert_eq!(POOL_MASK.load(Ordering::Relaxed) & (1 << 3), 0);
    }

    fn exiting_threads_donate() {
        let freed = std::thread::spawn(|| {
            let p = alloc(layout(180));
            free(p, layout(180));
            p
        })
        .join()
        .unwrap();
        let mask = POOL_MASK.load(Ordering::Relaxed);
        assert_ne!(mask & (1 << 9), 0, "class 192 list");
        assert_ne!(mask & TAILS_BIT, 0, "slab tail");
        assert_eq!(alloc(layout(192)), freed);
        free(freed, layout(192));
        // An exhausted span picks up the donated tail next (class 320:
        // an empty list here).
        HEAP.with(|heap| heap.end.set(heap.bump.get()));
        let tail = freed + 192;
        assert_eq!(alloc(layout(300)), tail);
        free(tail, layout(300));
        assert_eq!(POOL_MASK.load(Ordering::Relaxed) & TAILS_BIT, 0);
    }

    fn stale_bits_and_failed_slabs() {
        // Out of memory: nothing to zero or move into.
        let p = alloc(layout(40));
        // SAFETY: a null target, and a live block of 40 bytes.
        unsafe {
            assert!(super::zeroed(ptr::null_mut(), 16).is_null());
            assert!(moved(ptr::null_mut(), p as *mut u8, layout(40), 64).is_null());
        }
        free(p, layout(40));
        assert_eq!(adopt_chain(19), 0);
        assert_eq!(adopt_tail(16), None);
        // A donated tail too short for this block class stays pooled,
        // while a later larger tail can be removed from behind it.
        let small = system_slab(MIN_SLAB);
        let large = system_slab(MIN_SLAB);
        // SAFETY: both system slabs are live and 16-byte aligned; the
        // stored links describe 32- and 128-byte spans inside them.
        unsafe {
            set_word(small, 0, small + 32);
            set_word(small, 1, large);
            set_word(large, 0, large + 128);
            set_word(large, 1, 0);
        }
        lock().tails = small;
        POOL_MASK.store(TAILS_BIT, Ordering::Relaxed);
        assert_eq!(adopt_tail(64), Some((large, large + 128)));
        assert_eq!(lock().tails, small);
        assert_ne!(POOL_MASK.load(Ordering::Relaxed) & TAILS_BIT, 0);
        assert_eq!(adopt_tail(16), Some((small, small + 32)));
        assert_eq!(POOL_MASK.load(Ordering::Relaxed) & TAILS_BIT, 0);
        // A mask bit can outlive its chain (another thread adopted
        // it): the refill falls through to a new slab.
        POOL_MASK.store((1 << 19) | TAILS_BIT, Ordering::Relaxed);
        HEAP.with(|heap| {
            heap.end.set(heap.bump.get());
            assert_ne!(refill(heap, 19), 0);
            assert_eq!(POOL_MASK.load(Ordering::Relaxed), 0);
            // A failed slab is no block, and the span stays as it was.
            heap.end.set(heap.bump.get());
            let before = heap.bump.get();
            assert_eq!(bump(heap, 16, |_| 0), 0);
            assert_eq!((heap.bump.get(), heap.end.get()), (before, before));
        });
    }
}
