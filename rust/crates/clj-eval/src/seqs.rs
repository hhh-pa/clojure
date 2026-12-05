// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! S5D seq + higher-order natives: lazy transformers over
//! [`crate::lazy`] thunks, eager consumers, and the fn-returning
//! combinators (built as [`NativeFn`] closures).
//!
//! Transducer (`xform`) arities live in [`crate::xform`] (T1200):
//! single-argument `map`/`filter`/etc. return transducer fns.

use std::cmp::Ordering;
use std::sync::Arc;

use clj_value::{List, ThrowClass, Value, Vector, new_map};
use smallvec::SmallVec;

use crate::core::{as_reduced, cce_err, check_ifn, jvm_compare, repeat_count, take_count};
use crate::error::{NativeError, jvm_class_of};
use crate::eval::Evaluator;
use crate::ext::{
    DisplayName, FastArith, NativeFn, NativeImpl, NativeTarget, OwnedArgs, OwnedNativeImpl,
    OwnedTarget,
};
use crate::lazy::{
    StepUnit, as_subvector, collect_all, collect_packed, concat_thunk, cycle_thunk, dedupe_thunk,
    distinct_thunk, drop_value, drop_while_thunk, empty_list_value, filter_thunk, interleave_thunk,
    interpose_thunk, iterate_thunk, keep_indexed_thunk, keep_thunk, keys_thunk, map_indexed_thunk,
    map_thunk, mapcat_thunk, next_value, nthrest_value, partition_all_thunk, partition_by_thunk,
    partition_thunk, range1, range2, range3, realized_value, reductions_thunk, repeat_thunk,
    repeatedly_thunk, seq_value, step_unit, take_nth_thunk, take_thunk, take_walk_coll,
    take_while_thunk,
};
use crate::ns::{NativeFnPtr, check_arity, deref_core, signal_to_native};
use crate::vars::check_min_arity;

/// Call a user fn with the `IFn` check first (bad callees fail
/// with the JVM `checkcast` text, matching what the JVM's call
/// sites raise).
pub(crate) fn call_checked(
    eval: &mut Evaluator,
    f: &Value,
    args: &[Value],
) -> Result<Value, NativeError> {
    check_ifn(eval, f).map_err(signal_to_native)?;
    eval.call(f, args).map_err(signal_to_native)
}

/// [`call_checked`] with an owned arg buffer: accumulator step
/// calls (`reduce`, transducers) move the accumulator through,
/// so a uniquely-owned acc stays unique into an owned native
/// (`conj`) instead of pinning shared behind the borrow (#227).
/// Anything else borrows the buffer, exactly as before.
pub(crate) fn call_checked_owned(
    eval: &mut Evaluator,
    f: &Value,
    args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_ifn(eval, f).map_err(signal_to_native)?;
    eval.call_owned(f, args).map_err(signal_to_native)
}

/// A fresh [`NativeFn`] value capturing its environment with an owned-args entry.
fn native_fn_owned(
    eval: &mut Evaluator,
    display: &str,
    func: impl Fn(&mut Evaluator, OwnedArgs) -> Result<Value, NativeError> + Send + Sync + 'static,
) -> Value {
    let owned: Arc<OwnedNativeImpl> = Arc::new(func);
    let borrow_ref = Arc::clone(&owned);
    Value::Extension(Arc::new(NativeFn {
        id: eval.next_id(),
        display: DisplayName::shared(display),
        func: NativeTarget::Dyn(Arc::new(move |eval: &mut Evaluator, args: &[Value]| {
            borrow_ref(eval, args.iter().cloned().collect())
        }) as Arc<NativeImpl>),
        owned: Some(OwnedTarget::Dyn(owned)),
        meta: None,
        fast: FastArith::None,
        compiled: None,
    }))
}

/// A fresh [`NativeFn`] value capturing its environment.
fn native_fn(
    eval: &mut Evaluator,
    display: &str,
    func: impl Fn(&mut Evaluator, &[Value]) -> Result<Value, NativeError> + Send + Sync + 'static,
) -> Value {
    Value::Extension(Arc::new(NativeFn {
        id: eval.next_id(),
        display: DisplayName::shared(display),
        func: NativeTarget::Dyn(Arc::new(func) as Arc<NativeImpl>),
        owned: None,
        meta: None,
        fast: FastArith::None,
        compiled: None,
    }))
}

/// Head-by-head seq walking (short-circuitable; errors map to
/// native errors at each step).
pub(crate) enum Walk {
    Continue,
    Stop,
}

pub(crate) fn walk_seq(
    eval: &mut Evaluator,
    coll: Value,
    mut visit: impl FnMut(&mut Evaluator, &Value) -> Result<Walk, NativeError>,
) -> Result<(), NativeError> {
    if let Some(done) = walk_direct(eval, &coll, &mut visit) {
        return done;
    }
    if let Some(done) = walk_sole_map(eval, &coll, &mut visit) {
        return done;
    }
    let seq = seq_value(eval, &coll).map_err(signal_to_native)?;
    // The walk holds `seq`, never `coll`: owned callers nilled the
    // arg slot (`take_walk_coll`), so dropping the head here frees
    // memoized chunks as the walk advances (borrow callers pass a
    // cheap clone, retaining as before).
    drop(coll);
    walk_seq_steps(eval, seq, visit)
}

/// Visit the items of each realized unit before advancing. This also
/// accepts the original input of `map`, which steps it directly.
pub(crate) fn walk_seq_steps(
    eval: &mut Evaluator,
    mut seq: Value,
    mut visit: impl FnMut(&mut Evaluator, &Value) -> Result<Walk, NativeError>,
) -> Result<(), NativeError> {
    // Step-wise, not `first`/`next` per head: a chunked step hands
    // over its whole chunk (a range rebuilt its 32-item chunk for
    // every `first`). Forcing order is unchanged: each step forces
    // exactly what `first` on that seq would, after the previous
    // head's visit.
    loop {
        match step_unit(eval, &seq).map_err(signal_to_native)? {
            StepUnit::Empty => return Ok(()),
            StepUnit::One { head, tail } => {
                if matches!(visit(eval, &head)?, Walk::Stop) {
                    return Ok(());
                }
                seq = tail;
            }
            StepUnit::Chunk { items, tail } => {
                for head in items.iter() {
                    if matches!(visit(eval, head)?, Walk::Stop) {
                        return Ok(());
                    }
                }
                seq = tail;
            }
        }
    }
}

/// Walk a sole unforced `map` seq without its lazy cells (#271, see
/// [`crate::lazy::walk_sole_map`]; `None`: walk the seq).
fn walk_sole_map(
    eval: &mut Evaluator,
    coll: &Value,
    visit: &mut impl FnMut(&mut Evaluator, &Value) -> Result<Walk, NativeError>,
) -> Option<Result<(), NativeError>> {
    let mut failed = None;
    let mut sole = |eval: &mut Evaluator, head: Value| match visit(eval, &head) {
        Ok(walk) => Ok(matches!(walk, Walk::Continue)),
        Err(e) => {
            failed = Some(e);
            Ok(false)
        }
    };
    let done = crate::lazy::walk_sole_map(eval, coll, &mut sole)?;
    Some(
        done.map_err(signal_to_native)
            .and(failed.map_or(Ok(()), Err)),
    )
}

/// Walk a vector, a finite repeat, or a counted `long` range in
/// place (#226): no chunk seq copies the items 32 at a time — the
/// order and items are the seq's (`None`: walk the seq).
fn walk_direct(
    eval: &mut Evaluator,
    coll: &Value,
    visit: &mut impl FnMut(&mut Evaluator, &Value) -> Result<Walk, NativeError>,
) -> Option<Result<(), NativeError>> {
    let mut each = |items: &mut dyn Iterator<Item = Value>| {
        for head in items {
            if matches!(visit(eval, &head)?, Walk::Stop) {
                break;
            }
        }
        Ok(())
    };
    if let Value::Vector(v) = coll {
        return Some(each(&mut v.iter()));
    }
    if let Some(sp) = crate::lazy::as_splitvec(coll) {
        return Some(each(&mut sp.iter()));
    }
    if let Some(sv) = crate::lazy::as_subvector(coll) {
        return Some(each(&mut sv.vec().iter_from(sv.start()).take(sv.len())));
    }
    if let Value::Str(s) = coll {
        return Some(each(&mut s.chars().map(Value::Char)));
    }
    if let Value::Array(a) = coll {
        return Some(each(&mut a.snapshot().into_iter()));
    }
    if let Some((x, n)) = finite_repeat(coll) {
        return Some(each(&mut (0..n).map(|_| x.clone())));
    }
    let (cur, step, n) = long_range(coll)?;
    Some(each(&mut (0..n).map(|k| Value::Int(cur + k * step))))
}

/// A finite `repeat`'s item and count.
fn finite_repeat(coll: &Value) -> Option<(Value, i64)> {
    let Value::Extension(e) = coll else {
        return None;
    };
    let r = e.as_any().downcast_ref::<clj_value::RepeatValue>()?;
    Some((r.x().clone(), r.n()?.max(0)))
}

/// A counted `long` range's start, step, and count (items stay in
/// `i64`: the range's own bound checked its last item).
pub(crate) fn long_range(coll: &Value) -> Option<(i64, i64, i64)> {
    let Value::Extension(e) = coll else {
        return None;
    };
    let r = e.as_any().downcast_ref::<clj_value::RangeValue>()?;
    match (r.cur(), r.step(), r.count().filter(|_| r.is_long())) {
        (clj_value::RangeNum::Int(cur), clj_value::RangeNum::Int(step), Some(n)) => {
            Some((cur, step, n.max(0)))
        }
        _ => None,
    }
}

/// Force one step plus `n` heads (mirrors `dorun`'s walk: the
/// initial `seq` always realizes one step, then `n` `next`s).
fn force_n(eval: &mut Evaluator, coll: Value, n: i64) -> Result<(), NativeError> {
    let mut seq = seq_value(eval, &coll).map_err(signal_to_native)?;
    // Owned callers nilled the arg slot: dropping the head here
    // frees memoized chunks as the walk advances (#221).
    drop(coll);
    for _ in 0..n.max(0) {
        if matches!(seq, Value::Nil) {
            return Ok(());
        }
        seq = next_value(eval, &seq).map_err(signal_to_native)?;
    }
    Ok(())
}

fn native_map(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    if args.len() == 1 {
        return Ok(crate::xform::map_xf(eval, args[0].clone()));
    }
    check_min_arity("clojure.core/map", args, 2)?;
    Ok(map_thunk(args[0].clone(), args[1..].to_vec()))
}

fn native_filter(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/filter", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::filter_xf(
            eval,
            "clojure.core/filter$fn",
            args[0].clone(),
            false,
        ));
    }
    Ok(filter_thunk(args[0].clone(), args[1].clone(), false))
}

fn native_remove(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/remove", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::filter_xf(
            eval,
            "clojure.core/remove$fn",
            args[0].clone(),
            true,
        ));
    }
    Ok(filter_thunk(args[0].clone(), args[1].clone(), true))
}

fn native_take(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/take", args, &[1, 2])?;
    if args.len() == 1 {
        return crate::xform::take_xf(eval, args[0].clone());
    }
    Ok(take_thunk(args[0].clone(), args[1].clone()))
}

fn native_drop(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/drop", args, &[1, 2])?;
    if args.len() == 1 {
        return crate::xform::drop_xf(eval, args[0].clone());
    }
    drop_value(eval, &args[0], args[1].clone()).map_err(signal_to_native)
}

fn native_nthrest(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/nthrest", args, &[2])?;
    nthrest_value(eval, args[0].clone(), &args[1]).map_err(signal_to_native)
}

fn native_take_while(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/take-while", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::take_while_xf(eval, args[0].clone()));
    }
    Ok(take_while_thunk(args[0].clone(), args[1].clone()))
}

fn native_drop_while(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/drop-while", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::drop_while_xf(eval, args[0].clone()));
    }
    Ok(drop_while_thunk(args[0].clone(), args[1].clone()))
}

fn native_concat(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    Ok(concat_thunk(args))
}

fn native_cycle(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/cycle", args, &[1])?;
    cycle_thunk(eval, args[0].clone()).map_err(signal_to_native)
}

fn native_interleave(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    if args.is_empty() {
        return Ok(empty_list_value());
    }
    Ok(interleave_thunk(args.to_vec()))
}

fn native_interpose(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/interpose", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::interpose_xf(eval, args[0].clone()));
    }
    Ok(interpose_thunk(args[0].clone(), args[1].clone()))
}

fn native_repeat(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/repeat", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(repeat_thunk(args[0].clone(), None));
    }
    let n = repeat_count(&args[0])?;
    Ok(repeat_thunk(args[1].clone(), Some(n)))
}

fn native_repeatedly(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/repeatedly", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(repeatedly_thunk(args[0].clone()));
    }
    // `(take n (repeatedly f))`: the count stays lazy (validating
    // per force through `take`, ceil rule included).
    Ok(take_thunk(
        args[0].clone(),
        repeatedly_thunk(args[1].clone()),
    ))
}

fn native_iterate(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/iterate", args, &[2])?;
    // Like `Iterate.create`'s `IFn` cast: nil passes (failing on
    // first advance instead), non-callables fail now.
    if !matches!(&args[0], Value::Nil) {
        check_ifn(eval, &args[0]).map_err(signal_to_native)?;
    }
    Ok(iterate_thunk(args[0].clone(), args[1].clone()))
}

fn native_range(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    match args.len() {
        // `(iterate inc' 0)` (class `Iterate`, not a range).
        0 => Ok(iterate_thunk(deref_core(eval, "inc'"), Value::Int(0))),
        1 => range1(args[0].clone()),
        2 => range2(args[0].clone(), args[1].clone()),
        3 => range3(args[0].clone(), args[1].clone(), args[2].clone()),
        _ => Err(NativeError::arity("clojure.core/range", args.len())),
    }
}

fn native_mapcat(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    if args.len() == 1 {
        return Ok(crate::xform::mapcat_xf(eval, args[0].clone()));
    }
    check_min_arity("clojure.core/mapcat", args, 2)?;
    Ok(mapcat_thunk(args[0].clone(), args[1..].to_vec()))
}

fn native_keep(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/keep", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::keep_xf(
            eval,
            "clojure.core/keep$fn",
            args[0].clone(),
            false,
        ));
    }
    Ok(keep_thunk(args[0].clone(), args[1].clone()))
}

fn native_keep_indexed(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/keep-indexed", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::keep_xf(
            eval,
            "clojure.core/keep-indexed$fn",
            args[0].clone(),
            true,
        ));
    }
    Ok(keep_indexed_thunk(args[0].clone(), args[1].clone()))
}

fn native_map_indexed(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/map-indexed", args, &[1, 2])?;
    if args.len() == 1 {
        return Ok(crate::xform::map_indexed_xf(eval, args[0].clone()));
    }
    Ok(map_indexed_thunk(args[0].clone(), args[1].clone()))
}

fn native_distinct(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/distinct", args, &[0, 1])?;
    if args.is_empty() {
        return Ok(crate::xform::distinct_xf(eval));
    }
    Ok(distinct_thunk(args[0].clone()))
}

fn native_dedupe(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/dedupe", args, &[0, 1])?;
    if args.is_empty() {
        return Ok(crate::xform::dedupe_xf(eval));
    }
    Ok(dedupe_thunk(args[0].clone()))
}

fn native_partition(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/partition", args, &[2, 3, 4])?;
    let (n, step, pad, coll) = match args.len() {
        2 => (args[0].clone(), args[0].clone(), None, args[1].clone()),
        3 => (args[0].clone(), args[1].clone(), None, args[2].clone()),
        _ => (
            args[0].clone(),
            args[1].clone(),
            Some(args[2].clone()),
            args[3].clone(),
        ),
    };
    Ok(partition_thunk(n, step, pad, coll))
}

fn native_partition_all(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/partition-all", args, &[2, 3])?;
    let (n, step, coll) = match args.len() {
        2 => (args[0].clone(), args[0].clone(), args[1].clone()),
        _ => (args[0].clone(), args[1].clone(), args[2].clone()),
    };
    Ok(partition_all_thunk(n, step, coll))
}

fn native_partition_by(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/partition-by", args, &[2])?;
    Ok(partition_by_thunk(args[0].clone(), args[1].clone()))
}

fn native_take_nth(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/take-nth", args, &[1, 2])?;
    if args.len() == 1 {
        return crate::xform::take_nth_xf(eval, args[0].clone());
    }
    Ok(take_nth_thunk(args[0].clone(), args[1].clone()))
}

fn native_reductions(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/reductions", args, &[2, 3])?;
    if args.len() == 2 {
        return Ok(reductions_thunk(args[0].clone(), None, args[1].clone()));
    }
    if let Some(inner) = as_reduced(&args[1]) {
        return Ok(Value::List(List::from_vec(vec![inner.clone()])));
    }
    Ok(reductions_thunk(
        args[0].clone(),
        Some(args[1].clone()),
        args[2].clone(),
    ))
}

fn native_split_at(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/split-at", args, &[2])?;
    let dropped = drop_value(eval, &args[0], args[1].clone()).map_err(signal_to_native)?;
    Ok(Value::Vector(Vector::from_vec(vec![
        take_thunk(args[0].clone(), args[1].clone()),
        dropped,
    ])))
}

fn native_split_with(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/split-with", args, &[2])?;
    Ok(Value::Vector(Vector::from_vec(vec![
        take_while_thunk(args[0].clone(), args[1].clone()),
        drop_while_thunk(args[0].clone(), args[1].clone()),
    ])))
}

fn native_reduce(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim: correct, retaining (the head stays
    // in the caller's buffer). Owned callers run `owned` directly.
    native_reduce_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_reduce_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/reduce", &args, &[2, 3])?;
    let f = args[0].clone();
    if let Some(done) = reduce_early(eval, &f, &args) {
        return done;
    }
    // The init moves out (nothing reads `args[1]` again): a kept
    // copy would pin every subtree the first step leaves untouched,
    // so later steps would path-copy instead of updating in place.
    let (mut acc, has_acc) = if args.len() == 3 {
        (std::mem::replace(&mut args[1], Value::Nil), true)
    } else {
        (Value::Nil, false)
    };
    let coll_idx = if args.len() == 3 { 2 } else { 1 };
    let coll = take_walk_coll(&mut args, coll_idx);
    let mut first = true;
    let mut empty = true;
    // The step fn resolves once (#226): a VM fn takes each step's
    // args straight into registers, a native runs its entry.
    let prepared = crate::vm::Prepared::of(&f, 2);
    walk_seq(eval, coll, |eval, head| {
        empty = false;
        if !has_acc && first {
            first = false;
            acc = head.clone();
            return Ok(Walk::Continue);
        }
        first = false;
        // Owned step call (#227): the accumulator moves through
        // (no clone, no borrow pin), so a uniquely-owned acc
        // mutates in place inside an owned `conj` instead of
        // path-copying per step.
        let acc_taken = std::mem::replace(&mut acc, Value::Nil);
        acc = reduce_step(eval, &f, prepared.as_ref(), acc_taken, head)?;
        if let Some(inner) = as_reduced(&acc) {
            acc = inner.clone();
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })?;
    if empty && !has_acc {
        return call_checked(eval, &f, &[]);
    }
    Ok(acc)
}

fn try_reduce_long_range(
    eval: &mut Evaluator,
    f: &Value,
    acc: &Value,
    coll: &Value,
) -> Option<Value> {
    let hooks = eval.lazy_hooks?;
    let (start, step, count) = long_range(coll)?;
    let n = usize::try_from(count).ok()?;
    if n < 8 {
        return None;
    }
    (hooks.vm_reduce_range)(eval, f, acc, start, step, n)
}

/// The `reduce` shapes answered before the general walk: an eduction
/// (`IReduce`-less, completing in 3-arg) and a numeric `(reduce + …)`
/// over a vector (`None`: walk).
fn reduce_early(
    eval: &mut Evaluator,
    f: &Value,
    args: &[Value],
) -> Option<Result<Value, NativeError>> {
    // Eductions reduce without `IReduce` (2-arg takes the JVM cast)
    // and complete through `(completing f)` in 3-arg (oracle
    // `eduction-reduce*`, `core.clj` source).
    let coll = if args.len() == 2 { &args[1] } else { &args[2] };
    if let Some((xform, ecoll)) = crate::xform::Eduction::parts(coll) {
        if args.len() == 2 {
            return Some(Err(NativeError::cast(
                &jvm_class_of(coll),
                "clojure.lang.IReduce",
            )));
        }
        let completing = crate::xform::completing_fn(eval, f.clone(), None);
        return Some(crate::xform::transduce_into(
            eval,
            &xform.clone(),
            &completing,
            args[1].clone(),
            ecoll.clone(),
        ));
    }
    let init = (args.len() == 3).then(|| &args[1]);
    let scalar = init.and_then(|acc| try_reduce_long_range(eval, f, acc, coll));
    scalar.or_else(|| reduce_add_vector(f, init, coll)).map(Ok)
}

/// A long or double operand of [`reduce_add_vector`].
#[derive(Clone, Copy)]
enum AddNum {
    Int(i64),
    Double(f64),
}

impl AddNum {
    fn of(v: &Value) -> Option<Self> {
        match *v {
            Value::Int(n) => Some(Self::Int(n)),
            Value::Double(d) => Some(Self::Double(d)),
            _ => None,
        }
    }

    /// Two-arg `+` on longs and doubles (`None` on long overflow,
    /// which the native reports: `+` throws, `+'` promotes).
    fn add(self, other: Self) -> Option<Self> {
        Some(match (self, other) {
            (Self::Int(a), Self::Int(b)) => Self::Int(a.checked_add(b)?),
            (Self::Int(a), Self::Double(b)) => Self::Double(a as f64 + b),
            (Self::Double(a), Self::Int(b)) => Self::Double(a + b as f64),
            (Self::Double(a), Self::Double(b)) => Self::Double(a + b),
        })
    }

    fn value(self) -> Value {
        match self {
            Self::Int(n) => Value::Int(n),
            Self::Double(d) => Value::Double(d),
        }
    }
}

/// `(reduce + [init] v)` over a vector of longs and doubles (#271): a
/// left fold in the general path's order (so doubles round alike)
/// without a boxed step call per item. `None` hands anything else to
/// the general walk unchanged: a step fn other than the genuine `+`
/// (or `+'`), another collection, an empty vector without an init,
/// any non-long/double operand, or a long overflow (`+` is pure, so
/// restarting there repeats only arithmetic).
fn reduce_add_vector(f: &Value, init: Option<&Value>, coll: &Value) -> Option<Value> {
    if crate::ext::as_native(f)?.fast != crate::ext::FastArith::Add {
        return None;
    }
    let Value::Vector(v) = coll else {
        return crate::lazy::sum_mapped_products(coll, init);
    };
    let mut items = v.iter();
    let first = match init {
        Some(acc) => acc.clone(),
        None => items.next()?,
    };
    let mut acc = AddNum::of(&first)?;
    if let Some(ints) = v.as_flat_ints() {
        let skip = usize::from(init.is_none());
        for &n in &ints[skip..] {
            acc = acc.add(AddNum::Int(n))?;
        }
        return Some(acc.value());
    }
    for item in items {
        acc = acc.add(AddNum::of(&item)?)?;
    }
    Some(acc.value())
}

/// One `reduce` step over the moved accumulator: through the
/// prepared callee, else the checked general call.
pub(crate) fn reduce_step(
    eval: &mut Evaluator,
    f: &Value,
    prepared: Option<&crate::vm::Prepared<'_>>,
    acc: Value,
    head: &Value,
) -> Result<Value, NativeError> {
    match prepared {
        Some(p) => p.call2(eval, acc, head.clone()).map_err(signal_to_native),
        None => {
            let mut step_args = SmallVec::new();
            step_args.push(acc);
            step_args.push(head.clone());
            call_checked_owned(eval, f, step_args)
        }
    }
}

pub(crate) fn reduce_reversed_vector(
    eval: &mut Evaluator,
    f: &Value,
    mut acc: Value,
    coll: &Vector,
) -> Result<Value, NativeError> {
    if coll.is_empty() {
        return Ok(acc);
    }
    let scalar = coll
        .as_flat_doubles()
        .and_then(|items| crate::vm::reduce_reversed_doubles(eval, f, &acc, items));
    if let Some(result) = scalar {
        return Ok(result);
    }
    let prepared = crate::vm::Prepared::of(f, 2);
    for index in (0..coll.len()).rev() {
        let head = coll.get(index).expect("item index is in range");
        acc = reduce_step(eval, f, prepared.as_ref(), acc, &head)?;
        if let Some(result) = as_reduced(&acc) {
            return Ok(result.clone());
        }
    }
    Ok(acc)
}

fn reduce_kv_step(
    eval: &mut Evaluator,
    f: &Value,
    acc: &mut Value,
    k: Value,
    v: Value,
) -> Result<bool, NativeError> {
    let mut step_args = SmallVec::new();
    step_args.push(std::mem::replace(acc, Value::Nil));
    step_args.push(k);
    step_args.push(v);
    // `core.clj`'s `(f acc k v)` is a plain invoke: a non-fn `f` raises
    // the interpreter's own invoke error, never the `IFn` pre-check's.
    let next = eval.call_owned(f, step_args).map_err(signal_to_native)?;
    if let Some(inner) = as_reduced(&next) {
        *acc = inner.clone();
        return Ok(true);
    }
    *acc = next;
    Ok(false)
}

fn native_reduce_kv(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    native_reduce_kv_owned(eval, args.iter().cloned().collect())
}

fn reduce_kv_vector(
    eval: &mut Evaluator,
    f: &Value,
    acc: &mut Value,
    v: &Vector,
) -> Result<(), NativeError> {
    for (i, elem) in v.iter().enumerate() {
        if reduce_kv_step(eval, f, acc, Value::Int(i as i64), elem)? {
            break;
        }
    }
    Ok(())
}

/// `core.clj`'s index loop for every other `vector?` (subvecs and
/// `vector-of` vectors): `(f acc i (nth coll i))` for `i` below `(count coll)`.
fn reduce_kv_indexed(
    eval: &mut Evaluator,
    f: &Value,
    acc: &mut Value,
    coll: &Value,
) -> Result<(), NativeError> {
    let n = crate::coll::count_of(eval, coll)?;
    for i in 0..n {
        let elem = crate::coll::native_nth(eval, &[coll.clone(), Value::Int(i)])?;
        if reduce_kv_step(eval, f, acc, Value::Int(i), elem)? {
            break;
        }
    }
    Ok(())
}

/// `core.clj`'s `:else` arm: `(reduce (fn [acc e] (f acc (key e) (val e)))
/// init coll)` over the coll's seq (records, entries, lists, sorted maps,
/// and non-colls alike — each head must be a real map entry).
fn reduce_kv_seq(
    eval: &mut Evaluator,
    f: &Value,
    acc: &mut Value,
    coll: Value,
) -> Result<(), NativeError> {
    walk_seq(eval, coll, |eval, head| {
        let k = crate::coll::entry_key(head)?;
        let v = crate::coll::entry_val(head)?;
        if reduce_kv_step(eval, f, acc, k, v)? {
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })
}

pub(crate) fn native_reduce_kv_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/reduce-kv", &args, &[3])?;
    let f = args[0].clone();
    let mut acc = std::mem::replace(&mut args[1], Value::Nil);
    let coll = take_walk_coll(&mut args, 2);
    match &coll {
        Value::Nil => Ok(acc),
        Value::Vector(v) => {
            reduce_kv_vector(eval, &f, &mut acc, v)?;
            Ok(acc)
        }
        Value::Map(m) => {
            for (k, v) in m.iter() {
                if reduce_kv_step(eval, &f, &mut acc, k.clone(), v.clone())? {
                    break;
                }
            }
            Ok(acc)
        }
        c if crate::core::is_vector(c) && !matches!(c, Value::MapEntry { .. }) => {
            reduce_kv_indexed(eval, &f, &mut acc, c)?;
            Ok(acc)
        }
        _ => {
            reduce_kv_seq(eval, &f, &mut acc, coll)?;
            Ok(acc)
        }
    }
}

fn native_run_bang(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    native_run_bang_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_run_bang_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/run!", &args, &[2])?;
    let f = args[0].clone();
    let coll = take_walk_coll(&mut args, 1);
    let prepared = crate::vm::Prepared::of(&f, 1);
    walk_seq(eval, coll, |eval, head| {
        let res = match prepared.as_ref() {
            Some(p) => p.call1(eval, head.clone()).map_err(signal_to_native)?,
            // `#(proc %2)` invokes `proc` directly (see `reduce_kv_step`).
            None => eval
                .call(&f, std::slice::from_ref(head))
                .map_err(signal_to_native)?,
        };
        if as_reduced(&res).is_some() {
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })?;
    Ok(Value::Nil)
}

fn native_take_last(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_take_last_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_take_last_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/take-last", &args, &[2])?;
    // Exactly the `loop`: `(seq (drop n coll))` validates `n`
    // eagerly, then both sides walk `next` in lockstep (which keeps
    // the result kind-preserving).
    let n = std::mem::replace(&mut args[0], Value::Nil);
    let coll = std::mem::replace(&mut args[1], Value::Nil);
    let mut s = seq_value(eval, &coll).map_err(signal_to_native)?;
    let dropped = drop_value(eval, &n, coll).map_err(signal_to_native)?;
    let mut lead = seq_value(eval, &dropped).map_err(signal_to_native)?;
    while !matches!(lead, Value::Nil) {
        s = next_value(eval, &s).map_err(signal_to_native)?;
        lead = next_value(eval, &lead).map_err(signal_to_native)?;
    }
    Ok(s)
}

fn native_drop_last(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_drop_last_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_drop_last_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/drop-last", &args, &[1, 2])?;
    let (n, coll) = if args.len() == 1 {
        (Value::Int(1), take_walk_coll(&mut args, 0))
    } else {
        let n = std::mem::replace(&mut args[0], Value::Nil);
        let coll = std::mem::replace(&mut args[1], Value::Nil);
        (n, coll)
    };
    let project = native_fn(eval, "clojure.core/drop-last", |_, args: &[Value]| {
        Ok(args.first().cloned().unwrap_or(Value::Nil))
    });
    let dropped = drop_value(eval, &n, coll.clone()).map_err(signal_to_native)?;
    Ok(map_thunk(project, vec![coll, dropped]))
}

fn native_butlast(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_butlast_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_butlast_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/butlast", &args, &[1])?;
    let coll = take_walk_coll(&mut args, 0);
    let items = collect_all(eval, coll).map_err(signal_to_native)?;
    if items.len() < 2 {
        return Ok(Value::Nil);
    }
    // `(seq ret)`: a vector seq (`ChunkedSeq`, counted).
    Ok(realized_value(
        items[..items.len() - 1].to_vec(),
        true,
        true,
        true,
        clj_value::SeqKind::Chunked,
    ))
}

fn native_keys(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/keys", args, &[1])?;
    keys_thunk(eval, args[0].clone(), true).map_err(signal_to_native)
}

fn native_vals(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/vals", args, &[1])?;
    keys_thunk(eval, args[0].clone(), false).map_err(signal_to_native)
}

fn native_reverse(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_reverse_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_reverse_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/reverse", &args, &[1])?;
    let coll = take_walk_coll(&mut args, 0);
    let mut items = collect_all(eval, coll).map_err(signal_to_native)?;
    items.reverse();
    Ok(Value::List(List::from_vec(items)))
}

/// `rseq`: vectors, subvectors, and entries answer their `RSeq`
/// (empty answers nil); nil is the `rev` NPE, anything else the
/// `Reversible` cast (Oracle FX2 `rsub`, `rseq-vec`,
/// `rseq-entry-class`, `rseq-subvec`, `rseq-list`, `rseq-map`,
/// `rseq-nil`, `rseq-empty`).
fn native_rseq(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/rseq", args, &[1])?;
    match &args[0] {
        Value::Nil => Err(NativeError::new(
            ThrowClass::NullPointerException,
            "Cannot invoke \"clojure.lang.Reversible.rseq()\" because \"rev\" is null".to_owned(),
        )),
        Value::Vector(x) => Ok(rseq_of(x.iter().collect())),
        Value::PrimitiveVector(p) => Ok(rseq_of(p.items())),
        Value::MapEntry { key, val, .. } => Ok(rseq_of(vec![(**key).clone(), (**val).clone()])),
        Value::Map(m) if m.is_sorted() => Ok(rseq_of(
            m.iter()
                .map(|(k, v)| clj_value::map_entry(k.clone(), v.clone()))
                .collect(),
        )),
        Value::Set(s) if s.is_sorted() => Ok(rseq_of(s.iter().cloned().collect())),
        other => {
            if let Some(sv) = as_subvector(other) {
                return Ok(rseq_of(sv.iter().collect()));
            }
            Err(cce_err(other, "clojure.lang.Reversible"))
        }
    }
}

/// An `RSeq` over reversed items (counted, never chunked, never
/// `IDrop`; empty answers nil via `realized_value`).
fn rseq_of(mut items: Vec<Value>) -> Value {
    items.reverse();
    realized_value(items, false, true, false, clj_value::SeqKind::RSeq)
}

/// `nthnext`: `(seq (nthrest coll n))` (Oracle FX2 `nthnext`).
fn native_nthnext(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/nthnext", args, &[2])?;
    let rest = nthrest_value(eval, args[0].clone(), &args[1]).map_err(signal_to_native)?;
    seq_value(eval, &rest).map_err(signal_to_native)
}

/// Interpret a sort-comparator result the way `AFunction.compare`
/// does: booleans order (false consults the reversed call),
/// numbers truncate to their sign, anything else fails to
/// `Number`.
pub(crate) fn afunction_order(
    r: Value,
    rev: impl FnOnce() -> Result<Value, NativeError>,
) -> Result<Ordering, NativeError> {
    match r {
        Value::Bool(true) => Ok(Ordering::Less),
        Value::Bool(false) => Ok(if rev()?.is_truthy() {
            Ordering::Greater
        } else {
            Ordering::Equal
        }),
        Value::Int(n) => Ok((n as i32).cmp(&0)),
        Value::Double(d) => {
            let t = d.trunc();
            Ok(if t > 0.0 {
                Ordering::Greater
            } else if t < 0.0 {
                Ordering::Less
            } else {
                Ordering::Equal
            })
        }
        _ => Err(cce_err(&r, "java.lang.Number")),
    }
}

/// A fallible `sort_by` (first failure aborts the order).
fn sort_by_checked(
    items: &mut [Value],
    mut cmp: impl FnMut(&Value, &Value) -> Result<Ordering, NativeError>,
) -> Result<(), NativeError> {
    let mut err: Option<NativeError> = None;
    items.sort_by(|a, b| {
        if err.is_some() {
            return Ordering::Equal;
        }
        match cmp(a, b) {
            Ok(o) => o,
            Err(e) => {
                err = Some(e);
                Ordering::Equal
            }
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    Ok(())
}

/// A stable sort of boxed values through an index permutation:
/// comparisons and the sort's moves traffic in `usize`s, then
/// each item moves once when the permutation is applied. Small
/// inputs sort in place. The comparator must be total (the
/// specialized lanes below).
fn sort_by_index(items: &mut [Value], cmp: fn(&Value, &Value) -> std::cmp::Ordering) {
    if items.len() < 64 {
        items.sort_by(cmp);
        return;
    }
    let mut idx: Vec<usize> = (0..items.len()).collect();
    idx.sort_by(|&a, &b| cmp(&items[a], &items[b]));
    permute(items, &mut idx);
}

/// Apply a sort permutation in place (`idx[pos]` is the item that
/// belongs at `pos`). Follow each cycle and mark its positions in order.
fn permute(items: &mut [Value], idx: &mut [usize]) {
    for start in 0..idx.len() {
        let mut pos = start;
        while idx[pos] != start {
            let src = idx[pos];
            items.swap(pos, src);
            idx[pos] = pos;
            pos = src;
        }
        idx[pos] = pos;
    }
}

/// Order two `Int` values (any other pair ties, for the
/// guard-bypassing direct unit tests).
fn cmp_ints(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}

/// Sort all-`Int` items as `i64`; `false` when any item is not `Int`.
fn sort_all_ints(items: &mut [Value]) -> bool {
    if !items.iter().all(|v| matches!(v, Value::Int(_))) {
        return false;
    }
    sort_by_index(items, cmp_ints);
    true
}

/// Order two string values by bytes (any other pair ties).
fn cmp_strs(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    match (a, b) {
        (Value::Str(x), Value::Str(y)) => x.cmp(y),
        _ => Ordering::Equal,
    }
}

/// Sort all-ASCII-string items by bytes (identical to UTF-16 unit
/// order on ASCII); `false` when any item is not an ASCII string.
fn sort_all_ascii_strs(items: &mut [Value]) -> bool {
    if !items
        .iter()
        .all(|v| matches!(v, Value::Str(s) if s.is_ascii()))
    {
        return false;
    }
    sort_by_index(items, cmp_strs);
    true
}

/// Whether `v` is a 2-vector `[ascii-string int]` (borrowed
/// reads: typed storage never holds a mixed pair).
fn is_str_int_pair(v: &Value) -> bool {
    match v {
        Value::Vector(vec) => {
            vec.len() == 2
                && matches!(vec.get_ref(0), Some(Value::Str(s)) if s.is_ascii())
                && matches!(vec.get_ref(1), Some(Value::Int(_)))
        }
        _ => false,
    }
}

/// Order two `[ascii-string int]` pairs (borrowed reads; a
/// typed-storage pair cannot match the `Str` slot either way).
fn cmp_str_int_pair(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (Value::Vector(x), Value::Vector(y)) = (a, b) else {
        return Ordering::Equal;
    };
    let (Some(Value::Str(p)), Some(Value::Str(q))) = (x.get_ref(0), y.get_ref(0)) else {
        return Ordering::Equal;
    };
    match p.cmp(q) {
        Ordering::Equal => match (x.get_ref(1), y.get_ref(1)) {
            (Some(Value::Int(u)), Some(Value::Int(v))) => u.cmp(v),
            _ => Ordering::Equal,
        },
        ord => ord,
    }
}

/// Sort all-`[ascii-string int]` pair items; `false` otherwise.
fn sort_str_int_pairs(items: &mut [Value]) -> bool {
    if items.is_empty() || !items.iter().all(is_str_int_pair) {
        return false;
    }
    sort_by_index(items, cmp_str_int_pair);
    true
}

/// Cache the keys of pairs holding a long and a packed long vector.
/// The inner vector's length sorts before its items, as in `compare`.
fn sort_int_intvec_pairs(items: &mut [Value]) -> bool {
    let Some(keys): Option<Vec<_>> = items.iter().map(int_intvec_pair_key).collect() else {
        return false;
    };
    let mut idx: Vec<usize> = (0..keys.len()).collect();
    idx.sort_by(|&i, &j| keys[i].cmp(&keys[j]));
    drop(keys);
    permute(items, &mut idx);
    true
}

fn int_intvec_pair_key(v: &Value) -> Option<(i64, usize, &[i64])> {
    let Value::Vector(pair) = v else {
        return None;
    };
    if pair.len() != 2 {
        return None;
    }
    match (pair.get_ref(0), pair.get_ref(1)) {
        (Some(Value::Int(n)), Some(Value::Vector(v))) => {
            let ints = v.as_flat_ints()?;
            Some((*n, ints.len(), ints))
        }
        _ => None,
    }
}

/// Whether `v` is a vector whose items are all `Int`.
fn is_int_vector(v: &Value) -> bool {
    match v {
        Value::Vector(vec) => vec.iter().all(|e| matches!(e, Value::Int(_))),
        _ => false,
    }
}

/// Order two all-`Int` vectors as `compare` does: the shorter
/// first, else itemwise.
fn cmp_int_vectors(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let (Value::Vector(x), Value::Vector(y)) = (a, b) else {
        return Ordering::Equal;
    };
    if x.len() != y.len() {
        return x.len().cmp(&y.len());
    }
    for (u, w) in x.iter().zip(y.iter()) {
        if let (Value::Int(p), Value::Int(q)) = (&u, &w) {
            match p.cmp(q) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
    }
    Ordering::Equal
}

/// Sort all-int-vector items; `false` otherwise.
fn sort_int_vectors(items: &mut [Value]) -> bool {
    if items.is_empty() || !items.iter().all(is_int_vector) {
        return false;
    }
    sort_by_index(items, cmp_int_vectors);
    true
}

/// The longest vectors [`sort_int_tuples`] keys.
const MAX_TUPLE: usize = 8;

/// Sort vectors of one length (at most [`MAX_TUPLE`]) whose items
/// are all `Int` by a flat copy of their items, read once: each
/// comparison is then a slice compare, which is `compare`'s order
/// on vectors of one length. Stable, like the other lanes; `false`
/// for anything else.
fn sort_int_tuples(items: &mut [Value]) -> bool {
    let k = match items.first() {
        Some(Value::Vector(v)) if (1..=MAX_TUPLE).contains(&v.len()) => v.len(),
        _ => return false,
    };
    let mut keys: Vec<i64> = Vec::with_capacity(items.len() * k);
    for v in items.iter() {
        let Value::Vector(vec) = v else {
            return false;
        };
        if vec.len() != k {
            return false;
        }
        for i in 0..k {
            match vec.read_at(i, int_item) {
                Some(n) => keys.push(n),
                None => return false,
            }
        }
    }
    let key = |i: usize| &keys[i * k..(i + 1) * k];
    let mut idx: Vec<usize> = (0..items.len()).collect();
    idx.sort_by(|&a, &b| key(a).cmp(key(b)));
    permute(items, &mut idx);
    true
}

/// An `Int` item's value.
fn int_item(v: &Value) -> Option<i64> {
    match v {
        Value::Int(n) => Some(*n),
        _ => None,
    }
}

/// Default `sort` order: homogeneous fast paths first, then the
/// generic `jvm_compare` machinery for mixed or other items.
fn sort_default(items: &mut [Value]) -> Result<(), NativeError> {
    if sort_all_ints(items)
        || sort_all_ascii_strs(items)
        || sort_str_int_pairs(items)
        || sort_int_intvec_pairs(items)
        || sort_int_tuples(items)
        || sort_int_vectors(items)
    {
        return Ok(());
    }
    sort_by_checked(items, jvm_compare)
}

fn native_sort(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_sort_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_sort_owned(
    eval: &mut Evaluator,
    args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    Ok(sorted_seq(sort_items_owned(eval, args)?))
}

pub(crate) fn sort_vector(
    eval: &mut Evaluator,
    args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    let packed_ints = match args.as_slice() {
        [Value::Vector(v)] => v.as_flat_ints(),
        _ => None,
    };
    if let Some(ints) = packed_ints {
        let mut sorted = ints.to_vec();
        sorted.sort_unstable();
        return Ok(Value::Vector(Vector::from_ints(sorted)));
    }
    let items = sort_items_owned(eval, args)?;
    if matches!(items.first(), Some(Value::Str(_))) {
        // The standard collector may pack an initial run of strings.
        return collect_packed(eval, sorted_seq(items))
            .map(Value::Vector)
            .map_err(signal_to_native);
    }
    Ok(Value::Vector(Vector::from_vec(items)))
}

fn sort_items_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Vec<Value>, NativeError> {
    check_arity("clojure.core/sort", &args, &[1, 2])?;
    let comp = if args.len() == 1 {
        None
    } else {
        Some(args[0].clone())
    };
    let coll_idx = if args.len() == 1 { 0 } else { 1 };
    let coll = take_walk_coll(&mut args, coll_idx);
    let mut items = collect_all(eval, coll).map_err(signal_to_native)?;
    match comp {
        None => sort_default(&mut items)?,
        Some(comp) => {
            // #271: the booted `compare` as `jvm_compare`, any other
            // comparator through its prepared entry.
            let prepared = crate::vm::Prepared::of(&comp, 2);
            let default_compare = is_core_fn(&comp, "clojure.core/compare");
            sort_by_checked(&mut items, |a, b| {
                if default_compare {
                    return crate::core::jvm_compare(a, b);
                }
                let r = sort_cmp(eval, prepared.as_ref(), &comp, a, b)?;
                afunction_order(r, || sort_cmp(eval, prepared.as_ref(), &comp, b, a))
            })?;
        }
    }
    Ok(items)
}

fn sorted_seq(items: Vec<Value>) -> Value {
    // `ArraySeq` (counted, never `IDrop`, no metadata);
    // empty/nil inputs answer `()`.
    if items.is_empty() {
        return empty_list_value();
    }
    realized_value(items, false, true, false, clj_value::SeqKind::Array)
}

fn native_sort_by(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_sort_by_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_sort_by_owned(
    eval: &mut Evaluator,
    args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    Ok(sorted_seq(sort_by_items_owned(eval, args)?))
}

/// `(sort-by keyfn [comp] coll)` as sorted items (projection,
/// then cached keys, then per-comparison — shared by the seq
/// and vector returns).
/// `sort_by_items_owned` fast paths under the default comparator:
/// projected integer keys, else cached keys for longer runs with a
/// pure keyfn (one call per item beats per-comparison calls from
/// about eight items up; below that the key vector costs more than
/// the comparisons it saves). `Some` (hit or error) finishes the
/// sort.
fn sort_default_fast(
    eval: &mut Evaluator,
    keyfn: &Value,
    default_compare: bool,
    items: &mut [Value],
) -> Option<Result<(), NativeError>> {
    if default_compare && sort_integer_keys(eval, keyfn, items).is_some() {
        return Some(Ok(()));
    }
    if default_compare && items.len() >= 8 && pure_keyfn(keyfn) {
        // The guards pin `Some` (comparator valid, long run):
        // `None` only routes through the unguarded entry below.
        return cached_sort_by_items(eval, keyfn, items);
    }
    None
}

fn sort_by_items_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Vec<Value>, NativeError> {
    check_arity("clojure.core/sort-by", &args, &[2, 3])?;
    let keyfn = args[0].clone();
    let comp = if args.len() == 2 {
        deref_core(eval, "compare")
    } else {
        args[1].clone()
    };
    let coll_idx = if args.len() == 2 { 1 } else { 2 };
    let coll = take_walk_coll(&mut args, coll_idx);
    let mut items = collect_all(eval, coll).map_err(signal_to_native)?;
    // #271: the keyfn through its prepared entry, and the booted
    // `compare` as `jvm_compare` itself (each was a checked general
    // call, three per comparison).
    let key = crate::vm::Prepared::of(&keyfn, 1);
    let default_compare = is_core_fn(&comp, "clojure.core/compare");
    if let Some(result) = sort_default_fast(eval, &keyfn, default_compare, &mut items) {
        result?;
        return Ok(items);
    }
    let cmp = crate::vm::Prepared::of(&comp, 2);
    sort_by_checked(&mut items, |a, b| {
        // `(comp (keyfn x) (keyfn y))` directly (the keyfn runs per
        // comparison; no int mapping).
        let ka = sort_key(eval, key.as_ref(), &keyfn, a)?;
        let kb = sort_key(eval, key.as_ref(), &keyfn, b)?;
        if default_compare {
            return crate::core::jvm_compare(&ka, &kb);
        }
        let r = sort_cmp(eval, cmp.as_ref(), &comp, &ka, &kb)?;
        afunction_order(r, || sort_cmp(eval, cmp.as_ref(), &comp, &kb, &ka))
    })?;
    Ok(items)
}

/// `(sort-by keyfn [comp] coll)` as a sorted vector (no lazy
/// seq between the sort and its realization).
pub(crate) fn sort_by_vector(
    eval: &mut Evaluator,
    args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    let items = sort_by_items_owned(eval, args)?;
    if matches!(items.first(), Some(Value::Str(_))) {
        // The standard collector may pack an initial run of strings.
        return collect_packed(eval, sorted_seq(items))
            .map(Value::Vector)
            .map_err(signal_to_native);
    }
    Ok(Value::Vector(Vector::from_vec(items)))
}

/// A stable sort with integer or integer vector keys. Every key
/// must project successfully before the first item moves.
fn sort_integer_keys(eval: &mut Evaluator, key: &Value, items: &mut [Value]) -> Option<()> {
    // Scalar keys plus an index sort beat per-comparison calls
    // down to pairs (no keyfn calls at all once tiered up).
    if items.len() < 2 {
        return None;
    }
    let projection = crate::vm::SortProjection::compile(eval, key)?;
    if projection.is_scalar() {
        sort_projected::<1>(eval, &projection, items)
    } else {
        sort_projected::<4>(eval, &projection, items)
    }
}

fn sort_projected<const N: usize>(
    eval: &mut Evaluator,
    projection: &crate::vm::SortProjection<'_>,
    items: &mut [Value],
) -> Option<()> {
    let snapshot = eval.direct_snapshot();
    let keys = items
        .iter()
        .map(|item| projection.key::<N>(eval, item))
        .collect::<Option<Vec<_>>>()?;
    (eval.direct_snapshot() == snapshot).then(|| {
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by_key(|&i| keys[i]);
        permute(items, &mut order);
    })
}

/// `(keyfn x)` for `sort-by`: the prepared callee when the keyfn has one
/// (a native or a fixed-arity closure), else the checked general call
/// (keywords, maps, and the `IFn` error).
fn sort_key(
    eval: &mut Evaluator,
    key: Option<&crate::vm::Prepared<'_>>,
    keyfn: &Value,
    x: &Value,
) -> Result<Value, NativeError> {
    match key {
        Some(p) => p.call1(eval, x.clone()).map_err(signal_to_native),
        None => call_checked(eval, keyfn, std::slice::from_ref(x)),
    }
}

/// `(comp a b)` for the sorts: the prepared callee when there is one, else
/// the checked general call.
fn sort_cmp(
    eval: &mut Evaluator,
    p: Option<&crate::vm::Prepared<'_>>,
    comp: &Value,
    a: &Value,
    b: &Value,
) -> Result<Value, NativeError> {
    match p {
        Some(p) => p
            .call2(eval, a.clone(), b.clone())
            .map_err(signal_to_native),
        None => call_checked(eval, comp, &[a.clone(), b.clone()]),
    }
}

/// Whether `f` is the booted native named `display` (a rebound var holds
/// something else).
fn is_core_fn(f: &Value, display: &str) -> bool {
    crate::ext::as_native(f).is_some_and(|n| &*n.display == display)
}

/// Whether a sort-by keyfn body is observably pure (locals, literals,
/// metadata-free vector literals, and non-calling core fns only), so
/// calling it once per item instead of per comparison cannot change
/// the sort (#277). Deliberately narrow: anything else (closures
/// over effectful calls, control flow, interop) keeps the general
/// path. Shared by the interpreter fallback and AOT lowering.
pub fn is_pure_sort_key(body: &[crate::expr::Expr]) -> bool {
    let [one] = body else {
        return false;
    };
    pure_sort_expr(one)
}

/// Out of line (like `clone_item` in `clj-bc`): fully inlined, its
/// regions dissolve into callers and llvm-cov records nothing.
#[inline(never)]
fn pure_sort_expr(e: &crate::expr::Expr) -> bool {
    use crate::expr::Expr;
    match e {
        Expr::Local(_) | Expr::Literal(_) => true,
        Expr::VecLit(items, None) => items.iter().all(pure_sort_expr),
        // Reads and arithmetic with no user code, rebinding, or IO
        // surface (deliberately narrow).
        Expr::DirectNative(call) => {
            call.var.sym.namespace() == Some("clojure.core")
                && matches!(
                    call.var.sym.name(),
                    "nth"
                        | "get"
                        | "+"
                        | "-"
                        | "*"
                        | "/"
                        | "quot"
                        | "rem"
                        | "mod"
                        | "inc"
                        | "dec"
                        | "min"
                        | "max"
                        | "long"
                        | "int"
                        | "double"
                )
                && call.args.iter().all(pure_sort_expr)
        }
        _ => false,
    }
}

/// The fast paths of [`native_sort_by_owned`]: scalar projection
/// first, then cached keys for pure but unprojectable keyfns
/// (`None`: sort generally).
/// Cached keys over already-collected items: one keyfn call per
/// item, then a stable index sort (`None` revalidates the
/// comparator root or the size gate).
fn cached_sort_by_items(
    eval: &mut Evaluator,
    keyfn: &Value,
    items: &mut [Value],
) -> Option<Result<(), NativeError>> {
    let comp = deref_core(eval, "compare");
    if !is_core_fn(&comp, "clojure.core/compare") {
        return None;
    }
    if items.len() < 8 {
        return None;
    }
    let key = crate::vm::Prepared::of(keyfn, 1);
    // No snapshot check: a pure keyfn cannot rebind mid-sort (the
    // allowlist has no rebinding surface and evaluation is
    // single-threaded), and the comparator root was just validated.
    let mut keys = Vec::with_capacity(items.len());
    for item in items.iter() {
        match sort_key(eval, key.as_ref(), keyfn, item) {
            Ok(k) => keys.push(k),
            Err(e) => return Some(Err(e)),
        }
    }
    let mut order: Vec<usize> = (0..items.len()).collect();
    let mut err: Option<NativeError> = None;
    order.sort_by(|&a, &b| {
        if err.is_some() {
            return Ordering::Equal;
        }
        match jvm_compare(&keys[a], &keys[b]) {
            Ok(o) => o,
            Err(e) => {
                err = Some(e);
                Ordering::Equal
            }
        }
    });
    if let Some(e) = err {
        return Some(Err(e));
    }
    permute(items, &mut order);
    Some(Ok(()))
}

fn pure_keyfn(keyfn: &Value) -> bool {
    let Some((code, _)) = crate::vm::fixed_target(keyfn, 1) else {
        return false;
    };
    // Symbol params only: a destructuring bind runs outside the body
    // and is not purity-checked (an `:or` default could call out).
    code.fun
        .source
        .iter()
        .find(|a| {
            matches!(a.fixed.as_slice(), [crate::expr::Pattern::Symbol(_)]) && a.rest.is_none()
        })
        .is_some_and(|a| is_pure_sort_key(&a.body))
}

/// `(sort-by keyfn coll)` over cached keys: one keyfn call per item,
/// then a stable index sort by the default comparator (#277). `None`
/// (small inputs or a rebound `compare`) takes the general path;
/// `Some(Err)` is a user error from the keyfn, the collection, or
/// the comparator. The caller guarantees a pure keyfn.
pub fn cached_sort_by_owned(
    eval: &mut Evaluator,
    keyfn: Value,
    coll: Value,
) -> Option<Result<Value, NativeError>> {
    let mut items = match crate::lazy::collect_all(eval, coll) {
        Ok(items) => items,
        Err(e) => return Some(Err(signal_to_native(e))),
    };
    cached_sort_by_items(eval, &keyfn, &mut items).map(|r| r.map(|()| sorted_seq(items)))
}

fn native_dorun(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_dorun_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_dorun_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/dorun", &args, &[1, 2])?;
    if args.len() == 1 {
        let coll = take_walk_coll(&mut args, 0);
        walk_seq(eval, coll, |_, _| Ok(Walk::Continue))?;
        return Ok(Value::Nil);
    }
    let n = take_count(&args[0])?;
    let coll = take_walk_coll(&mut args, 1);
    force_n(eval, coll, n)?;
    Ok(Value::Nil)
}

fn native_doall(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_doall_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_doall_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/doall", &args, &[1, 2])?;
    // `doall` returns the (realized) head, so the walk clones it
    // (the result legitimately holds the head, like the JVM).
    if args.len() == 1 {
        let coll = take_walk_coll(&mut args, 0);
        walk_seq(eval, coll.clone(), |_, _| Ok(Walk::Continue))?;
        return Ok(coll);
    }
    let n = take_count(&args[0])?;
    let coll = take_walk_coll(&mut args, 1);
    force_n(eval, coll.clone(), n)?;
    Ok(coll)
}

fn native_mapv(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_mapv_owned(eval, args.iter().cloned().collect())
}

fn parse_long_items<I: Iterator<Item = Value>>(iter: I, cap: usize) -> Option<Value> {
    let mut ints: Vec<i64> = Vec::with_capacity(cap);
    let mut mixed: Option<Vec<Value>> = None;
    for item in iter {
        let Value::Str(s) = item else {
            return None;
        };
        if let Some(m) = &mut mixed {
            m.push(
                crate::core::parse_long_str(&s)
                    .map(Value::Int)
                    .unwrap_or(Value::Nil),
            );
        } else if let Some(n) = crate::core::parse_long_str(&s) {
            ints.push(n);
        } else {
            let mut m: Vec<Value> = Vec::with_capacity(cap);
            m.extend(ints.drain(..).map(Value::Int));
            m.push(Value::Nil);
            mixed = Some(m);
        }
    }
    Some(Value::Vector(match mixed {
        Some(m) => Vector::from_vec(m),
        None => Vector::from_flat_ints(ints),
    }))
}

fn try_mapv_parse_long(v: &Value) -> Option<Value> {
    match v {
        Value::Vector(vec) => parse_long_items(vec.iter(), vec.len()),
        Value::Extension(_) => {
            if let Some(sp) = crate::lazy::as_splitvec(v) {
                return parse_long_pieces(sp);
            }
            let sv = as_subvector(v)?;
            parse_long_items(sv.iter(), sv.len())
        }
        _ => None,
    }
}

/// `(mapv parse-long split-vec)`: parse the spans in place, no
/// piece string is ever materialized.
fn parse_long_pieces(sp: &clj_value::SplitVecValue) -> Option<Value> {
    let cap = sp.len();
    let mut ints: Vec<i64> = Vec::with_capacity(cap);
    let mut mixed: Option<Vec<Value>> = None;
    for i in 0..cap {
        let s = sp.piece_str(i)?;
        if let Some(m) = &mut mixed {
            m.push(crate::core::parse_long_str(s).map_or(Value::Nil, Value::Int));
        } else if let Some(n) = crate::core::parse_long_str(s) {
            ints.push(n);
        } else {
            let mut m: Vec<Value> = Vec::with_capacity(cap);
            m.extend(ints.drain(..).map(Value::Int));
            m.push(Value::Nil);
            mixed = Some(m);
        }
    }
    Some(Value::Vector(match mixed {
        Some(m) => Vector::from_vec(m),
        None => Vector::from_flat_ints(ints),
    }))
}

pub(crate) fn native_mapv_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/mapv", &args, 2)?;
    // The inputs move into the thunk (drained from `args`), so the
    // walk holds the only handles and input heads free as it
    // advances (#221).
    let inputs: Vec<Value> = args.drain(1..).collect();
    // `(mapv parse-long string-vector)` parses in one Rust loop:
    // token-heavy readers otherwise pay a prepared call per token.
    // A non-string item falls through to the generic paths, which
    // raise the same cast error `parse-long` would.
    if inputs.len() == 1
        && crate::ext::as_native(&args[0]).is_some_and(|n| &*n.display == "clojure.core/parse-long")
    {
        if let Some(res) = try_mapv_parse_long(&inputs[0]) {
            return Ok(res);
        }
    }
    if let [input] = inputs.as_slice() {
        if let Some(parsed) = crate::classemu::try_mapv_static_parse(eval, &args[0], input) {
            return Ok(parsed);
        }
    }
    // One input under a VM/native fn walks it in place (#226): no lazy map
    // in between, the fn resolved once.
    if let ([_], Some(p)) = (&inputs[..], crate::vm::Prepared::of(&args[0], 1)) {
        let input = inputs.into_iter().next().unwrap_or(Value::Nil);
        let mut tv = clj_value::TransientVector::new();
        walk_seq(eval, input, |eval, head| {
            let out = p.call1(eval, head.clone()).map_err(signal_to_native)?;
            tv.conj(out).expect("fresh transient accepts conj");
            Ok(Walk::Continue)
        })?;
        let vec = tv.persistent().expect("fresh transient is valid at freeze");
        return Ok(Value::Vector(vec));
    }
    // Two inputs starting with a vector under a prepared 2-arity fn walk
    // without allocating a lazy `map` cell (#271).
    let mut inputs = inputs;
    if let [Value::Vector(v1), second] = &mut inputs[..] {
        if let Some(p) = crate::vm::Prepared::of(&args[0], 2) {
            let v1 = v1.clone();
            let second = std::mem::replace(second, Value::Nil);
            return mapv_two_prepared(eval, &p, v1, second);
        }
    }
    let mapped = map_thunk(args[0].clone(), inputs);
    // Packed streaming (#227): no intermediate `Vec<Value>`, and
    // all-`Int` results freeze to packed storage zero-copy.
    let vec = collect_packed(eval, mapped).map_err(signal_to_native)?;
    Ok(Value::Vector(vec))
}

fn mapv_two_prepared(
    eval: &mut Evaluator,
    p: &crate::vm::Prepared<'_>,
    v1: Vector,
    second: Value,
) -> Result<Value, NativeError> {
    if v1.is_empty() {
        return Ok(Value::Vector(Vector::new_sync()));
    }
    let mut tv = clj_value::TransientVector::new();
    if let Value::Vector(v2) = second {
        for (a, b) in v1.iter().zip(v2.iter()) {
            let out = p.call2(eval, a, b).map_err(signal_to_native)?;
            tv.conj(out).expect("fresh transient accepts conj");
        }
        return Ok(Value::Vector(
            tv.persistent().expect("fresh transient is valid at freeze"),
        ));
    }
    let mut a_iter = v1.iter();
    let mut rem = v1.len();
    walk_seq(eval, second, |eval, b| {
        let a = a_iter.next().expect("remaining count matches iterator");
        let out = p.call2(eval, a, b.clone()).map_err(signal_to_native)?;
        tv.conj(out).expect("fresh transient accepts conj");
        rem -= 1;
        Ok(if rem == 0 { Walk::Stop } else { Walk::Continue })
    })?;
    Ok(Value::Vector(
        tv.persistent().expect("fresh transient is valid at freeze"),
    ))
}

fn filterv_vector(eval: &mut Evaluator, f: &Value, v: Vector) -> Result<Value, NativeError> {
    if v.is_empty() {
        return Ok(Value::Vector(v.with_meta(None)));
    }
    crate::core::check_ifn(eval, f).map_err(signal_to_native)?;
    // `seq` tests emptiness without building a seq, as the lazy `filter`
    // does: `(filterv seq tokens)` after a split allocated a string seq
    // per token (#271).
    let prep = crate::lazy::filter_prep(f);
    let mut tv: Option<clj_value::TransientVector> = None;
    for i in 0..v.len() {
        let item = v.get(i).expect("index in bounds");
        let pass = match &prep {
            Some(p) => p.call1(eval, item.clone()).map(|r| r.is_truthy()),
            None => crate::lazy::filter_pred(eval, f, &item),
        }
        .map_err(signal_to_native)?;
        if let Some(tv) = &mut tv {
            if pass {
                tv.conj(item).expect("fresh transient accepts conj");
            }
        } else if !pass {
            let mut new_tv = clj_value::TransientVector::new();
            for j in 0..i {
                new_tv
                    .conj(v.get(j).expect("index in bounds"))
                    .expect("fresh transient accepts conj");
            }
            tv = Some(new_tv);
        }
    }
    Ok(Value::Vector(match tv {
        Some(mut tv) => tv.persistent().expect("fresh transient is valid at freeze"),
        None => v.with_meta(None),
    }))
}

fn native_filterv(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_filterv_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_filterv_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/filterv", &args, &[2])?;
    let input = take_walk_coll(&mut args, 1);
    if let Value::Vector(v) = input {
        return filterv_vector(eval, &args[0], v);
    }
    // Split vectors materialize once into the vector lane (the
    // lazy filter thunk steps per item through pending machinery).
    if let Some(sp) = crate::lazy::as_splitvec(&input) {
        if crate::ext::as_native(&args[0]).is_some_and(|n| &*n.display == "clojure.core/seq") {
            return Ok(Value::Extension(Arc::new(sp.filter_non_empty())));
        }
        let v = clj_value::Vector::from_vec(sp.items());
        return filterv_vector(eval, &args[0], v);
    }
    let filtered = filter_thunk(args[0].clone(), input, false);
    // Packed streaming (#227): no intermediate `Vec<Value>`, and
    // all-`Int` results freeze to packed storage zero-copy.
    let vec = collect_packed(eval, filtered).map_err(signal_to_native)?;
    Ok(Value::Vector(vec))
}

fn native_group_by(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_group_by_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_group_by_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/group-by", &args, &[2])?;
    let f = args[0].clone();
    let mut groups = new_map();
    let coll = take_walk_coll(&mut args, 1);
    walk_seq(eval, coll, |eval, head| {
        let key = call_checked(eval, &f, std::slice::from_ref(head))?;
        let key = crate::lazy::realize_key(eval, &key).map_err(signal_to_native)?;
        let group = match groups.get(&key) {
            Some(Value::Vector(v)) => v.clone(),
            _ => Vector::from_vec(Vec::new()),
        };
        // In place (#227): no `mem::replace` dummy map per item.
        groups.insert_mut(key, Value::Vector(group.push_back(head.clone())));
        Ok(Walk::Continue)
    })?;
    Ok(Value::Map(groups))
}

fn native_frequencies(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_frequencies_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_frequencies_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/frequencies", &args, &[1])?;
    let mut counts = new_map();
    let coll = take_walk_coll(&mut args, 0);
    walk_seq(eval, coll, |eval, head| {
        let head = crate::lazy::realize_key(eval, head).map_err(signal_to_native)?;
        let count = match counts.get(&head) {
            Some(Value::Int(n)) => *n,
            _ => 0,
        };
        // In place (#227): no `mem::replace` dummy map per item.
        counts.insert_mut(head, Value::Int(count + 1));
        Ok(Walk::Continue)
    })?;
    Ok(Value::Map(counts))
}

fn native_every_pred(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/every-pred", args, 1)?;
    let preds = args.to_vec();
    Ok(native_fn(
        eval,
        "clojure.core/every-pred",
        move |eval, args| every_pred_apply(eval, &preds, args),
    ))
}

/// The combined `every-pred`: every pred truthy on every arg
/// (vacuous `true` on zero args; the first three args run
/// pred-major, the rest dispatch on the pred count).
fn every_pred_apply(
    eval: &mut Evaluator,
    preds: &[Value],
    args: &[Value],
) -> Result<Value, NativeError> {
    if args.is_empty() {
        return Ok(Value::Bool(true));
    }
    let fixed = args.len().min(3);
    if !every_pred_fixed(eval, preds, &args[..fixed])? {
        return Ok(Value::Bool(false));
    }
    let rest_ok = if preds.len() <= 3 {
        every_pred_rest_by_arg(eval, preds, &args[fixed..])?
    } else {
        every_pred_rest_by_pred(eval, preds, &args[fixed..])?
    };
    Ok(Value::Bool(rest_ok))
}

/// Every pred truthy on each fixed arg (pred-major).
fn every_pred_fixed(
    eval: &mut Evaluator,
    preds: &[Value],
    fixed: &[Value],
) -> Result<bool, NativeError> {
    for p in preds {
        for a in fixed {
            if !call_checked(eval, p, std::slice::from_ref(a))?.is_truthy() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Every pred truthy on each rest arg (arg-major: ≤3 preds).
fn every_pred_rest_by_arg(
    eval: &mut Evaluator,
    preds: &[Value],
    rest: &[Value],
) -> Result<bool, NativeError> {
    for a in rest {
        for p in preds {
            if !call_checked(eval, p, std::slice::from_ref(a))?.is_truthy() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Every pred truthy on each rest arg (pred-major: >3 preds).
fn every_pred_rest_by_pred(
    eval: &mut Evaluator,
    preds: &[Value],
    rest: &[Value],
) -> Result<bool, NativeError> {
    for p in preds {
        for a in rest {
            if !call_checked(eval, p, std::slice::from_ref(a))?.is_truthy() {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

fn native_some_fn(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/some-fn", args, 1)?;
    let preds = args.to_vec();
    Ok(native_fn(
        eval,
        "clojure.core/some-fn",
        move |eval, args| some_fn_apply(eval, &preds, args),
    ))
}

/// The combined `some-fn`: the first truthy pred result (`nil` on
/// zero args or no hit; the first three args run pred-major, the
/// rest dispatch on the pred count).
fn some_fn_apply(
    eval: &mut Evaluator,
    preds: &[Value],
    args: &[Value],
) -> Result<Value, NativeError> {
    if args.is_empty() {
        return Ok(Value::Nil);
    }
    let fixed = args.len().min(3);
    if let Some(hit) = some_fn_fixed(eval, preds, &args[..fixed])? {
        return Ok(hit);
    }
    if preds.len() <= 3 {
        some_fn_rest_by_arg(eval, preds, &args[fixed..])
    } else {
        some_fn_rest_by_pred(eval, preds, &args[fixed..])
    }
}

/// The first truthy pred result over the fixed args (pred-major).
fn some_fn_fixed(
    eval: &mut Evaluator,
    preds: &[Value],
    fixed: &[Value],
) -> Result<Option<Value>, NativeError> {
    for p in preds {
        for a in fixed {
            let r = call_checked(eval, p, std::slice::from_ref(a))?;
            if r.is_truthy() {
                return Ok(Some(r));
            }
        }
    }
    Ok(None)
}

/// The first truthy pred result over the rest args (arg-major: ≤3
/// preds; `nil` when nothing hits).
fn some_fn_rest_by_arg(
    eval: &mut Evaluator,
    preds: &[Value],
    rest: &[Value],
) -> Result<Value, NativeError> {
    for a in rest {
        for p in preds {
            let r = call_checked(eval, p, std::slice::from_ref(a))?;
            if r.is_truthy() {
                return Ok(r);
            }
        }
    }
    Ok(Value::Nil)
}

/// The first truthy pred result over the rest args (pred-major: >3
/// preds; `nil` when nothing hits).
fn some_fn_rest_by_pred(
    eval: &mut Evaluator,
    preds: &[Value],
    rest: &[Value],
) -> Result<Value, NativeError> {
    for p in preds {
        for a in rest {
            let r = call_checked(eval, p, std::slice::from_ref(a))?;
            if r.is_truthy() {
                return Ok(r);
            }
        }
    }
    Ok(Value::Nil)
}

fn native_max_key(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    key_extremum(eval, args, "clojure.core/max-key", ">=")
}

fn native_min_key(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    key_extremum(eval, args, "clojure.core/min-key", "<=")
}

fn key_extremum(
    eval: &mut Evaluator,
    args: &[Value],
    name: &str,
    compare: &'static str,
) -> Result<Value, NativeError> {
    check_min_arity(name, args, 2)?;
    let key = &args[0];
    let cmp = deref_core(eval, compare);
    let keys = KeyWalk::new(key, &cmp);
    let first = &args[1];
    let mut best = (first.clone(), keys.key(eval, first)?);
    for cand in &args[2..] {
        keys.consider(eval, cand, &mut best)?;
    }
    Ok(best.0)
}

/// A `max-key`/`min-key` walk's key fn and comparator, each resolved
/// once and called through its prepared entry when it has one (see
/// [`sort_key`]). The comparator is the core `>=`/`<=` read at entry:
/// the JVM's direct-linked core does not see a later redefinition
/// either.
struct KeyWalk<'a> {
    key: &'a Value,
    key_p: Option<crate::vm::Prepared<'a>>,
    cmp: &'a Value,
    cmp_p: Option<crate::vm::Prepared<'a>>,
}

impl<'a> KeyWalk<'a> {
    fn new(key: &'a Value, cmp: &'a Value) -> Self {
        Self {
            key,
            key_p: crate::vm::Prepared::of(key, 1),
            cmp,
            cmp_p: crate::vm::Prepared::of(cmp, 2),
        }
    }

    fn key(&self, eval: &mut Evaluator, x: &Value) -> Result<Value, NativeError> {
        sort_key(eval, self.key_p.as_ref(), self.key, x)
    }

    /// Take `candidate` when its key compares true against the best's.
    fn consider(
        &self,
        eval: &mut Evaluator,
        candidate: &Value,
        best: &mut (Value, Value),
    ) -> Result<(), NativeError> {
        let k = self.key(eval, candidate)?;
        if sort_cmp(eval, self.cmp_p.as_ref(), self.cmp, &k, &best.1)?.is_truthy() {
            *best = (candidate.clone(), k);
        }
        Ok(())
    }
}

/// Apply a key extremum to a counted range without materializing the
/// spread. The immutable range has no effects to run before the key fn.
pub(crate) fn apply_key_extremum(
    eval: &mut Evaluator,
    args: &[Value],
) -> Option<Result<Value, NativeError>> {
    let [f, key, range] = args else {
        return None;
    };
    let crate::ext::NativeTarget::Ptr(f) = crate::ext::as_native(f)?.func else {
        return None;
    };
    let compare = if std::ptr::fn_addr_eq(f, native_max_key as crate::ns::NativeFnPtr) {
        ">="
    } else if std::ptr::fn_addr_eq(f, native_min_key as crate::ns::NativeFnPtr) {
        "<="
    } else {
        return None;
    };
    let (start, step, count) = long_range(range)?;
    let count = usize::try_from(count).ok().filter(|&n| n > 0)?;
    Some(key_extremum_range(eval, key, compare, start, step, count))
}

fn key_extremum_range(
    eval: &mut Evaluator,
    key: &Value,
    compare: &'static str,
    start: i64,
    step: i64,
    count: usize,
) -> Result<Value, NativeError> {
    let cmp = deref_core(eval, compare);
    let keys = KeyWalk::new(key, &cmp);
    let first = Value::Int(start);
    let mut best = (first.clone(), keys.key(eval, &first)?);
    let mut next = start;
    for _ in 1..count {
        next = next.wrapping_add(step);
        keys.consider(eval, &Value::Int(next), &mut best)?;
    }
    Ok(best.0)
}

fn native_comp(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    if args.is_empty() {
        return Ok(deref_core(eval, "identity"));
    }
    if args.len() == 1 {
        return Ok(args[0].clone());
    }
    let fns = args.to_vec();
    Ok(native_fn(eval, "clojure.core/comp", move |eval, args| {
        let mut val = call_checked(eval, &fns[fns.len() - 1], args)?;
        for f in fns[..fns.len() - 1].iter().rev() {
            val = call_checked(eval, f, &[val])?;
        }
        Ok(val)
    }))
}

fn native_partial(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/partial", args, 1)?;
    if args.len() == 1 {
        return Ok(args[0].clone());
    }
    let f = args[0].clone();
    let bound = args[1..].to_vec();
    Ok(native_fn(
        eval,
        "clojure.core/partial",
        move |eval, args| {
            let mut full = bound.clone();
            full.extend(args.iter().cloned());
            call_checked(eval, &f, &full)
        },
    ))
}

fn native_complement(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/complement", args, &[1])?;
    let f = args[0].clone();
    Ok(native_fn(
        eval,
        "clojure.core/complement",
        move |eval, args| Ok(Value::Bool(!call_checked(eval, &f, args)?.is_truthy())),
    ))
}

fn native_juxt(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/juxt", args, 1)?;
    let fns = args.to_vec();
    Ok(native_fn(eval, "clojure.core/juxt", move |eval, args| {
        let mut out = Vec::with_capacity(fns.len());
        for f in &fns {
            out.push(call_checked(eval, f, args)?);
        }
        Ok(Value::Vector(Vector::from_vec(out)))
    }))
}

fn native_constantly(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/constantly", args, &[1])?;
    let x = args[0].clone();
    Ok(native_fn(eval, "clojure.core/constantly", move |_, _| {
        Ok(x.clone())
    }))
}

fn native_identity(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/identity", args, &[1])?;
    Ok(args[0].clone())
}

fn native_fnil(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/fnil", args, &[2, 3, 4])?;
    let f = args[0].clone();
    let defaults: SmallVec<[Value; 3]> = args[1..].iter().cloned().collect();
    let min = if defaults.len() >= 2 { 2 } else { 1 };
    Ok(native_fn_owned(
        eval,
        "clojure.core/fnil",
        move |eval, mut args| {
            if args.len() < min {
                return Err(NativeError::arity("clojure.core/fnil", args.len()));
            }
            for (slot, def) in args.iter_mut().zip(&defaults) {
                if matches!(slot, Value::Nil) {
                    *slot = def.clone();
                }
            }
            call_checked_owned(eval, &f, args)
        },
    ))
}

fn call_pred1(
    eval: &mut Evaluator,
    pred: &Value,
    prep: Option<&crate::vm::Prepared<'_>>,
    head: &Value,
) -> Result<Value, NativeError> {
    if let Some(p) = prep {
        return p
            .call1(eval, crate::vm::clone_value(head))
            .map_err(signal_to_native);
    }
    let slice = std::slice::from_ref(head);
    if let Some(v) = crate::vm::invoke_lookup(pred, slice) {
        return Ok(v);
    }
    call_checked(eval, pred, slice)
}

fn native_every_p(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_every_p_owned(eval, args.iter().cloned().collect())
}

fn every_kw_ok(eval: &mut Evaluator, kw: &Value, head: &Value) -> Result<bool, NativeError> {
    if let Value::Map(m) = head {
        if !m.is_sorted() {
            return Ok(m.get(kw).is_some_and(Value::is_truthy));
        }
    }
    if let Some(v) = crate::vm_intrinsics::get_of(head, kw, None) {
        return Ok(v.is_truthy());
    }
    Ok(call_checked(eval, kw, std::slice::from_ref(head))?.is_truthy())
}

pub(crate) fn native_every_p_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/every?", &args, &[2])?;
    let pred = args[0].clone();
    let coll = take_walk_coll(&mut args, 1);
    let prep = crate::vm::Prepared::of(&pred, 1);
    let mut all = true;
    walk_seq(eval, coll, |eval, head| {
        let truthy = match &pred {
            Value::Map(m) if !m.is_sorted() && crate::vm_intrinsics::is_lookup_key(head) => {
                m.get(head).is_some_and(Value::is_truthy)
            }
            Value::Set(s) if !s.is_sorted() && crate::vm_intrinsics::is_lookup_key(head) => {
                s.get(head).is_some_and(Value::is_truthy)
            }
            Value::Keyword(_) => every_kw_ok(eval, &pred, head)?,
            _ => call_pred1(eval, &pred, prep.as_ref(), head)?.is_truthy(),
        };
        if !truthy {
            all = false;
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })?;
    Ok(Value::Bool(all))
}

fn native_some(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_some_owned(eval, args.iter().cloned().collect())
}

fn some_kw_step(found: &mut Value, kw: &Value, head: &Value) -> Walk {
    match head {
        Value::Map(m) => {
            if let Some(v) = m.get(kw) {
                if v.is_truthy() {
                    *found = v.clone();
                    return Walk::Stop;
                }
            }
        }
        _ => {
            if let Some(v) = crate::vm_intrinsics::get_of(head, kw, None) {
                if v.is_truthy() {
                    *found = v;
                    return Walk::Stop;
                }
            }
        }
    }
    Walk::Continue
}

fn coll_cannot_contain_nil(coll: &Value) -> bool {
    match coll {
        Value::Vector(v) => v.cannot_contain_nil(),
        Value::Str(_) => true,
        Value::Extension(_) => {
            crate::lazy::as_splitvec(coll).is_some()
                || crate::lazy::as_subvector(coll).is_some_and(|sv| sv.vec().cannot_contain_nil())
        }
        _ => false,
    }
}

fn some_lookup<'a>(
    eval: &mut Evaluator,
    pred: &Value,
    coll: Value,
    get: impl Fn(&Value) -> Option<&'a Value>,
) -> Result<Value, NativeError> {
    let mut found = Value::Nil;
    walk_seq(eval, coll, |eval, head| {
        if crate::vm_intrinsics::is_lookup_key(head) {
            if let Some(v) = get(head).filter(|v| v.is_truthy()) {
                found = v.clone();
                return Ok(Walk::Stop);
            }
        } else {
            let v = call_checked(eval, pred, std::slice::from_ref(head))?;
            if v.is_truthy() {
                found = v;
                return Ok(Walk::Stop);
            }
        }
        Ok(Walk::Continue)
    })?;
    Ok(found)
}

fn some_nil(eval: &mut Evaluator, coll: Value) -> Result<Value, NativeError> {
    if coll_cannot_contain_nil(&coll) {
        return Ok(Value::Nil);
    }
    let mut found = Value::Nil;
    let res = walk_seq(eval, coll, |_eval, head| {
        if matches!(head, Value::Nil) {
            found = Value::Bool(true);
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    });
    res.map(|()| found)
}

fn try_some_fast(
    eval: &mut Evaluator,
    pred: &Value,
    coll: Value,
) -> Result<Result<Value, NativeError>, Value> {
    if let Value::Keyword(_) = pred {
        let mut found = Value::Nil;
        let res = walk_seq(eval, coll, |_eval, head| {
            Ok(some_kw_step(&mut found, pred, head))
        });
        return Ok(res.map(|()| found));
    }
    match pred {
        Value::Set(s) if !s.is_sorted() => return Ok(some_lookup(eval, pred, coll, |k| s.get(k))),
        Value::Map(m) if !m.is_sorted() => return Ok(some_lookup(eval, pred, coll, |k| m.get(k))),
        _ => {}
    }
    if crate::ext::as_native(pred).is_some_and(|n| n.display.as_ref() == "clojure.core/nil?") {
        return Ok(some_nil(eval, coll));
    }
    Err(coll)
}

pub(crate) fn native_some_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/some", &args, &[2])?;
    let pred = args[0].clone();
    let coll = match try_some_fast(eval, &pred, take_walk_coll(&mut args, 1)) {
        Ok(res) => return res,
        Err(coll) => coll,
    };
    let mut found = Value::Nil;
    let prep = crate::vm::Prepared::of(&pred, 1);
    let mut visit = |eval: &mut Evaluator, head: &Value| {
        let r = call_pred1(eval, &pred, prep.as_ref(), head)?;
        if r.is_truthy() {
            found = r;
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    };
    if let Value::Map(map) = coll {
        // Walk entries in seq order. An early hit never constructs
        // the remaining entries or a sequence over them.
        for (key, value) in map.iter() {
            let entry = clj_value::map_entry(key.clone(), value.clone());
            if matches!(visit(eval, &entry)?, Walk::Stop) {
                break;
            }
        }
    } else {
        walk_seq(eval, coll, visit)?;
    }
    Ok(found)
}

fn native_not_any_p(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_not_any_p_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_not_any_p_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/not-any?", &args, &[2])?;
    let pred = args[0].clone();
    let prep = crate::vm::Prepared::of(&pred, 1);
    let mut none = true;
    let coll = take_walk_coll(&mut args, 1);
    walk_seq(eval, coll, |eval, head| {
        if call_pred1(eval, &pred, prep.as_ref(), head)?.is_truthy() {
            none = false;
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })?;
    Ok(Value::Bool(none))
}

fn native_not_every_p(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    // Borrow-path compat shim (see [`OwnedNativeImpl`]).
    native_not_every_p_owned(eval, args.iter().cloned().collect())
}

pub(crate) fn native_not_every_p_owned(
    eval: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    check_arity("clojure.core/not-every?", &args, &[2])?;
    let pred = args[0].clone();
    let prep = crate::vm::Prepared::of(&pred, 1);
    let mut all = true;
    let coll = take_walk_coll(&mut args, 1);
    walk_seq(eval, coll, |eval, head| {
        if !call_pred1(eval, &pred, prep.as_ref(), head)?.is_truthy() {
            all = false;
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })?;
    Ok(Value::Bool(!all))
}

/// The S5D seq + higher-order natives installed into
/// `clojure.core` by [`boot`](crate::ns::boot) (`concat` here
/// shadows the eager S5C install with the lazy seq).
pub(crate) const SEQS_NATIVES: &[(&str, NativeFnPtr)] = &[
    ("map", native_map),
    ("filter", native_filter),
    ("remove", native_remove),
    ("take", native_take),
    ("drop", native_drop),
    ("nthrest", native_nthrest),
    ("nthnext", native_nthnext),
    ("take-while", native_take_while),
    ("drop-while", native_drop_while),
    ("take-last", native_take_last),
    ("drop-last", native_drop_last),
    ("butlast", native_butlast),
    ("split-at", native_split_at),
    ("split-with", native_split_with),
    ("concat", native_concat),
    ("cycle", native_cycle),
    ("interleave", native_interleave),
    ("interpose", native_interpose),
    ("repeat", native_repeat),
    ("repeatedly", native_repeatedly),
    ("iterate", native_iterate),
    ("range", native_range),
    ("mapcat", native_mapcat),
    ("keep", native_keep),
    ("keep-indexed", native_keep_indexed),
    ("map-indexed", native_map_indexed),
    ("distinct", native_distinct),
    ("dedupe", native_dedupe),
    ("partition", native_partition),
    ("partition-all", native_partition_all),
    ("partition-by", native_partition_by),
    ("take-nth", native_take_nth),
    ("reductions", native_reductions),
    ("keys", native_keys),
    ("vals", native_vals),
    ("reduce", native_reduce),
    ("reduce-kv", native_reduce_kv),
    ("reverse", native_reverse),
    ("run!", native_run_bang),
    ("rseq", native_rseq),
    ("sort", native_sort),
    ("sort-by", native_sort_by),
    ("dorun", native_dorun),
    ("doall", native_doall),
    ("mapv", native_mapv),
    ("filterv", native_filterv),
    ("group-by", native_group_by),
    ("frequencies", native_frequencies),
    ("every-pred", native_every_pred),
    ("some-fn", native_some_fn),
    ("max-key", native_max_key),
    ("min-key", native_min_key),
    ("comp", native_comp),
    ("partial", native_partial),
    ("complement", native_complement),
    ("juxt", native_juxt),
    ("constantly", native_constantly),
    ("identity", native_identity),
    ("fnil", native_fnil),
    ("every?", native_every_p),
    ("some", native_some),
    ("not-any?", native_not_any_p),
    ("not-every?", native_not_every_p),
];

#[cfg(test)]
mod sort_fast_path_tests {
    use super::{
        MAX_TUPLE, cmp_int_vectors, cmp_ints, cmp_str_int_pair, cmp_strs, sort_by_index,
        sort_int_tuples,
    };
    use clj_value::{Value, Vector};
    use std::cmp::Ordering;
    use std::sync::Arc;

    fn ints(xs: &[i64]) -> Value {
        Value::Vector(Vector::from_vec(
            xs.iter().map(|n| Value::Int(*n)).collect(),
        ))
    }

    #[test]
    fn defensive_arms_tie() {
        assert_eq!(cmp_ints(&Value::Int(1), &Value::Int(2)), Ordering::Less);
        assert_eq!(
            cmp_ints(&Value::Bool(true), &Value::Int(2)),
            Ordering::Equal
        );
        assert_eq!(
            cmp_strs(&Value::Str(Arc::from("b")), &Value::Str(Arc::from("a"))),
            Ordering::Greater
        );
        assert_eq!(
            cmp_strs(&Value::Int(1), &Value::Str(Arc::from("a"))),
            Ordering::Equal
        );
        assert_eq!(
            cmp_str_int_pair(&Value::Int(1), &Value::Int(2)),
            Ordering::Equal
        );
        assert_eq!(
            cmp_str_int_pair(&ints(&[1, 2]), &ints(&[1, 3])),
            Ordering::Equal
        );
        let p = |s: &str, n: &str| {
            Value::Vector(Vector::from_vec(vec![
                Value::Str(Arc::from(s)),
                Value::Str(Arc::from(n)),
            ]))
        };
        assert_eq!(
            cmp_str_int_pair(&p("a", "x"), &p("a", "y")),
            Ordering::Equal
        );
        assert_eq!(
            cmp_int_vectors(&Value::Int(1), &Value::Int(2)),
            Ordering::Equal
        );
        assert_eq!(
            cmp_int_vectors(&ints(&[1, 2]), &ints(&[1, 3])),
            Ordering::Less
        );
        assert_eq!(cmp_int_vectors(&ints(&[1]), &ints(&[1, 0])), Ordering::Less);
        let strs = |s: &str| Value::Vector(Vector::from_vec(vec![Value::Str(Arc::from(s))]));
        assert_eq!(cmp_int_vectors(&strs("a"), &strs("b")), Ordering::Equal);
    }

    /// Keyed tuples sort as the int-vector lane does on vectors of
    /// one length, stably: duplicate keys keep input order (every
    /// item is a distinct vector, told apart by its identity, which
    /// `=` ignores); every other shape falls through.
    #[test]
    fn int_tuples_match_the_vector_lane() {
        let item = |i: usize| ints(&[(i as i64 * 7) % 5, (i as i64 * 3) % 4, i as i64 % 2]);
        let ids = |items: &[Value]| -> Vec<u64> {
            let id = |v: &Value| if let Value::Vector(v) = v { v.id() } else { 0 };
            items.iter().map(id).collect()
        };
        for n in [1usize, 2, 63, 64, 500] {
            let mut keyed: Vec<Value> = (0..n).map(item).collect();
            let mut lane = keyed.clone();
            assert!(sort_int_tuples(&mut keyed));
            lane.sort_by(cmp_int_vectors);
            assert_eq!(keyed, lane, "n={n}");
            assert_eq!(ids(&keyed), ids(&lane), "stable n={n}");
        }
        let long = vec![0i64; MAX_TUPLE + 1];
        for mut items in [
            vec![],
            vec![ints(&[])],
            vec![ints(&long)],
            vec![ints(&[1, 2]), ints(&[1])],
            vec![ints(&[1]), Value::Int(1)],
            vec![
                ints(&[1]),
                Value::Vector(Vector::from_vec(vec![Value::Bool(true)])),
            ],
            vec![Value::Int(1)],
        ] {
            assert!(!sort_int_tuples(&mut items));
        }
    }

    /// The index permutation applies the same stable order as a
    /// direct sort (duplicate keys keep input order), above and
    /// below the in-place threshold.
    #[test]
    fn index_sort_matches_direct_sort() {
        fn pair(word: String, tag: i64) -> Value {
            Value::Vector(Vector::from_vec(vec![
                Value::Str(Arc::from(word)),
                Value::Int(tag),
            ]))
        }
        for n in [0usize, 1, 63, 64, 65, 500] {
            let mut by_index: Vec<Value> = (0..n)
                .map(|i| pair(format!("w{}", (i * 37) % 11), i as i64))
                .collect();
            let mut direct = by_index.clone();
            sort_by_index(&mut by_index, cmp_str_int_pair);
            direct.sort_by(cmp_str_int_pair);
            assert_eq!(by_index, direct, "n={n}");
        }
    }
}

#[cfg(test)]
mod sole_map_walk_tests {
    use super::{Walk, walk_seq};
    use crate::error::NativeError;
    use crate::eval::Evaluator;
    use crate::lazy::{collect_packed, filter_thunk, map_thunk, mapcat_thunk, seq_value};
    use clj_value::{Value, Vector};

    fn source(eval: &mut Evaluator, text: &str) -> Value {
        eval.eval_source(text)
            .expect("evaluates")
            .pop()
            .expect("a value")
    }

    fn ints(xs: &[i64]) -> Value {
        Value::Vector(Vector::from_vec(
            xs.iter().map(|n| Value::Int(*n)).collect(),
        ))
    }

    /// The items a walk visits (stopping after `stop_after`).
    fn walked(eval: &mut Evaluator, coll: Value, stop_after: usize) -> Result<Value, NativeError> {
        let mut out = Vec::new();
        walk_seq(eval, coll, |_, v| {
            out.push(v.clone());
            Ok(if out.len() >= stop_after {
                Walk::Stop
            } else {
                Walk::Continue
            })
        })?;
        Ok(Value::Vector(Vector::from_vec(out)))
    }

    /// #271: a sole unforced `mapcat` (`for` over several bindings) walks
    /// without its cells: realized results splice, lazy ones walk (fused
    /// again when sole), an early stop ends the whole walk, and a
    /// non-seqable result fails as forcing it would.
    #[test]
    fn sole_mapcat_seqs_walk_like_their_cells() {
        let mut eval = crate::ns::boot();
        let shapes = source(
            &mut eval,
            "(fn [x] (case (int (mod x 6)) 0 [x x] 1 (list x) 2 nil 3 (map inc [x]) 4 (cons x (lazy-seq [x])) \"ab\"))",
        );
        let nested = source(&mut eval, "(fn [x] (mapcat (fn [y] [x y]) [1 2]))");
        let same = source(&mut eval, "(fn [x] x)");
        let mut walk = |coll: Value, stop: usize| walked(&mut eval, coll, stop);
        let all = walk(
            mapcat_thunk(shapes.clone(), vec![ints(&[0, 1, 2, 3, 4, 5])]),
            99,
        );
        let want: Vec<Value> = [0, 0, 1, 4, 4, 4]
            .iter()
            .map(|n| Value::Int(*n))
            .chain([Value::Char('a'), Value::Char('b')])
            .collect();
        assert_eq!(
            all.expect("walks"),
            Value::Vector(Vector::from_vec(want.clone()))
        );
        // An early stop inside a result walked through its seq ends it all.
        let stopped = walk(
            mapcat_thunk(shapes.clone(), vec![ints(&[0, 1, 2, 3, 4, 5])]),
            7,
        );
        let first7 = Value::Vector(Vector::from_vec(want[..7].to_vec()));
        assert_eq!(stopped.expect("walks"), first7);
        assert_eq!(
            walk(mapcat_thunk(nested.clone(), vec![ints(&[5, 6])]), 3).expect("walks"),
            ints(&[5, 1, 5])
        );
        assert_eq!(
            walk(mapcat_thunk(nested, vec![ints(&[5, 6])]), 99).expect("walks"),
            ints(&[5, 1, 5, 2, 6, 1, 6, 2])
        );
        assert!(walk(mapcat_thunk(same, vec![ints(&[1])]), 99).is_err());
        let shared = mapcat_thunk(shapes, vec![ints(&[0])]);
        assert_eq!(walk(shared.clone(), 99).expect("walks"), ints(&[0, 0]));
        drop(shared);
    }

    /// #271: a sole unforced `map` seq walks without building its lazy
    /// cells; the items, early stops, and errors are the seq's own.
    #[test]
    fn sole_map_seqs_walk_like_their_cells() {
        let mut eval = crate::ns::boot();
        let inc = source(&mut eval, "inc");
        let add = source(&mut eval, "+");
        let list = source(&mut eval, "'(1 2)");
        let odd = source(&mut eval, "odd?");
        let kw = source(&mut eval, "[:a]");
        let mut walk = |coll: Value, stop: usize| walked(&mut eval, coll, stop).expect("walks");
        // One input: vector chunks, list items, nothing; an early stop.
        assert_eq!(
            walk(map_thunk(inc.clone(), vec![ints(&[1, 2, 3])]), 9),
            ints(&[2, 3, 4])
        );
        assert_eq!(
            walk(map_thunk(inc.clone(), vec![list.clone()]), 9),
            ints(&[2, 3])
        );
        assert_eq!(walk(map_thunk(inc.clone(), vec![ints(&[])]), 9), ints(&[]));
        assert_eq!(
            walk(map_thunk(inc.clone(), vec![ints(&[1, 2, 3])]), 1),
            ints(&[2])
        );
        // Vector inputs: one call per item, the shortest bounds the walk.
        let both = || map_thunk(add.clone(), vec![ints(&[1, 2, 3]), ints(&[10, 20])]);
        assert_eq!(walk(both(), 9), ints(&[11, 22]));
        assert_eq!(walk(both(), 1), ints(&[11]));
        // Not sole: shared, forced, other thunks, a non-vector input among
        // several, a plain list — each walks through the seq itself.
        let shared = map_thunk(inc.clone(), vec![ints(&[1])]);
        assert_eq!(walk(shared.clone(), 9), ints(&[2]));
        drop(shared);
        assert_eq!(
            walk(filter_thunk(odd, ints(&[1, 2, 3]), false), 9),
            ints(&[1, 3])
        );
        assert_eq!(
            walk(map_thunk(add.clone(), vec![ints(&[1, 2]), list.clone()]), 9),
            ints(&[2, 4])
        );
        assert_eq!(walk(list.clone(), 9), ints(&[1, 2]));
        let forced = map_thunk(inc.clone(), vec![ints(&[1])]);
        seq_value(&mut eval, &forced).expect("forces");
        assert_eq!(walked(&mut eval, forced, 9).expect("walks"), ints(&[2]));
        // The map fn's errors and the visitor's surface.
        assert!(walked(&mut eval, map_thunk(inc.clone(), vec![kw]), 9).is_err());
        let mut calls = 0;
        let failed = walk_seq(
            &mut eval,
            map_thunk(add.clone(), vec![ints(&[1, 2]), ints(&[3, 4])]),
            |_, _| {
                calls += 1;
                Err(NativeError::arity("visit", 0))
            },
        );
        assert!(failed.is_err() && calls == 1);
        // `collect_packed` (`mapv`) takes the same walk.
        let two = collect_packed(
            &mut eval,
            map_thunk(add, vec![ints(&[1, 2]), ints(&[3, 4])]),
        );
        assert_eq!(Value::Vector(two.expect("collects")), ints(&[4, 6]));
        let one = collect_packed(&mut eval, map_thunk(inc, vec![ints(&[5])]));
        assert_eq!(Value::Vector(one.expect("collects")), ints(&[6]));
    }

    /// #271: sole `filter`, `remove`, `take`, `concat`, `repeat`, `range`,
    /// 2-vector `map`/`mapv`, `count` fusion, and `Prepared` double arith.
    #[test]
    fn sole_combinators_walk_like_their_cells() {
        let mut eval = crate::ns::boot();
        let cases = [
            ("(vec (map inc (range 5)))", "[1 2 3 4 5]"),
            ("(vec (map inc (range 0)))", "[]"),
            ("(some #{3} (map inc (range 5)))", "3"),
            ("(some #{2} (map inc (list 1 2 3)))", "2"),
            ("(vec (map :a [{:a 1} {:a 2}]))", "[1 2]"),
            ("(vec (map #'inc [1 2]))", "[2 3]"),
            ("(vec (map + [] [1 2]))", "[]"),
            ("(vec (map + [1 2] [10 20] [100 200]))", "[111 222]"),
            ("(some #{111} (map + [1 2] [10 20] [100 200]))", "111"),
            ("(vec (map {:a 1 :b 2} [:a :c] [9 8]))", "[1 8]"),
            ("(some #{1} (map {:a 1 :b 2} [:a :b] [9 8]))", "1"),
            ("(vec (filter even? [1 2 3 4]))", "[2 4]"),
            ("(vec (filter even? []))", "[]"),
            ("(some #{2} (filter even? [1 2 3 4]))", "2"),
            ("(vec (remove even? (range 5)))", "[1 3]"),
            ("(vec (remove even? (range 0)))", "[]"),
            ("(some #{1} (remove even? (range 5)))", "1"),
            ("(vec (filter odd? (list 1 2 3 4)))", "[1 3]"),
            ("(some #{1} (filter odd? (list 1 2 3 4)))", "1"),
            ("(vec (filter odd? (drop 1 (range 6))))", "[1 3 5]"),
            ("(some #{3} (filter odd? (drop 1 (range 6))))", "3"),
            ("(vec (filter odd? (list)))", "[]"),
            ("(vec (take 0 [1 2]))", "[]"),
            ("(vec (take 3 (repeat 7)))", "[7 7 7]"),
            ("(vec (take 2 (repeat 5 7)))", "[7 7]"),
            (
                "(vec (concat [1] (repeat 2 0.0) (subvec [10 20 30] 1 3) (range 2)))",
                "[1 0.0 0.0 20 30 0 1]",
            ),
            (
                "(vec (concat (concat [1] [2]) (concat [3] [4]) [5]))",
                "[1 2 3 4 5]",
            ),
            ("(vec (concat (concat [1] [2])))", "[1 2]"),
            (
                "(let [s (mapcat identity [(concat (concat [1] [2]) [3] [4])])] [(vec s) (vec s)])",
                "[[1 2 3 4] [1 2 3 4]]",
            ),
            ("(some #{2} (concat [1 2] [3 4]))", "2"),
            ("(count (filter #(= % 2) [1 2 3 2]))", "2"),
            ("(count (remove odd? (range 6)))", "3"),
            ("(count (take 4 (concat [1 2] (repeat 9))))", "4"),
            ("(vec (drop 1 [1 2 3]))", "[2 3]"),
            ("(mapv + [] (range 3))", "[]"),
            ("(mapv + [1 2] [3 4])", "[4 6]"),
            ("(mapv + [1 2] (map inc [10 20 30]))", "[12 23]"),
            ("(reduce + 0.0 [1.5 2.5])", "4.0"),
            ("(reduce + 0.0 [1 2])", "3.0"),
            ("(reduce + 1 [2.5])", "3.5"),
            ("(mapv inc [1.5 2.5])", "[2.5 3.5]"),
            ("(mapv dec [2.5 3.5])", "[1.5 2.5]"),
        ];
        for (expr, want) in cases {
            let got = source(&mut eval, expr);
            let exp = source(&mut eval, want);
            assert_eq!(got, exp, "expr={expr}");
        }
        // Unfused pending thunk (drop) hits the `_ => None` arm in sole_thunk_parts.
        let dropped = source(&mut eval, "(drop 1 [1 2 3])");
        assert_eq!(walked(&mut eval, dropped, 9).expect("walks"), ints(&[2, 3]));
    }
}
