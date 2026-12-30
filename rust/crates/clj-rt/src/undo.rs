// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! The undo log of a native scalar loop (#271).
//!
//! A native loop that reads an index after an effect of the same iteration
//! can deoptimize partway through that iteration. The boxed restart replays
//! the iteration from its start, so the iteration's effects are undone first:
//! each logged effect records its inverse, and [`rollback`] applies the
//! inverses newest first.
//!
//! The log is a [`Log`] in the loop's stack slot. It lives here rather than in
//! `clj-bc`: the helper bitcode that LLVM links into a program may not
//! allocate or drop (it links without the Rust runtime), while this crate may.
//! The functions are safe Rust and unit-tested directly. The `rt_n_undo_*`
//! shims in `nabi` are their `extern "C"` entry points.

use std::mem::MaybeUninit;

use clj_value::{TransientKind, TransientVector, Value};

/// The most entries one iteration may log. A full log refuses its next
/// effect, so the loop deoptimizes first, as the VM's `MAX_UNDO` does. That
/// bounds the log's memory.
pub const MAX_UNDO: usize = 1024;

/// One logged effect's inverse on one mutated transient (plain data).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// The mutated transient: its rollback argument, 0, 1 or 2.
    key: u8,
    /// `true`: pop the item an append added. `false`: put `old` back at `idx`.
    pop: bool,
    idx: usize,
    old: i64,
}

impl Entry {
    /// The inverse of an append: pop the appended item.
    fn pop(key: u8) -> Self {
        Self {
            key,
            pop: true,
            idx: 0,
            old: 0,
        }
    }

    /// The inverse of an overwrite: put `old` back at `idx`.
    fn put(key: u8, idx: usize, old: i64) -> Self {
        Self {
            key,
            pop: false,
            idx,
            old,
        }
    }
}

/// A native scalar loop's undo log: a `Vec` in its stack slot.
pub type Log = Vec<Entry>;

/// The size of a [`Log`] in 64-bit words: the stack slot the loop reserves.
pub const LOG_WORDS: usize = std::mem::size_of::<Log>() / std::mem::size_of::<u64>();

/// Start an empty log in an uninitialized stack slot.
pub fn init(slot: &mut MaybeUninit<Log>) -> &mut Log {
    slot.write(Vec::new())
}

/// Forget the iteration's entries (their effects stand).
pub fn clear(log: &mut Log) {
    log.clear();
}

/// Free the log's entries (idempotent).
pub fn release(log: &mut Log) {
    *log = Vec::new();
}

/// Runs `f` on the transient vector inside `tval`, under its lock. `None` when
/// `tval` is not a transient vector.
fn with_vector<R>(tval: &Value, f: impl FnOnce(&mut TransientVector) -> Option<R>) -> Option<R> {
    let Value::Transient(t) = tval else {
        return None;
    };
    let mut guard = t.lock();
    match &mut *guard {
        TransientKind::Vector(tv) => f(tv),
        TransientKind::Map(_) | TransientKind::Set(_) => None,
    }
}

/// Whether the log can take one more entry.
fn has_room(log: &Log) -> bool {
    log.len() < MAX_UNDO
}

/// Log `inverse` when the effect it undoes happened (`Some`).
fn record(log: &mut Log, inverse: Option<Entry>) -> bool {
    match inverse {
        Some(entry) => {
            log.push(entry);
            true
        }
        None => false,
    }
}

/// Unboxed `conj!` of an int onto a transient vector, logging its inverse (an
/// append, popped on rollback). `false` changes nothing: the log is full, the
/// value is not a vector, or the vector must grow (the boxed `conj!` runs).
pub fn conj(tval: &Value, val: i64, key: u8, log: &mut Log) -> bool {
    has_room(log)
        && record(
            log,
            with_vector(tval, |tv| {
                tv.conj_int_no_grow(val).then_some(Entry::pop(key))
            }),
        )
}

/// Log the inverse of a boxed `conj!` that the loop runs next, which appends
/// one item to a packed int vector. `false` changes nothing: the log is full,
/// or the vector is not packed ints, so the loop deoptimizes before the call.
pub fn conj_slow(tval: &Value, key: u8, log: &mut Log) -> bool {
    has_room(log)
        && record(
            log,
            with_vector(tval, |tv| tv.is_int_packed().then_some(Entry::pop(key))),
        )
}

/// Unboxed `assoc!` of an int at `idx`, logging its inverse: the overwritten
/// item, or a pop when the write appends. `false` changes nothing: the log is
/// full, the index is out of range, or the write is refused.
pub fn assoc(tval: &Value, idx: i64, val: i64, key: u8, log: &mut Log) -> bool {
    let Ok(i) = i32::try_from(idx).and_then(usize::try_from) else {
        return false;
    };
    has_room(log)
        && record(
            log,
            with_vector(tval, |tv| {
                let old = tv.int_at(i);
                tv.assoc_int_in_bounds(i, val).then(|| match old {
                    Some(old) => Entry::put(key, i, old),
                    None => Entry::pop(key),
                })
            }),
        )
}

/// Log the inverse of a boxed `assoc!` that the loop runs next at the end of a
/// packed int vector (an append, which the inverse pops). `false` changes
/// nothing: the log is full, the index is not the end, or the vector is not
/// packed ints, so the loop deoptimizes before the call.
pub fn assoc_slow(tval: &Value, idx: i64, key: u8, log: &mut Log) -> bool {
    has_room(log)
        && record(
            log,
            with_vector(tval, |tv| {
                let at_end = matches!(tv.len(), Ok(n) if i64::try_from(n).ok() == Some(idx));
                (at_end && tv.is_int_packed()).then_some(Entry::pop(key))
            }),
        )
}

/// Log the item a raw-locked overwrite is about to replace (the loop writes the
/// new item itself). `false` changes nothing: the log is full.
pub fn put(log: &mut Log, key: u8, idx: usize, old: i64) -> bool {
    has_room(log) && record(log, Some(Entry::put(key, idx, old)))
}

/// Applies one inverse to its transient vector. Each one is exact, since every
/// newer effect was undone before it runs.
fn undo_one(tv: &mut TransientVector, e: Entry) -> bool {
    if e.pop {
        tv.pop_scalar_opt()
    } else {
        tv.assoc_int_in_bounds(e.idx, e.old)
    }
}

/// Undo the logged effects newest first, then free the log. `a`, `b` and `c`
/// are the mutated transients, by key: an entry's key names its transient.
pub fn rollback(log: &mut Log, a: &Value, b: &Value, c: &Value) {
    let mut entries = std::mem::take(log);
    while let Some(e) = entries.pop() {
        let tval = match e.key {
            0 => a,
            1 => b,
            _ => c,
        };
        let _ = with_vector(tval, |tv| Some(undo_one(tv, e)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clj_value::{Transient, TransientMap};

    /// A packed int vector with room to append, so an append needs no growth.
    fn ints(xs: &[i64]) -> Value {
        let mut buf = Vec::with_capacity(8);
        buf.extend_from_slice(xs);
        Value::Transient(Transient::new(TransientKind::Vector(
            TransientVector::from_ints(buf),
        )))
    }

    /// The packed ints of a transient vector (`None` when not a vector).
    fn read(v: &Value) -> Option<Vec<i64>> {
        with_vector(v, |tv| {
            let n = tv.len().ok()?;
            Some((0..n).filter_map(|i| tv.int_at(i)).collect())
        })
    }

    #[test]
    fn the_slot_starts_empty_and_clears_and_releases() {
        let mut slot = MaybeUninit::<Log>::uninit();
        let log = init(&mut slot);
        assert!(log.is_empty());
        log.push(Entry::pop(0));
        clear(log);
        assert!(log.is_empty());
        log.push(Entry::pop(0));
        release(log);
        assert_eq!(log.capacity(), 0);
    }

    #[test]
    fn conj_logs_an_append_that_rollback_pops() {
        let t = ints(&[1, 2]);
        let mut log = Log::new();
        assert!(conj(&t, 3, 0, &mut log));
        assert_eq!(read(&t), Some(vec![1, 2, 3]));
        rollback(&mut log, &t, &t, &t);
        assert_eq!(read(&t), Some(vec![1, 2]));
        assert!(log.is_empty());
    }

    #[test]
    fn assoc_logs_an_overwrite_and_an_append() {
        let t = ints(&[1, 2]);
        let mut log = Log::new();
        assert!(assoc(&t, 1, 9, 0, &mut log));
        assert!(assoc(&t, 2, 7, 0, &mut log));
        assert_eq!(read(&t), Some(vec![1, 9, 7]));
        rollback(&mut log, &t, &t, &t);
        assert_eq!(read(&t), Some(vec![1, 2]));
    }

    #[test]
    fn rollback_undoes_newest_first_across_transients() {
        let a = ints(&[1, 2]);
        let b = ints(&[5]);
        let c = ints(&[7]);
        let mut log = Log::new();
        assert!(assoc(&a, 0, 10, 0, &mut log));
        assert!(conj(&b, 6, 1, &mut log));
        assert!(assoc(&a, 0, 20, 0, &mut log));
        assert!(conj(&c, 8, 2, &mut log));
        rollback(&mut log, &a, &b, &c);
        assert_eq!(read(&a), Some(vec![1, 2]));
        assert_eq!(read(&b), Some(vec![5]));
        assert_eq!(read(&c), Some(vec![7]));
    }

    #[test]
    fn slow_inverses_log_only_the_append_a_boxed_call_makes() {
        let t = ints(&[1, 2]);
        let mut log = Log::new();
        assert!(conj_slow(&t, 0, &mut log));
        // The boxed `conj!` runs after the log entry: it appends.
        assert!(with_vector(&t, |tv| tv.conj_int(5).ok()).is_some());
        assert!(assoc_slow(&t, 3, 0, &mut log));
        assert!(with_vector(&t, |tv| tv.assoc_int(3, 6).ok()).is_some());
        assert!(!assoc_slow(&t, 0, 0, &mut log));
        assert_eq!(log.len(), 2);
        rollback(&mut log, &t, &t, &t);
        assert_eq!(read(&t), Some(vec![1, 2]));
    }

    #[test]
    fn put_logs_the_item_a_raw_overwrite_replaces() {
        let mut log = Log::new();
        assert!(put(&mut log, 1, 2, 42));
        assert_eq!(log, vec![Entry::put(1, 2, 42)]);
    }

    #[test]
    fn effects_refuse_without_changing_anything() {
        let nil = Value::Nil;
        let map = Value::Transient(Transient::new(TransientKind::Map(TransientMap::new())));
        let doubles = Value::Transient(Transient::new(TransientKind::Vector(
            TransientVector::from_doubles(vec![1.5]),
        )));
        let mut log = Log::new();
        assert!(!conj(&nil, 1, 0, &mut log));
        assert!(!conj(&map, 1, 0, &mut log));
        assert!(!conj(&doubles, 1, 0, &mut log));
        assert!(!assoc(&nil, 0, 1, 0, &mut log));
        assert!(!assoc(&doubles, 0, 1, 0, &mut log));
        assert!(!conj_slow(&nil, 0, &mut log));
        assert!(!conj_slow(&doubles, 0, &mut log));
        assert!(!assoc_slow(&nil, 1, 0, &mut log));
        assert!(!assoc_slow(&doubles, 1, 0, &mut log));
        assert!(log.is_empty());
        assert_eq!(read(&doubles), Some(vec![]));
        assert_eq!(read(&nil), None);
    }

    #[test]
    fn assoc_refuses_an_index_outside_the_vector() {
        let t = ints(&[1, 2]);
        let mut log = Log::new();
        assert!(!assoc(&t, 3, 9, 0, &mut log));
        assert!(!assoc(&t, -1, 9, 0, &mut log));
        assert!(!assoc(&t, i64::MAX, 9, 0, &mut log));
        assert!(!assoc_slow(&t, 1, 0, &mut log));
        assert!(log.is_empty());
        assert_eq!(read(&t), Some(vec![1, 2]));
    }

    #[test]
    fn a_full_log_refuses_before_the_effect() {
        let t = ints(&[1]);
        let mut log = vec![Entry::pop(0); MAX_UNDO];
        assert!(!conj(&t, 2, 0, &mut log));
        assert!(!conj_slow(&t, 0, &mut log));
        assert!(!assoc(&t, 0, 9, 0, &mut log));
        assert!(!assoc_slow(&t, 1, 0, &mut log));
        assert!(!put(&mut log, 0, 0, 1));
        assert_eq!(read(&t), Some(vec![1]));
        assert_eq!(log.len(), MAX_UNDO);
    }
}
