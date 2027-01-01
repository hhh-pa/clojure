// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! The `rt_n_undo_*` shims a native scalar loop calls (#271), through the real
//! C-ABI surface: each logged effect is undone by a rollback, newest first,
//! and a full log refuses its next effect instead of growing past the cap.

use std::mem::MaybeUninit;

use clj_value::{Transient, TransientKind, TransientVector, Value};
use cljrt::nabi::{
    rt_n_undo_assoc, rt_n_undo_assoc_slow, rt_n_undo_clear, rt_n_undo_conj, rt_n_undo_conj_slow,
    rt_n_undo_init, rt_n_undo_put, rt_n_undo_release, rt_n_undo_rollback,
};
use cljrt::undo::{LOG_WORDS, Log, MAX_UNDO};

/// A packed int transient vector with room to append (no growth needed).
fn ints(xs: &[i64]) -> Value {
    let mut buf = Vec::with_capacity(8);
    buf.extend_from_slice(xs);
    Value::Transient(Transient::new(TransientKind::Vector(
        TransientVector::from_ints(buf),
    )))
}

/// The packed ints of a transient vector.
fn read(v: &Value) -> Vec<i64> {
    let Value::Transient(t) = v else {
        panic!("a transient");
    };
    let guard = t.lock();
    let TransientKind::Vector(tv) = &*guard else {
        panic!("a vector");
    };
    (0..tv.len().expect("valid"))
        .filter_map(|i| tv.int_at(i))
        .collect()
}

/// A boxed append done by the loop's own call (the step that follows a
/// `*_slow` log entry), so the test can mirror it.
fn append(v: &Value, n: i64) {
    let Value::Transient(t) = v else {
        panic!("a transient");
    };
    let mut guard = t.lock();
    let TransientKind::Vector(tv) = &mut *guard else {
        panic!("a vector");
    };
    tv.conj_int(n).expect("append");
}

#[test]
fn the_slot_is_sized_for_a_log_and_initializes() {
    assert_eq!(LOG_WORDS * 8, std::mem::size_of::<Log>());
    let mut slot = MaybeUninit::<Log>::uninit();
    rt_n_undo_init(&mut slot);
}

#[test]
fn shims_log_each_effect_and_roll_them_back_newest_first() {
    let mut log: Log = Vec::new();
    let a = ints(&[1, 2]);
    let b = ints(&[5]);
    assert_eq!(rt_n_undo_assoc(&a, 0, 10, 0, &mut log), 1);
    assert_eq!(rt_n_undo_conj(&b, 6, 1, &mut log), 1);
    assert_eq!(rt_n_undo_assoc(&a, 2, 7, 0, &mut log), 1);
    assert_eq!(read(&a), vec![10, 2, 7]);
    assert_eq!(read(&b), vec![5, 6]);
    rt_n_undo_rollback(&mut log, &a, &b, &b);
    assert_eq!(read(&a), vec![1, 2]);
    assert_eq!(read(&b), vec![5]);
    assert!(log.is_empty());
    rt_n_undo_release(&mut log);
}

#[test]
fn slow_shims_log_the_append_a_boxed_call_makes() {
    let mut log: Log = Vec::new();
    let t = ints(&[1, 2]);
    assert_eq!(rt_n_undo_conj_slow(&t, 0, &mut log), 1);
    append(&t, 3);
    assert_eq!(rt_n_undo_assoc_slow(&t, 3, 0, &mut log), 1);
    append(&t, 4);
    // Not at the end any more, so the loop deoptimizes before the call.
    assert_eq!(rt_n_undo_assoc_slow(&t, 0, 0, &mut log), 0);
    assert_eq!(read(&t), vec![1, 2, 3, 4]);
    rt_n_undo_rollback(&mut log, &t, &t, &t);
    assert_eq!(read(&t), vec![1, 2]);
}

#[test]
fn a_raw_overwrite_logs_the_item_it_replaces() {
    let mut log: Log = Vec::new();
    assert_eq!(rt_n_undo_put(&mut log, 2, 4, 40), 1);
    assert_eq!(log.len(), 1);
    // The rollback applies the put to the transient named by key 2.
    let a = ints(&[0]);
    let b = ints(&[0]);
    let c = ints(&[0, 0, 0, 0, 7]);
    rt_n_undo_rollback(&mut log, &a, &b, &c);
    assert_eq!(read(&c), vec![0, 0, 0, 0, 40]);
}

#[test]
fn clear_forgets_the_entries_and_a_full_log_refuses() {
    let mut log: Log = Vec::new();
    let t = ints(&[1]);
    assert_eq!(rt_n_undo_conj(&t, 2, 0, &mut log), 1);
    rt_n_undo_clear(&mut log);
    assert!(log.is_empty());
    for i in 0..MAX_UNDO {
        assert_eq!(rt_n_undo_put(&mut log, 0, i, 0), 1);
    }
    assert_eq!(rt_n_undo_put(&mut log, 0, 0, 0), 0);
    assert_eq!(rt_n_undo_conj(&t, 3, 0, &mut log), 0);
    assert_eq!(rt_n_undo_conj_slow(&t, 0, &mut log), 0);
    assert_eq!(rt_n_undo_assoc(&t, 0, 9, 0, &mut log), 0);
    assert_eq!(rt_n_undo_assoc_slow(&t, 1, 0, &mut log), 0);
    // `clear` kept the conj's effect: only the refused effects changed nothing.
    assert_eq!(read(&t), vec![1, 2]);
    rt_n_undo_release(&mut log);
    assert_eq!(log.capacity(), 0);
}
