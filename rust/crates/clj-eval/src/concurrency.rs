// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! S6A concurrency natives: atoms (`atom`, `deref`, `swap!`, `reset!`,
//! `compare-and-set!`, `add-watch`/`remove-watch`), delays (`force`,
//! `realized?` — `delay` itself is a `core.clj` macro over the
//! `delay*` evaluator form, mirroring `lazy-seq*`; `memoize` is a
//! `core.clj` port). Oracle: `/tmp/s6a-probe*.clj`; rules:
//! `docs/spec/t1174/concurrency-contract.md`, `docs/spec/t1174/s6-pins.md` P1/P2.
//!
//! S6B adds the first threads: `future-call` (plus the `future`
//! macro in `core.clj`), `future?`/`future-done?`/`future-cancel`,
//! `promise`/`deliver`, and the `deref` timeout arity (oracles:
//! `/tmp/s6b-probe*.clj`; pins P3/P4).
//!
//! S6C adds agents: `agent` (state + `:meta`/`:validator`/
//! `:error-handler`/`:error-mode`), `send` (fixed pool) / `send-off`
//! (unbounded pool) / `send-via` (custom executors since fence 3c
//! — the `(executor)` kind; nil wedges, like the JVM),
//! `await`/`await-for` (barrier rendezvous over the `send` pool,
//! like the JVM's `count-down` — stuck barriers hang, like the
//! JVM), `agent-error`, `restart-agent`, and `shutdown-agents`
//! (returns at once; the exit join drains). Per-agent FIFO ordering
//! comes from
//! the cell queue ([`Agent::enqueue`](clj_value::Agent::enqueue)):
//! nested sends from an action run after it (no self-deadlock).
//! Oracles: `/tmp/s6c-probe*.clj`; rules:
//! `docs/spec/t1174/concurrency-contract.md`, `docs/spec/t1174/s6-pins.md` P5.
//!
//! S6D adds `set-error-handler!`/`set-error-mode!` and the `locking`
//! monitor (per-object striped reentrant locks since fence 3b —
//! one global lock before; oracles: `/tmp/s6d-probe*.clj`; pins P6).
//!
//! S10 adds volatile cells (`volatile!`, `volatile?`, `vreset!` —
//! `vswap!` is a builtin macro in `builtin_expand.rs`), taps
//! (`add-tap`/`remove-tap`/`tap>` over one daemon dispatcher —
//! `tap->` is a `core.clj` one-liner), and the executor vars
//! (`set-agent-send-executor!`/`set-agent-send-off-executor!`,
//! installed since gap-96 — each `send`/`send-off`/`future-call`
//! reads its slot, like the JVM's volatile pool fields). Oracle:
//! `docs/spec/zero-oos-s10-cells/probes/`; rules: the S10 specification.
//! Gap-96 oracles: `docs/spec/gap-96/`.
//!
//! Publish discipline: validators run BEFORE publishing (vetoes and
//! `f` failures leave the state untouched and fire no watches);
//! watches fire AFTER publishing, lock-free, even when the value is
//! unchanged (only a lost `compare-and-set!` fires nothing). The cell
//! lock never spans a `swap!` fn/validator/watch call, so watches may
//! publish again.
//!
//! Threading (D1): one `std::thread` per future over a forked
//! evaluator (shared lineage registry, conveyed bindings — see
//! [`Evaluator::fork_for_thread`](crate::eval::Evaluator::fork_for_thread)).

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use clj_value::{
    Agent, AgentAction, AgentPool, Atom, Delay, DelayState, ErrorMode, ExecTarget, Executor,
    Future, FutureOutcome, FutureState, Keyword, Map, PrintOpts, Promise, QueuedAction, Ref,
    Symbol, ThrowClass, Throwable, Value, Var, Vector, Volatile, new_map, pr_to_string,
};

use crate::core::{cce_err, is_ifn};
use crate::error::{NativeError, Signal, internal_throwable};
use crate::eval::Evaluator;
use crate::ext::{DisplayName, FastArith, NativeFn, NativeTarget};
use crate::lazy::as_pending;
use crate::ns::{NativeFnPtr, check_arity, npe, signal_to_native, str_of};
use crate::vars::check_min_arity;

/// `deref` of nil: the JVM derefs through `Future`, so a nil
/// receiver is this NPE (shared with `libs_set`, which reads
/// `*loaded-libs*` exactly like `@`).
pub(crate) const DEREF_NIL: &str =
    "Cannot invoke \"java.util.concurrent.Future.get()\" because \"fut\" is null";

/// `Invalid reference state` (every validator veto, JVM `ARef`).
fn invalid_reference_state() -> NativeError {
    NativeError::new(
        ThrowClass::IllegalStateException,
        "Invalid reference state".to_owned(),
    )
}

#[cfg(test)]
mod float_timeout_tests {
    use super::timeout_millis;
    use clj_value::Value;

    #[test]
    fn float_deref_timeout_truncates_milliseconds() {
        assert_eq!(timeout_millis(&Value::Float(3.75)).unwrap(), 3);
    }
}

/// An `IAtom` receiver with a fixed nil shape (`reset!`,
/// `compare-and-set!`): nil trips the call-shape NPE, anything else
/// non-atom the `IAtom` cast.
fn as_atom_fixed(v: &Value, nil_message: &str) -> Result<Atom, NativeError> {
    match v {
        Value::Atom(a) => Ok(a.clone()),
        Value::Nil => Err(npe(nil_message)),
        other => Err(cce_err(other, "clojure.lang.IAtom")),
    }
}

/// An `IRef` receiver (atoms in S6A, agents in S6C, refs in S19).
enum WatchedRef {
    Atom(Atom),
    Agent(Agent),
    Ref(Ref),
}

/// The `IRef` receiver: nil trips the call-shape NPE, anything else
/// non-atom non-agent non-ref the `IRef` cast.
fn as_iref(v: &Value, nil_message: &str) -> Result<WatchedRef, NativeError> {
    match v {
        Value::Atom(a) => Ok(WatchedRef::Atom(a.clone())),
        Value::Agent(a) => Ok(WatchedRef::Agent(a.clone())),
        Value::Ref(r) => Ok(WatchedRef::Ref(r.clone())),
        Value::Nil => Err(npe(nil_message)),
        other => Err(cce_err(other, "clojure.lang.IRef")),
    }
}

/// The `atom` options as a map (`(apply hash-map options)`:
/// dup-last-wins, unknown keys ignored by the installers below).
/// Shared with S19's `ref` (same shapes, same texts).
pub(crate) fn atom_options(args: &[Value]) -> Result<Map, NativeError> {
    if args.len() % 2 == 1 {
        let last = args.last().unwrap_or(&Value::Nil);
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            format!("No value supplied for key: {}", str_of(last)),
        ));
    }
    let mut out = new_map();
    for pair in args.chunks(2) {
        out = out.insert(pair[0].clone(), pair[1].clone());
    }
    Ok(out)
}

/// Install `:meta`/`:validator` on a fresh atom (`setup-reference`:
/// meta first, then the validator — which runs over the initial
/// value, so a vetoing ctor throws). Falsy options never install.
fn install_atom_options(eval: &mut Evaluator, atom: &Atom, opts: &Map) -> Result<(), NativeError> {
    let meta_key = Value::Keyword(Keyword::new(None, "meta"));
    if let Some(m) = opts.get(&meta_key).filter(|m| m.is_truthy()) {
        match m {
            Value::Map(mm) => atom.lock().meta = Some(mm.clone()),
            _ => return Err(cce_err(m, "clojure.lang.IPersistentMap")),
        }
    }
    let validator_key = Value::Keyword(Keyword::new(None, "validator"));
    if let Some(f) = opts.get(&validator_key) {
        if !f.is_truthy() {
            return Ok(());
        }
        if !is_ifn(f) {
            return Err(cce_err(f, "clojure.lang.IFn"));
        }
        let initial = atom.lock().value.clone();
        validate_new(eval, f, &initial)?;
        atom.lock().validator = Some(f.clone());
    }
    Ok(())
}

fn native_atom(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/atom", args, 1)?;
    let opts = atom_options(&args[1..])?;
    let atom = Atom::new(args[0].clone());
    install_atom_options(eval, &atom, &opts)?;
    Ok(Value::Atom(atom))
}

/// Run an atom validator over a candidate value: a falsy verdict
/// vetoes with `Invalid reference state`; a throwing validator
/// propagates `RuntimeException`s/`Error`s as-is and wraps checked
/// failures the same way (JVM `ARef.validate`). Shared with S19's
/// ref construction and commit validation.
pub(crate) fn validate_new(
    eval: &mut Evaluator,
    validator: &Value,
    candidate: &Value,
) -> Result<(), NativeError> {
    validation_outcome(eval.call(validator, std::slice::from_ref(candidate)))
}

/// Map a validator call's outcome to its verdict (a falsy verdict
/// vetoes; anything but a throw funnels through the shared signal
/// mapping — `recur` cannot reach here, the analyzer cages it).
fn validation_outcome(out: Result<Value, Signal>) -> Result<(), NativeError> {
    match out {
        Ok(v) => {
            if v.is_truthy() {
                Ok(())
            } else {
                Err(invalid_reference_state())
            }
        }
        Err(Signal::Throw(t)) => Err(validate_throw(t)),
        Err(other) => Err(signal_to_native(other)),
    }
}

/// A validator's own failure: checked exceptions (`Exception`,
/// `IOException` and its `FileNotFoundException` child — the only
/// checked classes this runtime throws) wrap with the cause;
/// everything else propagates (JVM `ARef.validate` catch order).
fn validate_throw(t: Throwable) -> NativeError {
    if matches!(
        t.class,
        ThrowClass::Exception | ThrowClass::IOException | ThrowClass::FileNotFoundException
    ) {
        let mut err = invalid_reference_state();
        err.cause = Some(t);
        err
    } else {
        signal_to_native(Signal::Throw(t))
    }
}

/// Fire an atom's watches as `[key ref old new]` (map order, like
/// the JVM's unspecified order; nil fns are stored but skipped,
/// like the JVM's `notifyWatches` null check). Runs after
/// publishing, lock-free, so watches may publish again.
fn fire_watches(
    eval: &mut Evaluator,
    atom: &Atom,
    old: &Value,
    new: &Value,
    watches: &Map,
) -> Result<(), NativeError> {
    let reference = Value::Atom(atom.clone());
    for (k, f) in watches.iter() {
        if matches!(f, Value::Nil) {
            continue;
        }
        let args = [k.clone(), reference.clone(), old.clone(), new.clone()];
        eval.call(f, &args).map_err(signal_to_native)?;
    }
    Ok(())
}

/// Publish `new` iff the stored reference is still `old`, as
/// `AtomicReference.compareAndSet` does. Success snapshots the watches
/// (fired by the caller, lock-free); `None` retries the `swap!` loop.
fn try_publish(atom: &Atom, old: &Value, new: &Value) -> Option<(Map, Value)> {
    let mut state = atom.lock();
    if !crate::classemu::identical_values(&state.value, old) {
        return None;
    }
    let published = clj_value::box_atom_value(new.clone());
    state.value = published.clone();
    Some((state.watches.clone(), published))
}

/// The `swap!` CAS loop: apply `f`, validate, publish iff the state
/// is unchanged (else retry — `f` published meanwhile). Validation
/// vetoes and `f` failures leave the state untouched and fire no
/// watches. Answers `[old new]` (callers take what they return).
fn swap_loop(
    eval: &mut Evaluator,
    atom: &Atom,
    f: &Value,
    extra: &[Value],
) -> Result<(Value, Value), NativeError> {
    loop {
        let old = atom.lock().value.clone();
        let mut f_args = Vec::with_capacity(extra.len() + 1);
        f_args.push(old.clone());
        f_args.extend(extra.iter().cloned());
        let new = eval.call(f, &f_args).map_err(signal_to_native)?;
        let validator = atom.lock().validator.clone();
        if let Some(vf) = validator {
            validate_new(eval, &vf, &new)?;
        }
        if let Some((watches, published)) = try_publish(atom, &old, &new) {
            fire_watches(eval, atom, &old, &published, &watches)?;
            return Ok((old, published));
        }
    }
}

/// The `IAtom.swap` overload name for the nil-receiver NPE (the JVM
/// dispatches 2/3/4/5+-arg calls to distinct overloads).
fn swap_nil_message(argc: usize) -> String {
    let sig = match argc {
        2 => "clojure.lang.IAtom.swap(clojure.lang.IFn)",
        3 => "clojure.lang.IAtom.swap(clojure.lang.IFn, Object)",
        4 => "clojure.lang.IAtom.swap(clojure.lang.IFn, Object, Object)",
        _ => "clojure.lang.IAtom.swap(clojure.lang.IFn, Object, Object, clojure.lang.ISeq)",
    };
    format!("Cannot invoke \"{sig}\" because \"atom\" is null")
}

/// The `swap!` fn: nil trips the call-shape NPE (`invoke` arities,
/// `applyTo` past 4 args), non-`IFn`s the cast.
fn check_swap_fn(f: &Value, argc: usize) -> Result<(), NativeError> {
    if matches!(f, Value::Nil) {
        let sig = match argc {
            2 => "clojure.lang.IFn.invoke(Object)",
            3 => "clojure.lang.IFn.invoke(Object, Object)",
            4 => "clojure.lang.IFn.invoke(Object, Object, Object)",
            _ => "clojure.lang.IFn.applyTo(clojure.lang.ISeq)",
        };
        return Err(npe(&format!(
            "Cannot invoke \"{sig}\" because \"f\" is null"
        )));
    }
    if !is_ifn(f) {
        return Err(cce_err(f, "clojure.lang.IFn"));
    }
    Ok(())
}

fn native_swap(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/swap!", args, 2)?;
    let atom = match &args[0] {
        Value::Atom(a) => a.clone(),
        Value::Nil => return Err(npe(&swap_nil_message(args.len()))),
        other => return Err(cce_err(other, "clojure.lang.IAtom")),
    };
    check_swap_fn(&args[1], args.len())?;
    {
        let mut state = atom.lock();
        if state.validator.is_none() && state.watches.is_empty() {
            if let Some(new) =
                crate::vm_ops::try_swap_in_place(&mut state.value, &args[1], &args[2..], true)
            {
                let new = clj_value::box_atom_value(new);
                state.value = new.clone();
                return Ok(new);
            }
        }
    }
    swap_loop(eval, &atom, &args[1], &args[2..]).map(|(_, new)| new)
}

fn native_reset(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/reset!", args, &[2])?;
    let atom = as_atom_fixed(
        &args[0],
        "Cannot invoke \"clojure.lang.IAtom.reset(Object)\" because \"atom\" is null",
    )?;
    if let Some(vf) = atom.lock().validator.clone() {
        validate_new(eval, &vf, &args[1])?;
    }
    let (old, new, watches) = {
        let mut state = atom.lock();
        if state.watches.is_empty() {
            if let Some(new) =
                clj_value::reset_atom_scalar_if_unique(&mut state.value, args[1].clone())
            {
                return Ok(new);
            }
        }
        let new = clj_value::box_atom_value(args[1].clone());
        let old = std::mem::replace(&mut state.value, new.clone());
        (old, new, state.watches.clone())
    };
    fire_watches(eval, &atom, &old, &new, &watches)?;
    Ok(new)
}

fn native_cas(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/compare-and-set!", args, &[3])?;
    let atom = as_atom_fixed(
        &args[0],
        "Cannot invoke \"clojure.lang.IAtom.compareAndSet(Object, Object)\" because \"atom\" is null",
    )?;
    // Validates BEFORE comparing (even on mismatch — probed).
    if let Some(vf) = atom.lock().validator.clone() {
        validate_new(eval, &vf, &args[2])?;
    }
    // Reference comparison (fence 4a): the JVM's
    // `AtomicReference.compareAndSet` is `==`, so the port
    // compares through `identical?` — a distinct-but-equal box
    // (an uncached long, a fresh string, a fresh big number)
    // misses, exactly like the JVM.
    let outcome = {
        let mut state = atom.lock();
        if crate::classemu::identical_values(&state.value, &args[1]) {
            let new = clj_value::box_atom_value(args[2].clone());
            let old = std::mem::replace(&mut state.value, new.clone());
            Some((old, new, state.watches.clone()))
        } else {
            None
        }
    };
    match outcome {
        Some((old, new, watches)) => {
            fire_watches(eval, &atom, &old, &new, &watches)?;
            Ok(Value::Bool(true))
        }
        None => Ok(Value::Bool(false)),
    }
}

fn native_add_watch(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/add-watch", args, &[3])?;
    let target = as_iref(
        &args[0],
        "Cannot invoke \"clojure.lang.IRef.addWatch(Object, clojure.lang.IFn)\" because \"reference\" is null",
    )?;
    // Nil fns install (stored, never fired); other non-`IFn`s fail
    // the cast.
    if !matches!(&args[2], Value::Nil) && !is_ifn(&args[2]) {
        return Err(cce_err(&args[2], "clojure.lang.IFn"));
    }
    // Both fns return the ref itself.
    match target {
        WatchedRef::Atom(atom) => {
            {
                let mut state = atom.lock();
                state.watches = state
                    .watches
                    .clone()
                    .insert(args[1].clone(), args[2].clone());
            }
            Ok(Value::Atom(atom))
        }
        WatchedRef::Agent(agent) => {
            {
                let mut inner = agent.lock();
                inner.watches = inner
                    .watches
                    .clone()
                    .insert(args[1].clone(), args[2].clone());
            }
            Ok(Value::Agent(agent))
        }
        WatchedRef::Ref(reff) => {
            {
                let mut state = reff.lock();
                state.watches = state
                    .watches
                    .clone()
                    .insert(args[1].clone(), args[2].clone());
            }
            Ok(Value::Ref(reff))
        }
    }
}

fn native_remove_watch(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/remove-watch", args, &[2])?;
    let target = as_iref(
        &args[0],
        "Cannot invoke \"clojure.lang.IRef.removeWatch(Object)\" because \"reference\" is null",
    )?;
    match target {
        WatchedRef::Atom(atom) => {
            {
                let mut state = atom.lock();
                state.watches = state.watches.clone().without(&args[1]);
            }
            Ok(Value::Atom(atom))
        }
        WatchedRef::Agent(agent) => {
            {
                let mut inner = agent.lock();
                inner.watches = inner.watches.clone().without(&args[1]);
            }
            Ok(Value::Agent(agent))
        }
        WatchedRef::Ref(reff) => {
            {
                let mut state = reff.lock();
                state.watches = state.watches.clone().without(&args[1]);
            }
            Ok(Value::Ref(reff))
        }
    }
}

/// A taken delay: either the cached outcome or the fn to run (the
/// cell now reads `Forcing` owned by this thread, so a re-entrant
/// force throws the JVM's empty-message `StackOverflowError`
/// instead of recursing while fellow threads wait).
enum DelayTake {
    Done(Result<Value, Signal>),
    Thunk(Value),
}

/// Take a delay's cached outcome or its pending fn (leaving
/// `Forcing` behind; cached states restore themselves). A force
/// owned by a fellow thread blocks on the cell condvar until it
/// settles, then shares the outcome (like the JVM's synchronized
/// force); only same-thread re-entry errors (with the JVM's
/// empty-message `StackOverflowError`, #200).
fn take_delay_thunk(eval: &mut Evaluator, delay: &Delay) -> DelayTake {
    let mut state = delay.lock();
    loop {
        let fellow_forcing = match &*state {
            DelayState::Forcing(owner) => *owner != thread::current().id(),
            _ => false,
        };
        if !fellow_forcing {
            break;
        }
        state = delay.wait_for_settle(state);
    }
    let me = thread::current().id();
    match std::mem::replace(&mut *state, DelayState::Forcing(me)) {
        DelayState::Realized(v) => {
            *state = DelayState::Realized(v.clone());
            DelayTake::Done(Ok(v))
        }
        DelayState::Failed(t) => {
            *state = DelayState::Failed(t.clone());
            DelayTake::Done(Err(Signal::Throw(t)))
        }
        DelayState::Forcing(owner) => {
            debug_assert_eq!(owner, me, "a fellow force waits above");
            *state = DelayState::Forcing(owner);
            // #200: the JVM recurses into `StackOverflowError` here;
            // the port raises its empty-message shape directly (real
            // recursion would abort the Rust process).
            DelayTake::Done(Err(eval.throw(NativeError::new(
                ThrowClass::StackOverflowError,
                String::new(),
            ))))
        }
        DelayState::Pending(f) => DelayTake::Thunk(f),
    }
}

/// Run a taken thunk and cache the outcome — values AND failures
/// (throwing still realizes; the same failure rethrows on every
/// later force, never re-running).
fn finish_delay_force(eval: &mut Evaluator, delay: &Delay, thunk: Value) -> Result<Value, Signal> {
    delay_outcome(eval.call(&thunk, &[]), delay, thunk)
}

/// Cache a taken thunk's outcome — values AND failures (throwing
/// still realizes; a `recur`, which the analyzer rejects, restores
/// the thunk so a retry re-runs).
fn delay_outcome(out: Result<Value, Signal>, delay: &Delay, thunk: Value) -> Result<Value, Signal> {
    match out {
        Ok(v) => {
            *delay.lock() = DelayState::Realized(v.clone());
            delay.notify_settled();
            Ok(v)
        }
        Err(Signal::Throw(t)) => {
            *delay.lock() = DelayState::Failed(t.clone());
            delay.notify_settled();
            Err(Signal::Throw(t))
        }
        Err(other) => {
            *delay.lock() = DelayState::Pending(thunk);
            delay.notify_settled();
            Err(other)
        }
    }
}

/// Force a delay to its cached-or-fresh value (failures cache and
/// rethrow the same failure).
fn force_delay(eval: &mut Evaluator, delay: &Delay) -> Result<Value, Signal> {
    match take_delay_thunk(eval, delay) {
        DelayTake::Done(outcome) => outcome,
        DelayTake::Thunk(thunk) => finish_delay_force(eval, delay, thunk),
    }
}

fn native_deref(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/deref", args, &[1, 3])?;
    if args.len() == 3 {
        return deref_timeout(&args[0], &args[1], &args[2]);
    }
    match &args[0] {
        Value::Atom(a) => Ok(a.lock().value.clone()),
        Value::Agent(a) => Ok(a.lock().value.clone()),
        Value::Volatile(v) => Ok(v.lock().clone()),
        Value::Ref(r) => Ok(crate::stm::tx_deref(eval, r)),
        Value::Delay(d) => force_delay(eval, d).map_err(signal_to_native),
        Value::Future(f) => future_outcome(&f.get()),
        Value::Promise(p) => Ok(p.get()),
        Value::Var(v) => {
            eval.force_lazy(v.id);
            Ok(eval.deref_var(v.id, &v.sym))
        }
        Value::Nil => Err(npe(DEREF_NIL)),
        other => Err(cce_err(other, "java.util.concurrent.Future")),
    }
}

/// A settled future as a `deref` result: values pass through,
/// cached failures rethrow — freshly wrapped per `deref` over the
/// cached cause — and cancellations throw `CancellationException`.
fn future_outcome(state: &FutureState) -> Result<Value, NativeError> {
    match state {
        FutureState::Done(FutureOutcome::Value(v)) => Ok(v.clone()),
        FutureState::Done(FutureOutcome::Failed(t)) => Err(execution_wrap(t)),
        FutureState::Cancelled => Err(cancelled()),
        // The cell only settles settled states (waiters loop on pending).
        FutureState::Pending => unreachable!("deref of an unsettled future"),
    }
}

/// A fresh `ExecutionException` over a cached cause (the JVM's
/// `FutureTask.get` constructs one per call: wrappers are never
/// `identical?`, their causes always are). The message is the
/// cause's `toString`; the cause chain survives for `ex-cause`.
fn execution_wrap(cause: &Throwable) -> NativeError {
    let mut err = NativeError::new(ThrowClass::ExecutionException, throwable_string(cause));
    err.cause = Some(cause.clone());
    err
}

/// `Throwable.toString`: `Class`, or `Class: message` — except
/// `ExceptionInfo`, which appends its data map (`ExceptionInfo.java`
/// renders `"clojure.lang.ExceptionInfo: " + getMessage() + " " +
/// data`; a nil message prints `null`, a nil data the empty map).
fn throwable_string(t: &Throwable) -> String {
    let class = t.class.jvm_name();
    if t.class == ThrowClass::ExceptionInfo {
        let message = t.message.as_deref().unwrap_or("null");
        let data = t
            .data
            .as_deref()
            .map_or_else(|| "{}".to_owned(), |d| pr_to_string(d, &PrintOpts::pr()));
        return format!("{class}: {message} {data}");
    }
    match &t.message {
        Some(m) => format!("{class}: {m}"),
        None => class.to_owned(),
    }
}

/// A cancelled future's `deref` failure: `CancellationException`
/// with no message (`ex-message` → nil, like the JVM's no-arg
/// throw — any arity, even with a timeout value).
fn cancelled() -> NativeError {
    NativeError::new(ThrowClass::CancellationException, String::new())
}

/// The 3-arity `deref`: `IBlockingDeref`s (futures and promises)
/// wait up to the timeout; everything else runs `deref-future`,
/// whose `Future` checkcast fails BEFORE the timeout converts
/// (atoms, delays, vars, and the rest never reach the timeout).
fn deref_timeout(
    ref_v: &Value,
    timeout_ms: &Value,
    timeout_val: &Value,
) -> Result<Value, NativeError> {
    match ref_v {
        Value::Future(f) => {
            let timeout = Duration::from_millis(timeout_millis(timeout_ms)?);
            match f.get_timeout(timeout) {
                Some(state) => future_outcome(&state),
                None => Ok(timeout_val.clone()),
            }
        }
        Value::Promise(p) => {
            let timeout = Duration::from_millis(timeout_millis(timeout_ms)?);
            Ok(p.get_timeout(timeout)
                .unwrap_or_else(|| timeout_val.clone()))
        }
        Value::Nil => Err(npe(
            "Cannot invoke \"java.util.concurrent.Future.get(long, java.util.concurrent.TimeUnit)\" because \"fut\" is null",
        )),
        other => Err(cce_err(other, "java.util.concurrent.Future")),
    }
}

/// A `deref` timeout in milliseconds: `Int` as-is, `Double`
/// truncated like `(long) doubleValue` (NaN is zero, infinities
/// saturate, negatives wait nothing). `nil` trips the `Number`
/// NPE; anything else non-numeric fails the `Number` cast (even
/// characters — the `.get` conversion has no `Character` branch).
fn timeout_millis(v: &Value) -> Result<u64, NativeError> {
    match v {
        Value::Int(n) => Ok(u64::try_from(*n).unwrap_or(0)),
        Value::Double(d) => Ok(u64::try_from(*d as i64).unwrap_or(0)),
        Value::Float(f) => Ok(u64::try_from(*f as i64).unwrap_or(0)),
        Value::Nil => Err(npe(
            "Cannot invoke \"java.lang.Number.doubleValue()\" because \"x\" is null",
        )),
        other => Err(cce_err(other, "java.lang.Number")),
    }
}

fn native_realized(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/realized?", args, &[1])?;
    match &args[0] {
        Value::Delay(d) => Ok(Value::Bool(d.is_realized())),
        Value::Future(f) => Ok(Value::Bool(f.is_done())),
        Value::Promise(p) => Ok(Value::Bool(p.is_realized())),
        Value::Nil => Err(npe(
            "Cannot invoke \"clojure.lang.IPending.isRealized()\" because \"x\" is null",
        )),
        other => {
            if let Some(p) = as_pending(other) {
                return Ok(Value::Bool(p.is_realized()));
            }
            Err(cce_err(other, "clojure.lang.IPending"))
        }
    }
}

/// A thread-spawn failure (the OS refused a new thread — the
/// JVM's `unable to create native thread`, untriggerable under
/// test; pinned by direct call).
fn spawn_failed() -> NativeError {
    NativeError::new(
        ThrowClass::RuntimeException,
        "unable to create native thread".to_owned(),
    )
}

/// Map a thread/executor spawn outcome onto [`spawn_failed`].
pub(crate) fn check_spawn<T>(res: std::io::Result<T>) -> Result<T, NativeError> {
    match res {
        Ok(val) => Ok(val),
        Err(_) => Err(spawn_failed()),
    }
}

/// Spawn a named worker thread or map OS refusal via [`check_spawn`].
pub(crate) fn spawn_named<F>(name: String, f: F) -> Result<JoinHandle<()>, NativeError>
where
    F: FnOnce() + Send + 'static,
{
    check_spawn(thread::Builder::new().name(name).spawn(f))
}

/// `future-call`: convey the calling thread's bindings onto a forked
/// evaluator and run the zero-arg fn — on the installed solo
/// executor when set (read per call, like the JVM's `.submit`
/// over the solo field), else on its own thread. The fn is
/// never validated eagerly (like the JVM's `binding-conveyor-fn`
/// wrap: a non-function fails inside the body, surfacing as the
/// future's cached failure).
fn native_future_call(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/future-call", args, &[1])?;
    match eval.agent_target_for(AgentPool::SendOff) {
        ExecTarget::Custom(ex) => future_via_executor(eval, &args[0], &ex),
        ExecTarget::Nil => Err(npe(FUTURE_SOLO_NPE)),
        ExecTarget::Pool => future_on_thread(eval, &args[0]),
    }
}

/// `future-call` over the unset solo field: one thread per future
/// (the unbounded default pool). Post-shutdown submits reject
/// like the JVM's pool `execute` (T1192 FX1); the message is
/// port-fixed — the JVM's embeds pool identity.
fn future_on_thread(eval: &mut Evaluator, f: &Value) -> Result<Value, NativeError> {
    if eval.agent_system_shutdown() {
        return Err(NativeError::new(
            ThrowClass::RejectedExecutionException,
            "future rejected after shutdown".to_owned(),
        ));
    }
    let future = Future::new();
    let cell = future.clone();
    let child = eval.fork_for_thread(eval.clone_bindings());
    let f = f.clone();
    let name = format!("clj-future-{}", future.id());
    let handle = spawn_named(name, move || run_future_body(child, f, cell))?;
    eval.push_future_thread(handle);
    Ok(Value::Future(future))
}

/// `future-call` onto the installed solo executor (gap-96): the
/// body queues on the custom pool (probed `r-future`,
/// `s-fresh-future`); a shut pool rejects with the port-fixed
/// `RejectedExecutionException` (probed `s-post-future`).
fn future_via_executor(
    eval: &mut Evaluator,
    f: &Value,
    ex: &Executor,
) -> Result<Value, NativeError> {
    let future = Future::new();
    let cell = future.clone();
    let child = eval.fork_for_thread(eval.clone_bindings());
    let f = f.clone();
    if ex.submit(Box::new(move || run_future_body(child, f, cell))) {
        Ok(Value::Future(future))
    } else {
        Err(NativeError::new(
            ThrowClass::RejectedExecutionException,
            "future rejected after shutdown".to_owned(),
        ))
    }
}

/// A future body's whole thread: call the zero-arg fn (bindings
/// already conveyed), publishing the value or caching the failure.
/// A Rust panic becomes an `Error` failure and an escaping `recur`
/// an internal `Error` (both unreachable in practice — the
/// analyzer cages every `recur` — but waiters must always settle,
/// never hang).
fn run_future_body(mut child: Evaluator, f: Value, future: Future) {
    let outcome = future_body_outcome(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| child.call(&f, &[]))),
        &mut child,
    );
    // A cancellation wins over this late result (like `FutureTask`
    // after `cancel`).
    future.complete(outcome);
}

/// Map a caught future-body outcome to its published outcome (the
/// `Recur` arm is defense in depth — the analyzer cages every
/// `recur` inside its loop/fn).
fn future_body_outcome(
    out: Result<Result<Value, Signal>, Box<dyn std::any::Any + Send>>,
    child: &mut Evaluator,
) -> FutureOutcome {
    match out {
        Ok(Ok(v)) => FutureOutcome::Value(v),
        Ok(Err(Signal::Throw(t))) => FutureOutcome::Failed(t),
        Ok(Err(Signal::Recur(_))) => {
            FutureOutcome::Failed(error_throwable(child, "recur escaped its loop or fn"))
        }
        Err(panicked) => FutureOutcome::Failed(error_throwable(
            child,
            &panic_message(&panicked, "future body panicked"),
        )),
    }
}

/// An `Error` throwable stamped from the shared identity sequence
/// (a VM-level body failure, never a user value).
fn error_throwable(child: &mut Evaluator, message: &str) -> Throwable {
    Throwable {
        id: child.next_id(),
        class: ThrowClass::Error,
        message: Some(Arc::from(message)),
        data: None,
        cause: None,
    }
}

/// A Rust panic's message, best-effort (`&str`/`String` payloads,
/// else a fixed tag — panics are port bugs, never user failures).
fn panic_message(panicked: &Box<dyn std::any::Any + Send>, fallback: &str) -> String {
    if let Some(s) = panicked.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = panicked.downcast_ref::<String>() {
        s.clone()
    } else {
        fallback.to_owned()
    }
}

fn native_future_pred(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/future?", args, &[1])?;
    Ok(Value::Bool(matches!(&args[0], Value::Future(_))))
}

fn native_future_done(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/future-done?", args, &[1])?;
    match &args[0] {
        Value::Future(f) => Ok(Value::Bool(f.is_done())),
        Value::Nil => Err(npe(
            "Cannot invoke \"java.util.concurrent.Future.isDone()\" because \"f\" is null",
        )),
        other => Err(cce_err(other, "java.util.concurrent.Future")),
    }
}

fn native_future_cancel(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/future-cancel", args, &[1])?;
    match &args[0] {
        // No thread interruption exists here (pinned divergence:
        // the JVM cancels with interrupt): a running body runs to
        // completion while its late result is discarded.
        Value::Future(f) => Ok(Value::Bool(f.cancel())),
        Value::Nil => Err(npe(
            "Cannot invoke \"java.util.concurrent.Future.cancel(boolean)\" because \"f\" is null",
        )),
        other => Err(cce_err(other, "java.util.concurrent.Future")),
    }
}

fn native_promise(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/promise", args, &[0])?;
    Ok(Value::Promise(Promise::new()))
}

/// `deliver` is an invocation (`core.clj`: `[promise val] (promise
/// val)`): promises deliver (first wins), other `IFn`s apply, and
/// non-functions fail exactly like a call.
fn native_deliver(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/deliver", args, &[2])?;
    eval.call(&args[0], std::slice::from_ref(&args[1]))
        .map_err(signal_to_native)
}

fn native_force(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/force", args, &[1])?;
    match &args[0] {
        Value::Delay(d) => force_delay(eval, d).map_err(signal_to_native),
        other => Ok(other.clone()),
    }
}

/// One installed pool field (gap-96): the JVM's volatile
/// `pooledExecutor`/`soloExecutor` statics — `send`, `send-off`,
/// and `future-call` read their field on every call.
#[derive(Clone, Debug)]
pub enum PoolField {
    /// Never installed: dispatch uses the fixed pools.
    Unset,
    /// Nil installed: the execute attempt NPEs and the head wedges
    /// (probed `n-handler-*` — exactly the `send-via` nil shape).
    Nil,
    /// A custom executor: dispatch submits onto it (probed `r-*`).
    Custom(Executor),
}

/// The lineage's agent system: lazily built pools plus the
/// shutdown latch (shared by every forked evaluator, like the
/// future-thread list). Sends create the pools on first use;
/// `shutdown-agents` shuts the current pool fields (fixed pools
/// plus installed customs, like the JVM) and parks the worker
/// handles for the exit join — the call itself never blocks
/// (T1192 FX1).
pub struct AgentSystem {
    inner: Mutex<AgentSystemInner>,
}

struct AgentSystemInner {
    pools: Option<Arc<AgentPools>>,
    shutdown: bool,
    parked: Vec<std::thread::JoinHandle<()>>,
    /// The installed `send` pool field.
    send_executor: PoolField,
    /// The installed `send-off` pool field.
    send_off_executor: PoolField,
}

impl AgentSystem {
    /// An unstarted system (pools arrive on the first send).
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(AgentSystemInner {
                pools: None,
                shutdown: false,
                parked: Vec::new(),
                send_executor: PoolField::Unset,
                send_off_executor: PoolField::Unset,
            }),
        }
    }

    /// Check one installed value: executors install, nil installs
    /// (the sends then NPE-wedge), anything else fails the
    /// `ExecutorService` checkcast — the JVM's `set!` over the
    /// typed field (probed `e-non-exec`, `n-cce-*`).
    fn check_field(executor: &Value) -> Result<PoolField, NativeError> {
        match executor {
            Value::Executor(ex) => Ok(PoolField::Custom(ex.clone())),
            Value::Nil => Ok(PoolField::Nil),
            other => Err(cce_err(other, "java.util.concurrent.ExecutorService")),
        }
    }

    /// Install the `send` pool field (validating, like the JVM's
    /// `set!` — a rejection installs nothing).
    pub fn set_send_executor(&self, executor: Value) -> Result<(), NativeError> {
        let field = Self::check_field(&executor)?;
        clj_value::unpoison(self.inner.lock()).send_executor = field;
        Ok(())
    }

    /// The installed `send` pool field.
    pub fn send_executor(&self) -> PoolField {
        clj_value::unpoison(self.inner.lock()).send_executor.clone()
    }

    /// Install the `send-off` pool field (same contract).
    pub fn set_send_off_executor(&self, executor: Value) -> Result<(), NativeError> {
        let field = Self::check_field(&executor)?;
        clj_value::unpoison(self.inner.lock()).send_off_executor = field;
        Ok(())
    }

    /// The installed `send-off` pool field.
    pub fn send_off_executor(&self) -> PoolField {
        clj_value::unpoison(self.inner.lock())
            .send_off_executor
            .clone()
    }

    /// Where a `send`/`send-off` action executes: the installed
    /// field when set (read per send, like the JVM), else the
    /// fixed pools. Each action remembers its own target, like
    /// the JVM's per-`Action` executor.
    pub(crate) fn target_for(&self, pool: AgentPool) -> ExecTarget {
        let field = match pool {
            AgentPool::Send => self.send_executor(),
            AgentPool::SendOff => self.send_off_executor(),
        };
        match field {
            PoolField::Unset => ExecTarget::Pool,
            PoolField::Nil => ExecTarget::Nil,
            PoolField::Custom(ex) => ExecTarget::Custom(ex),
        }
    }

    /// Whether `shutdown-agents` has latched (post-shutdown sends
    /// drop; post-shutdown futures reject).
    pub(crate) fn is_shutdown(&self) -> bool {
        clj_value::unpoison(self.inner.lock()).shutdown
    }

    /// The pools for a send, creating them on first use. `None`
    /// after shutdown: callers drop the head (like the JVM's
    /// `execute`, whose rejection the agent swallows after
    /// notifying the error handler — the send still returns the
    /// agent, the action never runs).
    pub(crate) fn pools_for_send(&self) -> Result<Option<Arc<AgentPools>>, NativeError> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.shutdown {
            return Ok(None);
        }
        match inner.pools.clone() {
            Some(pools) => Ok(Some(pools)),
            None => {
                let pools = AgentPools::create()?;
                inner.pools = Some(pools.clone());
                Ok(Some(pools))
            }
        }
    }

    /// The pools for a custom-executor dispatch: shutdown-blind
    /// (the custom target may still be live — fresh installs run
    /// post-shutdown, and `send-via` executors are never installed
    /// so they never shut — like the JVM). Pools born
    /// post-shutdown start shut (their workers exit at once — the
    /// queue is already dropped; only custom heads ever pump on
    /// them — pool heads still reject at the send, and handover
    /// checks the pool flag).
    pub(crate) fn pools_for_custom(&self) -> Result<Arc<AgentPools>, NativeError> {
        if let Some(pools) = self.pools_for_send()? {
            return Ok(pools);
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pools) = inner.pools.clone() {
            return Ok(pools);
        }
        let pools = AgentPools::create()?;
        inner.parked.extend(pools.begin_shutdown());
        inner.pools = Some(pools.clone());
        Ok(pools)
    }

    /// Shut one installed side (installed customs shut; unset
    /// sides wait for the fixed pools; nil sides never reach here —
    /// the caller throws the field NPE first, like the JVM).
    fn shutdown_side(field: &PoolField) {
        if let PoolField::Custom(ex) = field {
            ex.shutdown();
        }
    }

    /// Latch shutdown and park the fixed-pool worker handles for
    /// the exit join (idempotent — re-latching parks nothing new).
    /// In-flight heads finish; later fixed-pool sends
    /// enqueue-then-drop. Returns at once, like the JVM's
    /// `shutdown` — draining happens on the workers themselves,
    /// which exit once the dropped queue runs dry (T1192 FX1).
    fn latch_and_park(&self) {
        // Take the pools under this lock, then release it before
        // touching the pools lock (workers lock the other way
        // around on nested sends — never nest).
        let pools = {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.shutdown = true;
            inner.pools.take()
        };
        if let Some(pools) = pools {
            let handles = pools.begin_shutdown();
            clj_value::unpoison(self.inner.lock())
                .parked
                .extend(handles);
        }
    }

    /// `shutdown-agents`: shut the current pool fields, like the
    /// JVM's `Agent/shutdown` — the solo side first (a both-nil
    /// shutdown throws the solo NPE, probed `z-both`), then the
    /// send side. A nil side throws its field NPE (probed
    /// `z-nil-*`): the solo NPE lands before anything shuts, the
    /// pooled NPE after the solo side ran. Installed customs shut
    /// with their side (later submits reject); a side installed
    /// fresh afterwards is live again (probed `s-fresh-*`).
    pub(crate) fn shutdown(&self) -> Result<(), NativeError> {
        let (send, off) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (inner.send_executor.clone(), inner.send_off_executor.clone())
        };
        if matches!(off, PoolField::Nil) {
            return Err(npe(SHUTDOWN_SOLO_NPE));
        }
        Self::shutdown_side(&off);
        if matches!(send, PoolField::Nil) {
            self.latch_and_park();
            return Err(npe(SHUTDOWN_POOLED_NPE));
        }
        Self::shutdown_side(&send);
        self.latch_and_park();
        Ok(())
    }

    /// The process-exit shutdown (infallible — nil sides skip):
    /// every side shuts and the latch parks, so the exit join
    /// always drains (a throwing exit latch could hang the
    /// process on live pool workers).
    pub(crate) fn shutdown_for_exit(&self) {
        let (send, off) = {
            let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            (inner.send_executor.clone(), inner.send_off_executor.clone())
        };
        Self::shutdown_side(&off);
        Self::shutdown_side(&send);
        self.latch_and_park();
    }

    /// Join every parked worker handle (the process-exit join —
    /// mirrors the JVM, whose non-daemon pool threads keep the
    /// runtime alive past main). Idempotent.
    pub(crate) fn join_parked(&self) {
        let parked =
            std::mem::take(&mut self.inner.lock().unwrap_or_else(|e| e.into_inner()).parked);
        join_all(parked);
    }
}

/// One submitted agent action: the agent plus its dequeued head (the
/// head remembers its own pool, like the JVM's per-`Action` executor).
struct AgentWork {
    agent: Agent,
    head: QueuedAction,
}

/// The agent thread pools: a fixed `send` pool
/// (`available_parallelism`, else 4) over one `mpsc` queue, plus a
/// `send-off` pool spawning one thread per action (unbounded, like
/// the JVM's cached pool). Finished send-off threads are reaped on
/// the next spawn; shutdown drops the `send` queue (workers exit
/// after draining) and joins every thread.
pub struct AgentPools {
    inner: Mutex<AgentPoolsInner>,
    sendoff_seq: AtomicU64,
}

struct AgentPoolsInner {
    /// The `send` queue (`None` once shut down — dispatches run
    /// inline instead, so queued actions still complete).
    send_tx: Option<mpsc::Sender<AgentWork>>,
    send_handles: Vec<JoinHandle<()>>,
    sendoff_handles: Vec<JoinHandle<()>>,
}

impl AgentPools {
    /// Start the pools (the `send` workers share one queue). A worker
    /// spawn failure tears the partial pool down and errors the send
    /// instead of hanging it.
    fn create() -> Result<Arc<Self>, NativeError> {
        let count = thread::available_parallelism().map_or(4, |n| n.get());
        let (send_tx, send_rx) = mpsc::channel::<AgentWork>();
        let pools = Arc::new(Self {
            inner: Mutex::new(AgentPoolsInner {
                send_tx: Some(send_tx),
                send_handles: Vec::new(),
                sendoff_handles: Vec::new(),
            }),
            sendoff_seq: AtomicU64::new(0),
        });
        let send_rx = Arc::new(Mutex::new(send_rx));
        let mut handles = Vec::with_capacity(count);
        for i in 0..count {
            let worker_pools = Arc::clone(&pools);
            let worker_rx = Arc::clone(&send_rx);
            let spawned = thread::Builder::new()
                .name(format!("clojure-agent-send-pool-{i}"))
                .spawn(move || send_worker(&worker_pools, &worker_rx));
            Self::install_worker(&pools, &mut handles, spawned)?;
        }
        clj_value::unpoison(pools.inner.lock()).send_handles = handles;
        Ok(pools)
    }

    /// Install one spawned `send` worker: a spawn failure poisons
    /// the pool's sender (late sends fail loudly instead of
    /// hanging), joins the workers that did start, and reports the
    /// failure (the caller's `Arc` releases on the ensuing return).
    /// Takes the spawn `Result` so tests can drive the failure.
    fn install_worker(
        pools: &Self,
        handles: &mut Vec<JoinHandle<()>>,
        spawned: std::io::Result<JoinHandle<()>>,
    ) -> Result<(), NativeError> {
        match spawned {
            Ok(handle) => {
                handles.push(handle);
                Ok(())
            }
            Err(_) => {
                clj_value::unpoison(pools.inner.lock()).send_tx = None;
                for handle in handles.drain(..) {
                    let _ = handle.join();
                }
                Err(spawn_failed())
            }
        }
    }

    /// Whether shutdown dropped the `send` queue (dispatches and
    /// completions run inline from here on).
    fn is_shutdown(&self) -> bool {
        clj_value::unpoison(self.inner.lock()).send_tx.is_none()
    }

    /// Stop the pools and join every thread (the `send` workers drain
    /// first; send-off threads drain their agent inline).
    /// Drop the `send` queue (workers exit after draining) and
    /// hand over every worker handle for the exit join. Never
    /// blocks — the join happens in `join_parked` (T1192 FX1).
    fn begin_shutdown(&self) -> Vec<std::thread::JoinHandle<()>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.send_tx = None;
        let mut handles = std::mem::take(&mut inner.send_handles);
        handles.extend(std::mem::take(&mut inner.sendoff_handles));
        handles
    }
}

/// Join every handle except the current thread's own (defense in
/// depth for joins requested off the main thread — the exit join
/// normally runs there). A skipped handle detaches — its thread
/// runs on and publishes normally.
pub(crate) fn join_all(handles: Vec<JoinHandle<()>>) {
    let me = thread::current().id();
    for handle in handles {
        if handle.thread().id() == me {
            continue;
        }
        let _ = handle.join();
    }
}

/// Run one `send`-pool worker: heads arrive over the shared queue
/// until shutdown drops it (the lock spans the blocking `recv` — one
/// head wakes exactly one worker).
fn send_worker(pools: &Arc<AgentPools>, rx: &Mutex<mpsc::Receiver<AgentWork>>) {
    loop {
        let work = rx.lock().unwrap_or_else(|e| e.into_inner()).recv();
        match work {
            Ok(work) => pump_agent(pools, &work.agent, work.head),
            Err(_) => break,
        }
    }
}

/// Drop a head the pools refuse (shut down, queue gone, workers
/// dead, spawn failed): notify the agent's error handler with the
/// rejection first, like the JVM's `execute` catch — the send that
/// queued it already returned the agent.
fn reject_head(agent: &Agent, mut head: QueuedAction) {
    let handler = agent.lock().error_handler.clone();
    if let Some(handler) = handler {
        let rejection = Throwable {
            id: 0,
            class: ThrowClass::RejectedExecutionException,
            // The JVM's message embeds pool identity hashes
            // (unpinnable); the class is the pinned part.
            message: Some(Arc::from("agent action rejected after shutdown")),
            data: None,
            cause: None,
        };
        head.action
            .handle_error(&handler, &Value::Agent(agent.clone()), &rejection);
    }
}

/// Dispatch a dequeued head to its own target (each action
/// remembers its executor, like the JVM's per-`Action` `exec`).
/// Pool heads route by pool; custom heads submit onto their
/// executor (a shut one rejects after notifying the handler, like
/// the JVM's `execute` catch); nil heads wedge (the JVM's NPE'd
/// `execute`).
fn dispatch_head(pools: &Arc<AgentPools>, agent: &Agent, head: QueuedAction) {
    // The target clones cheaply (executor handles are `Arc`s); the
    // head itself moves into exactly one arm.
    match head.exec.clone() {
        ExecTarget::Pool => pools_dispatch(pools, agent, head),
        ExecTarget::Custom(ex) => {
            // A shut executor rejects after notifying the handler
            // (the JVM's `execute` catch); the pre-check keeps the
            // head for the handler ping — a shutdown racing the
            // submit drops the job silently instead (the same
            // silence as `pools_dispatch`'s ignored send result).
            if ex.is_shutdown() {
                reject_head(agent, head);
            } else {
                let pools = Arc::clone(pools);
                let agent = agent.clone();
                ex.submit(Box::new(move || pump_agent(&pools, &agent, head)));
            }
        }
        ExecTarget::Nil => nil_executor_wedge(agent, head),
    }
}

/// The nil-executor execute attempt (probed): the agent's error
/// handler sees this NPE (or nothing, when no handler is
/// installed), and the head wedges at the queue front — the send
/// that queued it already returned the agent.
const NIL_EXEC_NPE: &str = "Cannot invoke \"java.util.concurrent.Executor.execute(java.lang.Runnable)\" because \"this.exec\" is null";

/// `shutdown-agents` over a nil solo field (probed `z-nil-solo-*`).
const SHUTDOWN_SOLO_NPE: &str = "Cannot invoke \"java.util.concurrent.ExecutorService.shutdown()\" because \"clojure.lang.Agent.soloExecutor\" is null";

/// `shutdown-agents` over a nil send field (probed `z-nil-pooled-*`).
const SHUTDOWN_POOLED_NPE: &str = "Cannot invoke \"java.util.concurrent.ExecutorService.shutdown()\" because \"clojure.lang.Agent.pooledExecutor\" is null";

/// `future-call` over a nil solo field (probed `n-future`).
const FUTURE_SOLO_NPE: &str = "Cannot invoke \"java.util.concurrent.ExecutorService.submit(java.util.concurrent.Callable)\" because \"clojure.lang.Agent.soloExecutor\" is null";

fn nil_executor_wedge(agent: &Agent, mut head: QueuedAction) {
    let handler = agent.lock().error_handler.clone();
    if let Some(handler) = handler {
        let npe = Throwable {
            id: 0,
            class: ThrowClass::NullPointerException,
            message: Some(Arc::from(NIL_EXEC_NPE)),
            data: None,
            cause: None,
        };
        head.action
            .handle_error(&handler, &Value::Agent(agent.clone()), &npe);
    }
    agent.rewedge(head);
}

/// Dispatch a dequeued head to its own pool (each action remembers
/// its pool). Refused dispatches (shut down, queue gone, workers
/// dead) drop the head after notifying the handler — never inline.
fn pools_dispatch(pools: &Arc<AgentPools>, agent: &Agent, head: QueuedAction) {
    if head.pool == AgentPool::Send {
        // One under-lock read: `None` means shut down (the old
        // pre-check raced the queue drop; both rejected alike).
        let tx = clj_value::unpoison(pools.inner.lock()).send_tx.clone();
        match tx {
            // The receiver outlives every sender clone (workers exit
            // only once all senders drop), so this send cannot fail.
            Some(tx) => {
                let _ = tx.send(AgentWork {
                    agent: agent.clone(),
                    head,
                });
            }
            None => reject_head(agent, head),
        }
    } else {
        dispatch_sendoff(pools, agent, head);
    }
}

/// Complete a `send-off` spawn: publish the handle and hand the
/// head to the new thread — or reject the head when the spawn
/// failed (like the JVM's `execute` catch). Takes the spawn
/// `Result` so tests can drive the failure.
fn complete_sendoff(
    mut inner: std::sync::MutexGuard<'_, AgentPoolsInner>,
    head_tx: mpsc::Sender<QueuedAction>,
    agent: &Agent,
    head: QueuedAction,
    spawned: std::io::Result<JoinHandle<()>>,
) {
    match spawned {
        Ok(handle) => {
            inner.sendoff_handles.push(handle);
            let _ = head_tx.send(head);
        }
        Err(_) => {
            drop(inner);
            reject_head(agent, head);
        }
    }
}

/// Dispatch a head to the unbounded pool: one thread per action.
/// Refused dispatches (shut down, spawn failed) drop the head after
/// notifying the handler, like the JVM's `execute` catch. Finished
/// threads are reaped on the next spawn.
fn dispatch_sendoff(pools: &Arc<AgentPools>, agent: &Agent, head: QueuedAction) {
    let seq = pools.sendoff_seq.fetch_add(1, Ordering::Relaxed);
    let mut inner = pools.inner.lock().unwrap_or_else(|e| e.into_inner());
    if inner.send_tx.is_none() {
        drop(inner);
        reject_head(agent, head);
        return;
    }
    inner.sendoff_handles.retain(|h| !h.is_finished());
    let child_pools = Arc::clone(pools);
    let child_agent = agent.clone();
    // The head travels over a channel (an unbounded send never
    // blocks): a spawn failure rejects it here instead of dropping
    // it silently inside the unborn closure.
    let (head_tx, head_rx) = mpsc::channel::<QueuedAction>();
    let name = format!("clojure-agent-send-off-pool-{seq}");
    let spawned = thread::Builder::new().name(name).spawn(move || {
        let head = head_rx
            .recv()
            .expect("complete_sendoff sends head to spawned worker");
        pump_agent(&child_pools, &child_agent, head);
    });
    complete_sendoff(inner, head_tx, agent, head, spawned);
}

/// Run a head, then dispatch the next head to its pool — or drop it
/// after shutdown (an explicit loop: the queue is unbounded, so
/// recursion could overflow).
fn pump_agent(pools: &Arc<AgentPools>, agent: &Agent, head: QueuedAction) {
    if let Some(next) = execute_head(agent, head.action, pools) {
        if pools.is_shutdown() && matches!(next.exec, ExecTarget::Pool) {
            reject_head(agent, next);
        } else {
            dispatch_head(pools, agent, next);
        }
    }
}

/// Release buffered nested sends (the JVM's `releasePendingSends`):
/// each enqueues unchecked and starts its runner when idle and
/// clean; refused dispatches drop like any other submit failure.
fn release_outbox(outbox: Vec<(Agent, QueuedAction)>, pools: &Arc<AgentPools>) {
    for (target, item) in outbox {
        if let Some(head) = target.enqueue_nested(item) {
            dispatch_head(pools, &target, head);
        }
    }
}

/// Run one dequeued head: apply over the current state, publish, fire
/// watches (all inside the action's error boundary — a throwing watch
/// fails the action after publishing, like the JVM), release the
/// nested-send outbox on success (discarded on failure, like the
/// JVM's unreleased `nested` buffer), then hand over the next head
/// (or park the queue on `:fail`). Never panics: every action
/// callback contains its own unwinds, so pool threads survive.
fn execute_head(
    agent: &Agent,
    mut action: Box<dyn AgentAction>,
    pools: &Arc<AgentPools>,
) -> Option<QueuedAction> {
    let state = agent.lock().value.clone();
    let agent_val = Value::Agent(agent.clone());
    match action.run(&state) {
        Ok(new) => {
            let (old, watches) = {
                let mut inner = agent.lock();
                let old = std::mem::replace(&mut inner.value, new.clone());
                (old, inner.watches.clone())
            };
            match action.fire_watches(&agent_val, &old, &new, &watches) {
                Ok(()) => {
                    release_outbox(action.take_outbox(), pools);
                    agent.complete_ok()
                }
                Err(error) => {
                    action.take_outbox();
                    fail_head(agent, action.as_mut(), &agent_val, error)
                }
            }
        }
        Err(error) => fail_head(agent, action.as_mut(), &agent_val, error),
    }
}

/// Fail one head: the handler runs first (ignoring its failures),
/// then `:continue` clears and proceeds while `:fail` latches the
/// error and parks the queue.
fn fail_head(
    agent: &Agent,
    action: &mut dyn AgentAction,
    agent_val: &Value,
    error: Throwable,
) -> Option<QueuedAction> {
    let (mode, handler) = {
        let inner = agent.lock();
        (inner.error_mode, inner.error_handler.clone())
    };
    if let Some(handler) = handler {
        action.handle_error(&handler, agent_val, &error);
    }
    match mode {
        ErrorMode::Continue => agent.complete_ok(),
        ErrorMode::Fail => {
            agent.complete_failed(error);
            None
        }
    }
}

/// One evaluated agent action: the fn plus its extra args over a
/// forked evaluator (bindings conveyed at send time, `*agent*` bound
/// around the fn call, the watches, and the error handler — only
/// the validator runs bare, like the JVM's popped conveyor). The
/// validator reads at completion (a `set-validator!` between send
/// and completion applies, like the JVM's `getValidator` there).
struct EvalAction {
    child: Evaluator,
    agent: Agent,
    f: Value,
    args: Vec<Value>,
}

impl AgentAction for EvalAction {
    fn run(&mut self, state: &Value) -> Result<Value, Throwable> {
        let depth = self.child.bindings_depth();
        crate::ns::push_core_binding(&mut self.child, "*agent*", Value::Agent(self.agent.clone()));
        // Arm the nested-send outbox for the fn AND the watches (the
        // JVM's `nested` buffer spans both): failures below discard
        // it, success leaves it for release after the watches.
        self.child.agent_outbox = Some(Vec::new());
        let mut f_args = Vec::with_capacity(self.args.len() + 1);
        f_args.push(state.clone());
        f_args.extend(self.args.iter().cloned());
        let out = child_call(&mut self.child, &self.f, &f_args);
        self.child.pop_bindings(depth);
        let candidate = match out {
            Ok(v) => v,
            Err(e) => {
                self.child.agent_outbox = None;
                return Err(e);
            }
        };
        let validator = self.agent.lock().validator.clone();
        let validated = match validator {
            Some(validator) => validate_action(&mut self.child, &validator, &candidate),
            None => Ok(()),
        };
        if let Err(e) = validated {
            self.child.agent_outbox = None;
            return Err(e);
        }
        Ok(candidate)
    }

    fn take_outbox(&mut self) -> Vec<(Agent, QueuedAction)> {
        self.child.agent_outbox.take().unwrap_or_default()
    }

    fn fire_watches(
        &mut self,
        agent: &Value,
        old: &Value,
        new: &Value,
        watches: &Map,
    ) -> Result<(), Throwable> {
        // `*agent*` stays bound over the watches (like the fn call —
        // the JVM's conveyor is still installed there).
        let depth = self.child.bindings_depth();
        crate::ns::push_core_binding(&mut self.child, "*agent*", agent.clone());
        let mut out = Ok(());
        for (k, f) in watches.iter() {
            if matches!(f, Value::Nil) {
                continue;
            }
            let args = [k.clone(), agent.clone(), old.clone(), new.clone()];
            if let Err(error) = child_call(&mut self.child, f, &args) {
                out = Err(error);
                break;
            }
        }
        self.child.pop_bindings(depth);
        out
    }

    fn handle_error(&mut self, handler: &Value, agent: &Value, error: &Throwable) {
        // `*agent*` stays bound over the handler too (only the
        // validator runs bare).
        let depth = self.child.bindings_depth();
        crate::ns::push_core_binding(&mut self.child, "*agent*", agent.clone());
        let args = [
            agent.clone(),
            Value::Throwable(std::sync::Arc::new(error.clone())),
        ];
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.child.call(handler, &args)
        }));
        self.child.pop_bindings(depth);
    }
}

/// Call through a forked evaluator, catching everything — throws,
/// escaping `recur`s, and Rust panics — into a throwable (pool
/// threads never die).
fn child_call(child: &mut Evaluator, f: &Value, args: &[Value]) -> Result<Value, Throwable> {
    child_outcome(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| child.call(f, args))),
        child,
    )
}

/// Map a caught child-call outcome to a value-or-throwable (the
/// `Recur` arm is defense in depth — the analyzer cages every
/// `recur` inside its loop/fn).
fn child_outcome(
    out: Result<Result<Value, Signal>, Box<dyn std::any::Any + Send>>,
    child: &mut Evaluator,
) -> Result<Value, Throwable> {
    match out {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(Signal::Throw(t))) => Err(t),
        Ok(Err(Signal::Recur(_))) => Err(error_throwable(child, "recur escaped its loop or fn")),
        Err(panicked) => Err(error_throwable(
            child,
            &panic_message(&panicked, "agent action panicked"),
        )),
    }
}

/// Run an action validator over a candidate (a falsy verdict vetoes,
/// like `swap!` — stamped with an identity for the error latch).
/// Unwind-contained like every other action callback, so a panicking
/// native surfaces as an action error instead of killing the worker.
fn validate_action(
    child: &mut Evaluator,
    validator: &Value,
    candidate: &Value,
) -> Result<(), Throwable> {
    let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        validate_new(child, validator, candidate)
    }));
    match out {
        Ok(Ok(())) => Ok(()),
        Ok(Err(err)) => Err(stamp_native(child, err)),
        Err(panicked) => Err(error_throwable(
            child,
            &panic_message(&panicked, "agent action panicked"),
        )),
    }
}

/// Stamp a native error with an identity (the error latch stores
/// throwables, like `agent-error` returns).
fn stamp_native(child: &mut Evaluator, err: NativeError) -> Throwable {
    unwrap_thrown(child.throw(err))
}

/// A constructed throw (the [`throw`](Evaluator::throw)
/// constructor only builds `Throw`; a `Recur` here is a port bug
/// and surfaces as an internal error, never a panic).
fn unwrap_thrown(s: Signal) -> Throwable {
    match s {
        Signal::Throw(t) => t,
        Signal::Recur(_) => internal_throwable("throw returned a recur signal".to_owned()),
    }
}

/// The `clojure.core/*agent*` var, if the lineage defines it.
fn agent_var(eval: &Evaluator) -> Option<Var> {
    let sym = Symbol::new(Some("clojure.core"), "*agent*");
    eval.registry.lookup(&sym).map(|id| Var { id, sym })
}

/// Whether `*agent*` is bound (await refuses inside actions).
fn agent_is_bound(eval: &Evaluator) -> bool {
    agent_var(eval).is_some_and(|v| eval.deref_var_unforced(v.id, &v.sym).is_truthy())
}

/// The `send` family's nil-agent NPE (`send-via`'s `dispatch` call).
const DISPATCH_NIL: &str = "Cannot invoke \"clojure.lang.Agent.dispatch(clojure.lang.IFn, clojure.lang.ISeq, java.util.concurrent.Executor)\" because \"a\" is null";

/// An `Agent` receiver: nil trips the call-shape NPE, anything else
/// non-agent the `Agent` cast.
fn as_agent(v: &Value, nil_message: &str) -> Result<Agent, NativeError> {
    match v {
        Value::Agent(a) => Ok(a.clone()),
        Value::Nil => Err(npe(nil_message)),
        other => Err(cce_err(other, "clojure.lang.Agent")),
    }
}

/// A send/await on a failed agent: `RuntimeException` with the
/// latched failure as the cause (the JVM's `dispatch` shape).
fn agent_failed(error: &Throwable) -> NativeError {
    let mut err = NativeError::new(
        ThrowClass::RuntimeException,
        "Agent is failed, needs restart".to_owned(),
    );
    err.cause = Some(error.clone());
    err
}

/// Install an agent's `:meta` option (a map or nothing — falsy
/// never installs).
fn install_agent_meta(agent: &Agent, opts: &Map) -> Result<(), NativeError> {
    let meta_key = Value::Keyword(Keyword::new(None, "meta"));
    let Some(m) = opts.get(&meta_key) else {
        return Ok(());
    };
    if !m.is_truthy() {
        return Ok(());
    }
    match m {
        Value::Map(mm) => {
            agent.lock().meta = Some(mm.clone());
            Ok(())
        }
        _ => Err(cce_err(m, "clojure.lang.IPersistentMap")),
    }
}

/// Install an agent's `:validator` option (validated over the initial
/// value, like atoms — a vetoing ctor throws).
fn install_agent_validator(
    eval: &mut Evaluator,
    agent: &Agent,
    opts: &Map,
) -> Result<(), NativeError> {
    let validator_key = Value::Keyword(Keyword::new(None, "validator"));
    let Some(f) = opts.get(&validator_key) else {
        return Ok(());
    };
    if !f.is_truthy() {
        return Ok(());
    }
    if !is_ifn(f) {
        return Err(cce_err(f, "clojure.lang.IFn"));
    }
    let initial = agent.lock().value.clone();
    validate_new(eval, f, &initial)?;
    agent.lock().validator = Some(f.clone());
    Ok(())
}

/// Install an agent's `:error-handler` option, returning whether one
/// installed (the mode default keys off the raw option).
fn install_agent_handler(agent: &Agent, opts: &Map) -> Result<bool, NativeError> {
    let handler_key = Value::Keyword(Keyword::new(None, "error-handler"));
    let Some(h) = opts.get(&handler_key).filter(|h| h.is_truthy()) else {
        return Ok(false);
    };
    if !is_ifn(h) {
        return Err(cce_err(h, "clojure.lang.IFn"));
    }
    agent.lock().error_handler = Some(h.clone());
    Ok(true)
}

/// Install an agent's `:error-mode` option (defaulting to `:continue`
/// with a handler and `:fail` without). A truthy non-keyword mode
/// fails the `Keyword` cast, while any other keyword behaves as
/// `:fail` (the JVM compares against `CONTINUE`).
fn install_agent_mode(agent: &Agent, opts: &Map, has_handler: bool) -> Result<(), NativeError> {
    let mode_key = Value::Keyword(Keyword::new(None, "error-mode"));
    let mode_value = match opts.get(&mode_key).filter(|m| m.is_truthy()) {
        Some(m) => {
            if !matches!(m, Value::Keyword(_)) {
                return Err(cce_err(m, "clojure.lang.Keyword"));
            }
            m.clone()
        }
        None => Value::Keyword(Keyword::new(
            None,
            if has_handler { "continue" } else { "fail" },
        )),
    };
    agent.lock().error_mode = if mode_value == Value::Keyword(Keyword::new(None, "continue")) {
        ErrorMode::Continue
    } else {
        ErrorMode::Fail
    };
    Ok(())
}

/// Install `agent` options over a fresh cell (`setup-reference` runs
/// first — meta, then the validator — then the error handler, then
/// the mode).
fn install_agent_options(
    eval: &mut Evaluator,
    agent: &Agent,
    opts: &Map,
) -> Result<(), NativeError> {
    install_agent_meta(agent, opts)?;
    install_agent_validator(eval, agent, opts)?;
    let has_handler = install_agent_handler(agent, opts)?;
    install_agent_mode(agent, opts, has_handler)
}

fn native_agent(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/agent", args, 1)?;
    let opts = atom_options(&args[1..])?;
    let agent = Agent::new(args[0].clone());
    install_agent_options(eval, &agent, &opts)?;
    Ok(Value::Agent(agent))
}

/// Dispatch an action: inside a transaction the send validates
/// eagerly and defers into the transaction's outbox (S19 §1f — the
/// branch below is the only deferral; `None` falls through to the
/// identical path); otherwise see [`enqueue_send_item`].
fn send_action(
    eval: &mut Evaluator,
    pool: AgentPool,
    exec: ExecTarget,
    agent: &Agent,
    f: &Value,
    extra: &[Value],
) -> Result<Value, NativeError> {
    let child = eval.fork_for_thread(eval.clone_bindings());
    let action = EvalAction {
        child,
        agent: agent.clone(),
        f: f.clone(),
        args: extra.to_vec(),
    };
    let item = QueuedAction {
        pool,
        exec,
        action: Box::new(action),
    };
    // S19 §1f: inside a running transaction the send validates
    // eagerly (the failed check included — an eager throw aborts the
    // body like the JVM) and defers into the transaction's outbox
    // for post-commit dispatch (in order, after watches fire).
    if let Some(tx) = eval.tx.as_mut() {
        if let Some(error) = agent.error() {
            return Err(agent_failed(&error));
        }
        tx.outbox.push((agent.clone(), item));
        return Ok(Value::Agent(agent.clone()));
    }
    enqueue_send_item(eval, agent, item)
}

/// Enqueue one action through the normal path: inside an action fn or
/// its watches the send buffers into the running action's outbox
/// (released on success, discarded on failure, like the JVM's
/// thread-local `nested`); otherwise the failed check beats shutdown
/// (like the JVM's `dispatch`), the fn is never validated eagerly (a
/// bad fn fails inside the action), an idle agent's head submits
/// (dropped after shutdown), and a running agent's completion picks
/// the rest up (nested sends run after the enclosing action — no
/// self-deadlock). Shared with S19's commit outbox dispatch.
pub(crate) fn enqueue_send_item(
    eval: &mut Evaluator,
    agent: &Agent,
    item: QueuedAction,
) -> Result<Value, NativeError> {
    // Nested sends (inside an action fn or its watches) buffer into
    // the running action's outbox — unchecked, like the JVM's
    // thread-local `nested` — for release on success.
    if let Some(outbox) = eval.agent_outbox.as_mut() {
        outbox.push((agent.clone(), item));
        return Ok(Value::Agent(agent.clone()));
    }
    // No failed pre-check: `enqueue` rejects failed agents under its
    // own lock with the same latched error (a restart racing the
    // send linearizes as success either way).
    match agent.enqueue(item) {
        Ok(Some(head)) => {
            // The target clones cheaply (executor handles are
            // `Arc`s); the head itself moves into exactly one arm.
            match head.exec.clone() {
                ExecTarget::Pool => match eval.agent_pools_for_send()? {
                    Some(pools) => dispatch_head(&pools, agent, head),
                    // Shut down: the head drops (the JVM's rejected
                    // `execute`); the queue wedges, the send returns.
                    None => reject_head(agent, head),
                },
                // Custom targets route shutdown-blind (a shut one
                // rejects at submit, like the JVM).
                ExecTarget::Custom(_) => {
                    let pools = eval.agent_pools_for_custom()?;
                    dispatch_head(&pools, agent, head);
                }
                // Nil executors wedge without touching the pools.
                ExecTarget::Nil => nil_executor_wedge(agent, head),
            }
        }
        Ok(None) => {}
        Err(error) => return Err(agent_failed(&error)),
    }
    Ok(Value::Agent(agent.clone()))
}

fn native_send(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/send", args, 2)?;
    let agent = as_agent(&args[0], DISPATCH_NIL)?;
    // The send field, read per send (gap-96): the JVM's
    // `(apply send-via pooledExecutor …)`.
    let exec = eval.agent_target_for(AgentPool::Send);
    send_action(eval, AgentPool::Send, exec, &agent, &args[1], &args[2..])
}

fn native_send_off(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/send-off", args, 2)?;
    let agent = as_agent(&args[0], DISPATCH_NIL)?;
    // The send-off field, read per send (gap-96): the JVM's
    // `(apply send-via soloExecutor …)`.
    let exec = eval.agent_target_for(AgentPool::SendOff);
    send_action(eval, AgentPool::SendOff, exec, &agent, &args[1], &args[2..])
}

/// `send-via`: dispatch onto the given executor (fence 3c). A
/// non-executor is the JVM checkcast CCE; nil sends (the execute
/// attempt NPEs and the head wedges — probed).
fn native_send_via(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/send-via", args, 3)?;
    let agent = as_agent(&args[1], DISPATCH_NIL)?;
    let exec = match &args[0] {
        Value::Executor(x) => ExecTarget::Custom(x.clone()),
        Value::Nil => ExecTarget::Nil,
        other => return Err(cce_err(other, "java.util.concurrent.Executor")),
    };
    // The pool tag rides along unused for custom targets (it only
    // routes [`ExecTarget::Pool`] heads).
    send_action(eval, AgentPool::SendOff, exec, &agent, &args[2], &args[3..])
}

/// `(executor)`: a fresh single-thread executor (port-added — no
/// upstream constructor exists and interop is out of scope).
fn native_executor(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let _ = eval;
    check_arity("clojure.core/executor", args, &[0])?;
    check_spawn(Executor::new()).map(Value::Executor)
}

/// Refuse `await`/`await-for` inside an agent action (the JVM's
/// guard, checked before anything else — even with no agents).
fn check_not_in_action(eval: &Evaluator) -> Result<(), NativeError> {
    if agent_is_bound(eval) {
        return Err(NativeError::new(
            ThrowClass::Exception,
            "Can't await in agent action".to_owned(),
        ));
    }
    Ok(())
}

/// The `await` barrier fn: counts one latch down and returns the
/// state unchanged (like the JVM's `count-down` — it validates and
/// fires watches as a normal action).
fn barrier_fn(eval: &mut Evaluator, tx: mpsc::Sender<()>) -> Value {
    Value::Extension(Arc::new(NativeFn {
        id: eval.next_id(),
        display: DisplayName::shared("clojure.core/await-count-down"),
        func: NativeTarget::Dyn(Arc::new(move |_, args| {
            let _ = tx.send(());
            Ok(args.first().cloned().unwrap_or(Value::Nil))
        })),
        owned: None,
        fast: FastArith::None,
        compiled: None,
        meta: None,
    }))
}

/// Send one barrier per agent over `send` (like the JVM's
/// `doseq` — barriers read the send field too, probed `r-await`),
/// validating each agent first — a failed agent throws before
/// anything waits.
fn send_barriers(
    eval: &mut Evaluator,
    args: &[Value],
) -> Result<(Vec<Agent>, mpsc::Receiver<()>), NativeError> {
    let (tx, rx) = mpsc::channel();
    let mut agents = Vec::with_capacity(args.len());
    for arg in args {
        let agent = as_agent(arg, DISPATCH_NIL)?;
        let count_down = barrier_fn(eval, tx.clone());
        let exec = eval.agent_target_for(AgentPool::Send);
        send_action(eval, AgentPool::Send, exec, &agent, &count_down, &[])?;
        agents.push(agent);
    }
    Ok((agents, rx))
}

/// Wait for every barrier (an `await` rendezvous), exactly like
/// the JVM's latch wait: failures never surface here (an agent that
/// fails after its barrier queued leaves the barrier stuck, so the
/// wait hangs); a dropped barrier — a `:clear-actions` restart
/// racing the wait, or post-shutdown drops — hangs too (a deadline
/// still bounds `await-for` to `false`; an expired deadline waits
/// nothing, like the JVM's latch, which checks once).
fn await_latches(
    agents: &[Agent],
    rx: &mpsc::Receiver<()>,
    timeout: Option<Duration>,
) -> Result<bool, NativeError> {
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut remaining = agents.len();
    while remaining > 0 {
        let wait = match deadline {
            Some(d) => d
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(1)),
            None => Duration::from_millis(1),
        };
        if !wait.is_zero() {
            match rx.recv_timeout(wait) {
                Ok(()) => {
                    remaining -= 1;
                    continue;
                }
                // Dropped barriers never count down: without a
                // deadline the wait never returns (park forever —
                // spurious wakeups re-park); with one the deadline
                // still bounds the wait to `false`.
                Err(RecvTimeoutError::Disconnected) => {
                    if deadline.is_none() {
                        loop {
                            std::thread::park();
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn native_await(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    crate::stm::check_await_not_in_tx(eval, "await")?;
    check_not_in_action(eval)?;
    let (agents, rx) = send_barriers(eval, args)?;
    await_latches(&agents, &rx, None)?;
    Ok(Value::Nil)
}

fn native_await_for(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/await-for", args, 1)?;
    crate::stm::check_await_not_in_tx(eval, "await-for")?;
    check_not_in_action(eval)?;
    // Barriers validate and queue BEFORE the timeout converts (the
    // JVM's `doseq` precedes the latch wait).
    let (agents, rx) = send_barriers(eval, &args[1..])?;
    let timeout = Duration::from_millis(timeout_millis(&args[0])?);
    Ok(Value::Bool(await_latches(&agents, &rx, Some(timeout))?))
}

fn native_agent_error(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/agent-error", args, &[1])?;
    let agent = as_agent(
        &args[0],
        "Cannot invoke \"clojure.lang.Agent.getError()\" because \"a\" is null",
    )?;
    Ok(agent
        .error()
        .map_or(Value::Nil, |t| Value::Throwable(std::sync::Arc::new(t))))
}

fn native_restart_agent(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/restart-agent", args, 2)?;
    let agent = as_agent(
        &args[0],
        "Cannot invoke \"clojure.lang.Agent.restart(Object, boolean)\" because \"a\" is null",
    )?;
    // Options parse before the failed check (the JVM's `let`
    // binds them first), which precedes validation (an unfailed
    // agent with a bad state still reports the restart error).
    let opts = atom_options(&args[2..])?;
    if agent.error().is_none() {
        return Err(restart_not_needed());
    }
    let clear_key = Value::Keyword(Keyword::new(None, "clear-actions"));
    let clear = opts.get(&clear_key).is_some_and(|v| v.is_truthy());
    // A veto leaves the agent failed with its old state and error
    // (the publish below never runs); watchers never fire. The
    // validator runs OUTSIDE the publish lock (which is
    // non-reentrant) — a racing restart that clears the error first
    // makes this one lose under the lock instead.
    if let Some(validator) = agent.lock().validator.clone() {
        validate_new(eval, &validator, &args[1])?;
    }
    let head = agent
        .restart_publish(args[1].clone(), clear)
        .ok_or_else(restart_not_needed)?;
    if let Some(head) = head {
        dispatch_resumed_head(eval, &agent, head)?;
    }
    Ok(args[1].clone())
}

/// Dispatch a restart-resumed queue head back onto its executor
/// (fence 3c CI-2: extracted from [`native_restart_agent`] so both
/// stay under the cyclomatic gate).
fn dispatch_resumed_head(
    eval: &mut Evaluator,
    agent: &Agent,
    head: QueuedAction,
) -> Result<(), NativeError> {
    match head.exec.clone() {
        ExecTarget::Pool => match eval.agent_pools_for_send()? {
            Some(pools) => dispatch_head(&pools, agent, head),
            // Shut down: the resumed head drops (the JVM's
            // rejected re-`execute`); the restart itself still
            // succeeded.
            None => reject_head(agent, head),
        },
        // A resumed custom head re-runs on its own executor
        // (shutdown-blind, like the JVM).
        ExecTarget::Custom(_) => {
            let pools = eval.agent_pools_for_custom()?;
            dispatch_head(&pools, agent, head);
        }
        // A resumed nil head re-wedges (the JVM re-attempts the
        // NPE'd `execute`).
        ExecTarget::Nil => nil_executor_wedge(agent, head),
    }
    Ok(())
}

/// A restart on an unfailed agent (the pre-check and the
/// under-lock re-check in [`Agent::restart_publish`] share this).
fn restart_not_needed() -> NativeError {
    NativeError::new(
        ThrowClass::RuntimeException,
        "Agent does not need a restart".to_owned(),
    )
}

fn native_shutdown_agents(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/shutdown-agents", args, &[0])?;
    eval.shutdown_agents()?;
    Ok(Value::Nil)
}

/// `set-error-handler!`: install (or clear, with nil) the cell's
/// handler. The JVM's single-overload call compiles to a checkcast
/// (probed: a bad handler is the `IFn` CCE, not a Reflector
/// mismatch), and the `void` setter returns nil.
fn native_set_error_handler(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/set-error-handler!", args, &[2])?;
    let agent = as_agent(
        &args[0],
        "Cannot invoke \"clojure.lang.Agent.setErrorHandler(clojure.lang.IFn)\" because \"a\" is null",
    )?;
    if !matches!(&args[1], Value::Nil) && !is_ifn(&args[1]) {
        return Err(cce_err(&args[1], "clojure.lang.IFn"));
    }
    agent.lock().error_handler = match &args[1] {
        Value::Nil => None,
        handler => Some(handler.clone()),
    };
    Ok(Value::Nil)
}

/// `set-error-mode!`: install the cell's mode (`:continue` continues
/// past the next failure, anything else — including nil, which the
/// JVM's checkcast passes through — latches it, since the worker
/// compares against `CONTINUE`). The `void` setter returns nil.
fn native_set_error_mode(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/set-error-mode!", args, &[2])?;
    let agent = as_agent(
        &args[0],
        "Cannot invoke \"clojure.lang.Agent.setErrorMode(clojure.lang.Keyword)\" because \"a\" is null",
    )?;
    if !matches!(&args[1], Value::Nil) && !matches!(&args[1], Value::Keyword(_)) {
        return Err(cce_err(&args[1], "clojure.lang.Keyword"));
    }
    agent.lock().error_mode = if args[1] == Value::Keyword(Keyword::new(None, "continue")) {
        ErrorMode::Continue
    } else {
        ErrorMode::Fail
    };
    Ok(Value::Nil)
}

/// `error-handler`: the cell's handler fn, or nil when none is
/// installed (S5; oracle `a-eh-*`).
fn native_error_handler(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/error-handler", args, &[1])?;
    let agent = as_agent(
        &args[0],
        "Cannot invoke \"clojure.lang.Agent.getErrorHandler()\" because \"a\" is null",
    )?;
    Ok(agent.lock().error_handler.clone().unwrap_or(Value::Nil))
}

/// `error-mode`: the cell's mode as `:fail`/`:continue` (S5;
/// oracle `a-em-*`).
fn native_error_mode(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/error-mode", args, &[1])?;
    let agent = as_agent(
        &args[0],
        "Cannot invoke \"clojure.lang.Agent.getErrorMode()\" because \"a\" is null",
    )?;
    let mode = match agent.lock().error_mode {
        ErrorMode::Continue => "continue",
        ErrorMode::Fail => "fail",
    };
    Ok(Value::Keyword(Keyword::new(None, mode)))
}

/// `future-cancelled?`: whether the future was cancelled (S5;
/// oracle `b-*`).
fn native_future_cancelled(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/future-cancelled?", args, &[1])?;
    match &args[0] {
        Value::Future(f) => Ok(Value::Bool(f.is_cancelled())),
        Value::Nil => Err(npe(
            "Cannot invoke \"java.util.concurrent.Future.isCancelled()\" because \"f\" is null",
        )),
        other => Err(cce_err(other, "java.util.concurrent.Future")),
    }
}

/// `get-validator`: the IRef's validator fn, or nil when none is
/// installed (S5; oracle `c-get-*`). Atoms and agents only — the
/// house `as_iref` set shared with `add-watch` (vars are a
/// follow-up; futures/delays fail the `IRef` cast like the JVM).
fn native_get_validator(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/get-validator", args, &[1])?;
    let target = as_iref(
        &args[0],
        "Cannot invoke \"clojure.lang.IRef.getValidator()\" because \"iref\" is null",
    )?;
    let validator = match &target {
        WatchedRef::Atom(a) => a.lock().validator.clone(),
        WatchedRef::Agent(a) => a.lock().validator.clone(),
        WatchedRef::Ref(r) => r.lock().validator.clone(),
    };
    Ok(validator.unwrap_or(Value::Nil))
}

/// Receiver checkcast for `set-validator!` (S5, refs in S19):
/// atoms, agents, and refs answer `Some`, nil passes through
/// (the NPE trips only after the fn check, per JVM order),
/// anything else CCEs.
fn watched_or_nil(v: &Value) -> Result<Option<WatchedRef>, NativeError> {
    match v {
        Value::Atom(a) => Ok(Some(WatchedRef::Atom(a.clone()))),
        Value::Agent(a) => Ok(Some(WatchedRef::Agent(a.clone()))),
        Value::Ref(r) => Ok(Some(WatchedRef::Ref(r.clone()))),
        Value::Nil => Ok(None),
        other => Err(cce_err(other, "clojure.lang.IRef")),
    }
}

/// Validator-fn checkcast for `set-validator!` (S5): nil clears
/// (`None`), IFns install, anything else CCEs to `IFn`.
fn check_validator_fn(v: &Value) -> Result<Option<Value>, NativeError> {
    match v {
        Value::Nil => Ok(None),
        vf if is_ifn(vf) => Ok(Some(vf.clone())),
        other => Err(cce_err(other, "clojure.lang.IFn")),
    }
}

/// Current value behind a watched ref (S5): one lock, one clone.
/// The ref arm (S19) reads through the transaction like `deref`
/// — the JVM validates the install against `deref()`, which is
/// the tx-local value in-txn (`ARef.setValidator`).
fn iref_current(eval: &mut Evaluator, target: &WatchedRef) -> Value {
    match target {
        WatchedRef::Atom(a) => a.lock().value.clone(),
        WatchedRef::Agent(a) => a.lock().value.clone(),
        WatchedRef::Ref(r) => crate::stm::tx_deref(eval, r),
    }
}

/// Install (or clear) the validator behind a watched ref. The
/// ref arm (S19) writes the slot directly — non-transactional
/// like the JVM's volatile field, so an in-txn install governs
/// that same commit and survives an abort.
fn store_validator(target: WatchedRef, next: Option<Value>) {
    match target {
        WatchedRef::Atom(a) => {
            a.lock().validator = next;
        }
        WatchedRef::Agent(a) => {
            a.lock().validator = next;
        }
        WatchedRef::Ref(r) => {
            r.lock().validator = next;
        }
    }
}

/// `set-validator!`: install (or clear, with nil) the IRef's
/// validator, validating the current value first — a veto keeps
/// the old validator (S5; oracle `c-set-*`, `k-set-*`). The
/// checkcasts run in JVM order: the receiver to `IRef` (nil
/// passes through), then the fn to `IFn` (nil clears), and only
/// then does the null receiver trip the call-shape NPE.
fn native_set_validator(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/set-validator!", args, &[2])?;
    let target = watched_or_nil(&args[0])?;
    let next = check_validator_fn(&args[1])?;
    let Some(target) = target else {
        return Err(npe(
            "Cannot invoke \"clojure.lang.IRef.setValidator(clojure.lang.IFn)\" because \"iref\" is null",
        ));
    };
    if let Some(vf) = &next {
        let current = iref_current(eval, &target);
        validate_new(eval, vf, &current)?;
    }
    store_validator(target, next);
    Ok(Value::Nil)
}

fn native_reset_vals(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/reset-vals!", args, &[2])?;
    let atom = match &args[0] {
        Value::Atom(a) => a.clone(),
        Value::Nil => {
            return Err(npe(
                "Cannot invoke \"clojure.lang.IAtom2.resetVals(Object)\" because \"atom\" is null",
            ));
        }
        other => return Err(cce_err(other, "clojure.lang.IAtom2")),
    };
    if let Some(vf) = atom.lock().validator.clone() {
        validate_new(eval, &vf, &args[1])?;
    }
    let (old, new, watches) = {
        let mut state = atom.lock();
        let new = clj_value::box_atom_value(args[1].clone());
        let old = std::mem::replace(&mut state.value, new.clone());
        (old, new, state.watches.clone())
    };
    fire_watches(eval, &atom, &old, &new, &watches)?;
    Ok(Value::Vector(Vector::from_vec(vec![old, new])))
}

/// The `IAtom2.swapVals` overload name for the nil-receiver NPE
/// (the JVM dispatches 2/3/4/5+-arg calls to distinct overloads,
/// like `swap!`'s `IAtom.swap` shapes).
fn swap_vals_nil_message(argc: usize) -> String {
    let sig = match argc {
        2 => "clojure.lang.IAtom2.swapVals(clojure.lang.IFn)",
        3 => "clojure.lang.IAtom2.swapVals(clojure.lang.IFn, Object)",
        4 => "clojure.lang.IAtom2.swapVals(clojure.lang.IFn, Object, Object)",
        _ => "clojure.lang.IAtom2.swapVals(clojure.lang.IFn, Object, Object, clojure.lang.ISeq)",
    };
    format!("Cannot invoke \"{sig}\" because \"atom\" is null")
}

fn native_swap_vals(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_min_arity("clojure.core/swap-vals!", args, 2)?;
    let atom = match &args[0] {
        Value::Atom(a) => a.clone(),
        Value::Nil => return Err(npe(&swap_vals_nil_message(args.len()))),
        other => return Err(cce_err(other, "clojure.lang.IAtom2")),
    };
    check_swap_fn(&args[1], args.len())?;
    let (old, new) = swap_loop(eval, &atom, &args[1], &args[2..])?;
    Ok(Value::Vector(Vector::from_vec(vec![old, new])))
}

/// `release-pending-sends`: dispatch the running action's buffered
/// nested sends now (they would otherwise release when the action
/// completes), answering how many dispatched; outside an action
/// the outbox is unarmed and this answers 0 (S5; oracle `h-*`).
/// The outbox stays armed, so sends after the release buffer
/// again; a failure later still discards whatever re-buffered.
fn native_release_pending_sends(
    eval: &mut Evaluator,
    args: &[Value],
) -> Result<Value, NativeError> {
    check_arity("clojure.core/release-pending-sends", args, &[0])?;
    let Some(outbox) = eval.agent_outbox.as_mut() else {
        return Ok(Value::Int(0));
    };
    let pending = std::mem::take(outbox);
    let count = i64::try_from(pending.len()).unwrap_or(i64::MAX);
    if pending.is_empty() {
        return Ok(Value::Int(0));
    }
    match eval.agent_pools_for_send()? {
        Some(pools) => release_outbox(pending, &pools),
        // Pools gone: each head still runs on its OWN executor
        // (upstream `releasePendingSends` → `enqueue` → `execute`
        // ignores the shutdown — only pool heads reject, like the
        // `enqueue_send_item` arms).
        None => {
            for (target, item) in pending {
                if let Some(head) = target.enqueue_nested(item) {
                    match head.exec.clone() {
                        ExecTarget::Pool => reject_head(&target, head),
                        ExecTarget::Custom(_) => {
                            let pools = eval.agent_pools_for_custom()?;
                            dispatch_head(&pools, &target, head);
                        }
                        ExecTarget::Nil => nil_executor_wedge(&target, head),
                    }
                }
            }
        }
    }
    Ok(Value::Int(count))
}

/// `await1`: await the agent iff it has outstanding actions
/// (queued or running), answering the agent itself (S5; oracle
/// `i-*`, `k-await1-*`). An idle agent skips the await — and
/// with it the in-action guard — exactly like the JVM decl.
fn native_await1(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/await1", args, &[1])?;
    let agent = as_agent(
        &args[0],
        "Cannot invoke \"clojure.lang.Agent.getQueueCount()\" because \"a\" is null",
    )?;
    if agent.queue_count() > 0 {
        check_not_in_action(eval)?;
        let (agents, rx) = send_barriers(eval, std::slice::from_ref(&args[0]))?;
        await_latches(&agents, &rx, None)?;
    }
    Ok(Value::Agent(agent))
}

/// Per-object `locking` monitors: 64 stripes shared by every
/// evaluator in the process, like the JVM's per-object
/// `synchronized` (fence 3b). Stripes keep the table fixed-size:
/// two objects sharing a shard only ever serialize, which is
/// timing, never semantics. `std::Mutex` is non-reentrant, so
/// ownership is tracked explicitly for nested `locking`.
const MONITOR_STRIPES: usize = 64;

struct MonitorShard {
    state: Mutex<ShardState>,
}

struct ShardState {
    owner: Option<thread::ThreadId>,
    count: u64,
}

/// The striped monitor table (one global; unit tests use local
/// instances for isolation).
pub(crate) struct StripedMonitors {
    shards: Vec<MonitorShard>,
}

impl StripedMonitors {
    fn new() -> Self {
        let mut shards = Vec::with_capacity(MONITOR_STRIPES);
        for _ in 0..MONITOR_STRIPES {
            shards.push(MonitorShard {
                state: Mutex::new(ShardState {
                    owner: None,
                    count: 0,
                }),
            });
        }
        Self { shards }
    }

    /// One acquisition attempt (reentrant for the owning thread).
    fn try_once(&self, key: u64) -> Option<LockingGuard<'_>> {
        let me = thread::current().id();
        let idx = key as usize % MONITOR_STRIPES;
        let mut state = clj_value::unpoison(self.shards[idx].state.lock());
        if state.owner.is_none_or(|owner| owner == me) {
            state.owner = Some(me);
            state.count += 1;
            Some(LockingGuard {
                table: self,
                shard: idx,
            })
        } else {
            None
        }
    }

    /// Hold the shard for `key` (reentrant on the calling thread;
    /// contended threads yield-spin — critical sections are short).
    fn acquire(&self, key: u64) -> LockingGuard<'_> {
        loop {
            if let Some(guard) = self.try_once(key) {
                return guard;
            }
            thread::yield_now();
        }
    }

    fn release(&self, shard: usize) {
        let mut state = clj_value::unpoison(self.shards[shard].state.lock());
        state.count -= 1;
        if state.count == 0 {
            state.owner = None;
        }
    }
}

static MONITORS: LazyLock<StripedMonitors> = LazyLock::new(StripedMonitors::new);

/// One held `locking` monitor: released on drop (Rust-side, so body
/// throws and panics both release — no `finally` needed).
pub(crate) struct LockingGuard<'a> {
    table: &'a StripedMonitors,
    shard: usize,
}

impl Drop for LockingGuard<'_> {
    fn drop(&mut self) {
        self.table.release(self.shard);
    }
}

/// Hash one `Debug` payload (lock keys for kinds without a minted
/// id or reachable allocation — same value always maps alike).
fn hash_debug(payload: &dyn std::fmt::Debug) -> u64 {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    format!("{payload:?}").hash(&mut hasher);
    hasher.finish()
}

/// Scalar monitor key `(tag, payload)` (split from [`monitor_key`]).
#[inline]
fn monitor_key_scalar(v: &Value) -> Option<(u64, u64)> {
    Some(match v {
        Value::Bool(b) => (1, u64::from(*b)),
        Value::Int(i) => (2, *i as u64),
        Value::Double(f) => (3, f.to_bits()),
        Value::Float(f) => (41, u64::from(f.to_bits())),
        Value::BigInt(b) => (4, hash_debug(b)),
        Value::BigInteger(b) => (5, hash_debug(b)),
        Value::BigDec(d) => (6, hash_debug(d)),
        Value::Ratio(r) => (7, hash_debug(r)),
        Value::Str(s) => (8, Arc::as_ptr(s) as *const () as usize as u64),
        Value::Char(c) => (9, u64::from(*c)),
        Value::Uuid(u) => (18, u.hi ^ u.lo),
        Value::Instant(t) => (19, t.millis as u64),
        _ => return None,
    })
}

/// Named, regex, URI, and structural value monitor key `(tag, payload)`.
#[inline]
fn monitor_key_named(v: &Value) -> Option<(u64, u64)> {
    Some(match v {
        // Symbols key by minted id (JVM identity): distinct-but-equal
        // symbols are distinct monitors, so a distinct exit IMSes
        // instead of releasing (gap #114). Clones preserve the id,
        // so same-binding enter/exit still match. Keywords stay
        // content-keyed (globally interned — content is identity).
        Value::Symbol(s) => (10, s.id()),
        Value::Keyword(k) => (11, hash_debug(&(k.namespace(), k.name()))),
        Value::List(l) => (12, l.id()),
        Value::Vector(v) => (13, v.id()),
        // Boxed kinds hash by content: `Box` clones deep-copy, so
        // heap addresses would key clones apart (the fx4 exit arg is
        // a fresh clone of the enter arg).
        Value::MapEntry { key, val, .. } => (14, hash_debug(&(key.as_ref(), val.as_ref()))),
        Value::Map(m) => (15, m.id()),
        Value::Set(s) => (16, s.id()),
        Value::Regex(r) => (17, Arc::as_ptr(r) as *const () as usize as u64),
        Value::Uri(u) => (20, u.id()),
        Value::TaggedLiteral { tag, form, .. } => (21, hash_debug(&(tag, form.as_ref()))),
        Value::ReaderConditional { form, splicing, .. } => {
            (22, hash_debug(&(form.as_ref(), splicing)))
        }
        _ => return None,
    })
}

/// Var/cell/executor monitor key `(tag, payload)`.
#[inline]
fn monitor_key_cell(v: &Value) -> Option<(u64, u64)> {
    Some(match v {
        Value::Var(v) => (23, v.id),
        Value::Unbound(u) => (24, u.var_id),
        Value::Throwable(t) => (25, t.id),
        Value::Transient(t) => (26, t.id()),
        Value::Atom(a) => (27, a.id()),
        Value::Delay(d) => (28, d.id()),
        Value::Future(f) => (29, f.id()),
        Value::Promise(p) => (30, p.id()),
        Value::Agent(a) => (31, a.id()),
        Value::Volatile(w) => (32, w.id()),
        Value::Ref(r) => (33, r.id()),
        Value::Executor(x) => (40, x.id()),
        _ => return None,
    })
}

/// The monitor-table key for a lockee: minted ids where they
/// exist, allocation addresses for shared heaps, value bits for
/// inline kinds (same object always maps alike; distinct objects
/// sharing a key only serialize — timing, never semantics).
/// Nil maps to 0, but both callers raise the synchronized-block
/// NPE first, so it never reaches the table.
pub(crate) fn monitor_key(v: &Value) -> u64 {
    const MIX: u64 = 0x9e37_79b9_7f4a_7c15;
    let (tag, payload): (u64, u64) = if let Some(pair) = monitor_key_scalar(v) {
        pair
    } else if let Some(pair) = monitor_key_named(v) {
        pair
    } else if let Some(pair) = monitor_key_cell(v) {
        pair
    } else {
        match v {
            Value::Extension(e) => (34, Arc::as_ptr(e) as *const () as usize as u64),
            Value::HostType(h) => (35, Arc::as_ptr(h) as usize as u64),
            Value::MultiFn(m) => (36, Arc::as_ptr(m) as usize as u64),
            Value::Class(c) => (37, Arc::as_ptr(c) as usize as u64),
            Value::Array(a) => (38, a.id()),
            Value::PrimitiveVector(p) => (39, hash_debug(&(p.elem(), p.len()))),
            _ => (0, 0),
        }
    };
    tag.wrapping_mul(MIX).wrapping_add(payload)
}

/// Hold the calling thread's monitor for `key` on the global table.
pub(crate) fn locking_acquire_key(key: u64) -> LockingGuard<'static> {
    MONITORS.acquire(key)
}

/// The `vreset!` nil-volatile NPE (`Volatile.reset` on a null `vol`).
const VRESET_NIL: &str =
    "Cannot invoke \"clojure.lang.Volatile.reset(Object)\" because \"vol\" is null";

/// A `Volatile` receiver: nil trips the `reset` NPE, anything else
/// non-volatile the `Volatile` cast (also the `vswap!` gate — the
/// macro expands through `vreset!`, which is where the JVM's
/// `^Volatile` checkcast lands).
fn as_volatile(v: &Value) -> Result<Volatile, NativeError> {
    match v {
        Value::Volatile(cell) => Ok(cell.clone()),
        Value::Nil => Err(npe(VRESET_NIL)),
        other => Err(cce_err(other, "clojure.lang.Volatile")),
    }
}

fn native_volatile(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/volatile!", args, &[1])?;
    Ok(Value::Volatile(Volatile::new(args[0].clone())))
}

fn native_volatile_pred(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/volatile?", args, &[1])?;
    Ok(Value::Bool(matches!(args[0], Value::Volatile(_))))
}

fn native_vreset(_eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/vreset!", args, &[2])?;
    let cell = as_volatile(&args[0])?;
    *cell.lock() = args[1].clone();
    Ok(args[1].clone())
}

/// The tap queue capacity (the JVM's `ArrayBlockingQueue(1024)`).
const TAP_QUEUE_CAPACITY: usize = 1024;

/// The tap dispatcher thread name (exactly, like the JVM).
const TAP_LOOP_NAME: &str = "clojure.core/tap-loop";

/// The lineage's tap system (S10): one registry set plus one bounded
/// FIFO queue, served by a single lazily started daemon dispatcher —
/// the JVM's `tapset` atom + `tapq` + `tap-loop` thread
/// (`docs/spec/zero-oos-s10-cells/specification.md` §1b). Per-lineage like
/// [`AgentSystem`] (one runtime is one lineage here); forked
/// evaluators share the system. The dispatcher thread is detached
/// (daemon), so tap tests never block suite exit.
pub struct TapSystem {
    inner: Mutex<TapInner>,
    tx: std::sync::OnceLock<mpsc::SyncSender<Value>>,
}

struct TapInner {
    /// The registry set (`=` dedup — fns compare by identity, like
    /// the JVM's set over `.equals`-less fns).
    taps: Vec<Value>,
    /// The queue's receiver (allocated on first `add-tap`/`tap>`, then taken
    /// by the dispatcher thread once it starts).
    rx: Option<mpsc::Receiver<Value>>,
    /// Whether the dispatcher is spawned (flipped before the spawn,
    /// so concurrent starters spawn exactly one thread; reset when
    /// the spawn fails, so a later call retries).
    started: bool,
}

impl TapSystem {
    /// An unstarted system (the queue and dispatcher spawn arrive on the first
    /// `add-tap`/`tap>`, keeping Lite/short runs free of a 1024-slot allocation).
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(TapInner {
                taps: Vec::new(),
                rx: None,
                started: false,
            }),
            tx: std::sync::OnceLock::new(),
        }
    }

    /// Start the dispatcher if it is not running (the `force
    /// tap-loop` analog): one daemon thread over a forked evaluator
    /// (bindings conveyed at start, like a future body). The loop
    /// holds a cloned handle, so it only ever reads the registry
    /// through the shared system.
    pub(crate) fn ensure_started(self: &Arc<Self>, eval: &Evaluator) -> Result<(), NativeError> {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if inner.started {
                return Ok(());
            }
            // The first start allocates the queue (runs that never tap
            // skip the 1024-slot channel); a retry after a failed spawn
            // keeps the pair (its receiver is still parked in `rx`).
            self.tx.get_or_init(|| {
                let (tx, rx) = mpsc::sync_channel(TAP_QUEUE_CAPACITY);
                inner.rx = Some(rx);
                tx
            });
            inner.started = true;
        }
        let child = eval.fork_for_thread(eval.clone_bindings());
        let sys = Arc::clone(self);
        let spawned = thread::Builder::new()
            .name(TAP_LOOP_NAME.to_owned())
            .spawn(move || {
                let rx = clj_value::unpoison(sys.inner.lock())
                    .rx
                    .take()
                    .expect("the single dispatcher takes the receiver");
                tap_loop(&sys, rx, child)
            });
        // Record the outcome: success keeps `started` (rewriting the
        // same `true` — the check-and-set above holds the lock, so
        // exactly one starter ever reaches this spawn); failure
        // resets it so a later call retries. Straight-line form (no
        // failure-only arm): thread-spawn failure is not triggerable
        // in tests, and this keeps every line on the executed path
        // with behavior identical to the match in all cases (the
        // handle still drops, detaching the daemon dispatcher).
        clj_value::unpoison(self.inner.lock()).started = spawned.is_ok();
        let _ = check_spawn(spawned)?;
        Ok(())
    }

    /// Snapshot the registry (the loop's per-item `@tapset`).
    fn snapshot(&self) -> Vec<Value> {
        clj_value::unpoison(self.inner.lock()).taps.clone()
    }

    /// Conj a tap (starting the loop first, like the JVM's
    /// `add-tap`); duplicates are set-absorbed. Returns nil.
    pub(crate) fn add_tap(
        self: &Arc<Self>,
        eval: &Evaluator,
        f: Value,
    ) -> Result<Value, NativeError> {
        self.ensure_started(eval)?;
        let mut inner = clj_value::unpoison(self.inner.lock());
        if !inner.taps.contains(&f) {
            inner.taps.push(f);
        }
        Ok(Value::Nil)
    }

    /// Disj a tap (no loop start, like the JVM's `remove-tap`).
    /// Returns nil.
    pub(crate) fn remove_tap(&self, f: &Value) -> Value {
        clj_value::unpoison(self.inner.lock())
            .taps
            .retain(|t| t != f);
        Value::Nil
    }

    /// Offer one item (starting the loop first, like the JVM's
    /// `tap>`): `true` with room, `false` past capacity (dropped,
    /// never blocking). No nil sentinel is needed (`Value::Nil` is
    /// a first-class queue item).
    pub(crate) fn offer(self: &Arc<Self>, eval: &Evaluator, x: Value) -> Result<bool, NativeError> {
        self.ensure_started(eval)?;
        // `ensure_started` allocated the queue. Past capacity the item
        // drops (`false`, never blocking); disconnection drops it all
        // the same (unreachable — the receiver lives on the dispatcher
        // thread, which loops forever).
        Ok(self.tx.get().is_some_and(|tx| tx.try_send(x).is_ok()))
    }
}

/// Run the dispatcher loop: take one item, snapshot the registry,
/// and call each tap inside a per-tap catch-all (the JVM's empty
/// `catch Throwable` — a throwing tap neither kills the loop nor
/// starves later taps).
fn tap_loop(sys: &Arc<TapSystem>, rx: mpsc::Receiver<Value>, mut child: Evaluator) {
    for item in rx {
        for tap in sys.snapshot() {
            let _ = child_call(&mut child, &tap, std::slice::from_ref(&item));
        }
    }
}

fn native_add_tap(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/add-tap", args, &[1])?;
    eval.tap_system().add_tap(eval, args[0].clone())
}

fn native_remove_tap(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/remove-tap", args, &[1])?;
    Ok(eval.tap_system().remove_tap(&args[0]))
}

fn native_tap(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/tap>", args, &[1])?;
    Ok(Value::Bool(eval.tap_system().offer(eval, args[0].clone())?))
}

fn native_set_send_executor(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    check_arity("clojure.core/set-agent-send-executor!", args, &[1])?;
    eval.set_send_executor(args[0].clone())?;
    Ok(args[0].clone())
}

fn native_set_send_off_executor(
    eval: &mut Evaluator,
    args: &[Value],
) -> Result<Value, NativeError> {
    check_arity("clojure.core/set-agent-send-off-executor!", args, &[1])?;
    eval.set_send_off_executor(args[0].clone())?;
    Ok(args[0].clone())
}

/// The S6A/S6B/S6C/S10 natives installed into `clojure.core` by
/// [`boot`](crate::ns::boot).
pub(crate) const CONC_NATIVES: &[(&str, NativeFnPtr)] = &[
    ("atom", native_atom),
    ("deref", native_deref),
    ("swap!", native_swap),
    ("reset!", native_reset),
    ("compare-and-set!", native_cas),
    ("add-watch", native_add_watch),
    ("remove-watch", native_remove_watch),
    ("realized?", native_realized),
    ("force", native_force),
    ("future-call", native_future_call),
    ("future?", native_future_pred),
    ("future-done?", native_future_done),
    ("future-cancel", native_future_cancel),
    ("promise", native_promise),
    ("deliver", native_deliver),
    ("agent", native_agent),
    ("send", native_send),
    ("send-off", native_send_off),
    ("send-via", native_send_via),
    ("executor", native_executor),
    ("await", native_await),
    ("await-for", native_await_for),
    ("agent-error", native_agent_error),
    ("restart-agent", native_restart_agent),
    ("shutdown-agents", native_shutdown_agents),
    ("set-error-handler!", native_set_error_handler),
    ("set-error-mode!", native_set_error_mode),
    ("error-handler", native_error_handler),
    ("error-mode", native_error_mode),
    ("future-cancelled?", native_future_cancelled),
    ("get-validator", native_get_validator),
    ("set-validator!", native_set_validator),
    ("reset-vals!", native_reset_vals),
    ("swap-vals!", native_swap_vals),
    ("release-pending-sends", native_release_pending_sends),
    ("await1", native_await1),
    ("volatile!", native_volatile),
    ("volatile?", native_volatile_pred),
    ("vreset!", native_vreset),
    ("add-tap", native_add_tap),
    ("remove-tap", native_remove_tap),
    ("tap>", native_tap),
    ("set-agent-send-executor!", native_set_send_executor),
    ("set-agent-send-off-executor!", native_set_send_off_executor),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executor_slots_validate_and_route() {
        // Gap-96: executors and nil install; anything else fails
        // the `ExecutorService` checkcast and installs nothing.
        // Unset fields route to the fixed pools.
        let sys = AgentSystem::new();
        assert!(matches!(sys.send_executor(), PoolField::Unset));
        assert!(matches!(sys.send_off_executor(), PoolField::Unset));
        assert!(matches!(sys.target_for(AgentPool::Send), ExecTarget::Pool));
        assert!(matches!(
            sys.target_for(AgentPool::SendOff),
            ExecTarget::Pool
        ));
        let ex = Executor::new().unwrap();
        sys.set_send_executor(Value::Executor(ex.clone())).unwrap();
        sys.set_send_off_executor(Value::Nil).unwrap();
        assert!(matches!(sys.send_executor(), PoolField::Custom(_)));
        assert!(matches!(sys.send_off_executor(), PoolField::Nil));
        assert!(matches!(
            sys.target_for(AgentPool::Send),
            ExecTarget::Custom(_)
        ));
        assert!(matches!(
            sys.target_for(AgentPool::SendOff),
            ExecTarget::Nil
        ));
        let err = sys
            .set_send_executor(Value::Keyword(Keyword::new(None, "kw")))
            .expect_err("non-executors fail the checkcast");
        assert_eq!(err.class, ThrowClass::ClassCastException);
        // The rejection installed nothing (the custom is still set).
        assert!(matches!(sys.send_executor(), PoolField::Custom(_)));
    }

    #[test]
    fn shutdown_throws_nil_fields_solo_first() {
        // Gap-96: a nil solo side throws before anything shuts; a
        // nil send side throws after the solo side ran; both nil
        // throws the solo NPE (probed `z-*`).
        let sys = AgentSystem::new();
        sys.set_send_executor(Value::Nil).unwrap();
        sys.set_send_off_executor(Value::Nil).unwrap();
        let err = sys.shutdown().expect_err("both nil throws");
        assert_eq!(err.class, ThrowClass::NullPointerException);
        assert!(err.message.contains("soloExecutor"));
        assert!(!sys.is_shutdown());

        let sys = AgentSystem::new();
        let ex = Executor::new().unwrap();
        sys.set_send_executor(Value::Nil).unwrap();
        sys.set_send_off_executor(Value::Executor(ex.clone()))
            .unwrap();
        let err = sys.shutdown().expect_err("nil send throws");
        assert_eq!(err.class, ThrowClass::NullPointerException);
        assert!(err.message.contains("pooledExecutor"));
        // The solo side ran (its custom shut) before the throw.
        assert!(ex.is_shutdown());
        assert!(sys.is_shutdown());

        // The exit latch never throws (nil sides skip).
        let sys = AgentSystem::new();
        sys.set_send_executor(Value::Nil).unwrap();
        sys.set_send_off_executor(Value::Nil).unwrap();
        sys.shutdown_for_exit();
        assert!(sys.is_shutdown());
    }

    #[test]
    fn join_all_skips_the_calling_thread() {
        // T1192 FX1: the exit join normally runs on main, but a
        // join requested off-thread must skip its own handle
        // instead of hanging on itself. The worker receives its
        // own handle over a channel (its spawner owns it first).
        let (send_handle, recv_handle) = std::sync::mpsc::channel();
        let (send_done, recv_done) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let own = recv_handle.recv().expect("own handle");
            join_all(vec![own]);
            send_done.send(()).expect("done");
        });
        send_handle.send(worker).expect("hand over");
        recv_done
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("join_all returned");
    }

    #[test]
    fn unwrap_thrown_recur_is_internal() {
        // Defense in depth: a `Recur` from the `throw`
        // constructor (impossible — it only builds `Throw`)
        // surfaces as an internal error.
        let t = unwrap_thrown(Signal::Recur(vec![]));
        assert_eq!(t.class, ThrowClass::Error);
        assert!(
            t.message
                .as_deref()
                .unwrap_or("")
                .contains("throw returned a recur signal")
        );
    }

    /// Fence 3b: distinct objects lock independently — key B
    /// acquires while a thread parks on key A (channel handshake,
    /// no timing asserts; keys 0 and 1 land on shards 0 and 1).
    #[test]
    fn striped_monitors_isolate_objects() {
        use std::sync::mpsc;
        let table = super::StripedMonitors::new();
        let (parked_tx, parked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        std::thread::scope(|s| {
            let shared = &table;
            s.spawn(move || {
                let _held = shared.acquire(0);
                parked_tx.send(()).unwrap();
                release_rx.recv().unwrap();
            });
            parked_rx.recv().unwrap();
            assert!(table.try_once(1).is_some(), "key B is independent of key A");
            assert!(table.try_once(0).is_none());
            release_tx.send(()).unwrap();
        });
    }

    /// Fence 3b: a contended acquire spins until release. The
    /// barrier makes contention certain (main holds the shard
    /// past it, so every waiter fails its first attempt) — no
    /// timing, fully deterministic.
    #[test]
    fn striped_monitors_block_until_release() {
        use std::sync::Barrier;
        let table = super::StripedMonitors::new();
        let barrier = Barrier::new(4);
        std::thread::scope(|s| {
            for _ in 0..3 {
                s.spawn(|| {
                    barrier.wait();
                    let _held = table.acquire(9);
                });
            }
            let held = table.acquire(9);
            barrier.wait();
            drop(held);
        });
    }

    /// Fence 3b: same-thread nesting re-enters; drops release.
    #[test]
    fn striped_monitors_reenter_and_release() {
        let table = super::StripedMonitors::new();
        let first = table.try_once(7).expect("free shard acquires");
        let second = table.try_once(7).expect("same thread re-enters");
        drop(first);
        drop(second);
        assert!(table.try_once(7).is_some());
    }

    /// Fence 3b: every value kind maps to a stable monitor key
    /// (same value always maps alike — the reentrancy
    /// prerequisite; distinct cells map distinctly).
    #[test]
    fn monitor_key_covers_every_kind() {
        use clj_value::{
            BigDec, ClassVal, Elem8, ExtensionValue, Instant as ValueInstant, List, MultiFn,
            PrimitiveVector, Transient, TransientKind, TransientVector, Unbound, Uri, Uuid,
            map_entry, new_set, reader_conditional, tagged_literal,
        };
        use std::any::Any;
        use std::hash::Hasher;
        #[derive(Debug)]
        struct DummyExt;
        impl clj_value::ExtensionValue for DummyExt {
            fn class_name(&self) -> String {
                "DummyExt".to_owned()
            }
            fn print(&self) -> String {
                "DummyExt".to_owned()
            }
            fn dyn_eq(&self, other: &dyn clj_value::ExtensionValue) -> bool {
                other.as_any().is::<DummyExt>()
            }
            fn dyn_hash(&self, state: &mut dyn Hasher) {
                state.write_u8(7);
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }
        let values = vec![
            Value::Nil,
            Value::Bool(true),
            Value::Int(1),
            Value::Double(1.5),
            Value::BigInt(Arc::new(num_bigint::BigInt::from(1))),
            Value::BigInteger(Arc::new(num_bigint::BigInt::from(2))),
            Value::BigDec(Arc::new(BigDec::parse("1.5").unwrap())),
            Value::Ratio(Arc::new(num_rational::BigRational::new(1.into(), 2.into()))),
            Value::Str(Arc::from("s")),
            Value::Char('c'),
            Value::Symbol(Symbol::new(None, "s")),
            Value::Keyword(Keyword::new(None, "k")),
            Value::List(List::from_vec(vec![])),
            Value::Vector(Vector::from_vec(vec![])),
            map_entry(Value::Nil, Value::Nil),
            Value::Map(new_map()),
            Value::Set(new_set()),
            Value::Regex(Arc::from("r")),
            Value::Uuid(Uuid::from_bits(1, 2)),
            Value::Instant(ValueInstant::from_millis(1)),
            Value::Uri(Box::new(Uri::parse("http://x").unwrap())),
            tagged_literal(Symbol::new(None, "t"), Value::Nil),
            reader_conditional(Value::Nil, false),
            Value::Var(Var {
                id: 9,
                sym: Symbol::new(None, "v"),
            }),
            Value::Unbound(Unbound {
                sym: Symbol::new(None, "u"),
                var_id: 7,
            }),
            Value::Throwable(std::sync::Arc::new(Throwable {
                id: 1,
                class: ThrowClass::RuntimeException,
                message: None,
                data: None,
                cause: None,
            })),
            Value::Transient(Transient::new(
                TransientKind::Vector(TransientVector::new()),
            )),
            Value::Atom(Atom::new(Value::Nil)),
            Value::Delay(Delay::new(Value::Nil)),
            Value::Future(Future::new()),
            Value::Promise(Promise::new()),
            Value::Agent(Agent::new(Value::Nil)),
            Value::Volatile(Volatile::new(Value::Nil)),
            Value::Ref(Ref::new(Value::Nil)),
            Value::Extension(Arc::new(DummyExt)),
            Value::MultiFn(Arc::new(MultiFn {
                name: Arc::from("m"),
                dispatch: Value::Nil,
                default: Value::Nil,
                methods: new_map(),
                prefers: new_map(),
                hierarchy: None,
            })),
            Value::Class(Arc::new(ClassVal::new(
                Arc::from("C"),
                false,
                Arc::from(vec![]),
            ))),
            Value::PrimitiveVector(PrimitiveVector::empty(Elem8::Boolean)),
        ];
        assert_eq!(values.len(), 38);
        for v in &values {
            assert_eq!(super::monitor_key(v), super::monitor_key(v));
            // Clone-stable: the fx4 exit arg is a fresh clone of the
            // enter arg, so clones must key alike (no heap
            // addresses — a mismatch spuriously fails the exit and
            // leaks the entered guard).
            assert_eq!(super::monitor_key(v), super::monitor_key(&v.clone()));
        }
        assert_eq!(super::monitor_key(&Value::Nil), 0);
        // Distinct cells map distinctly (HostType/Array ride the
        // integration table — their Rust constructors need
        // definition scaffolding).
        let a = Value::Atom(Atom::new(Value::Nil));
        let b = Value::Atom(Atom::new(Value::Nil));
        assert_ne!(super::monitor_key(&a), super::monitor_key(&b));
        // Gap #114: distinct-but-equal symbols key apart (minted
        // ids — the JVM's identity monitors), while separately
        // built equal keywords still key alike (interned).
        let s1 = Value::Symbol(Symbol::new(None, "g114"));
        let s2 = Value::Symbol(Symbol::new(None, "g114"));
        assert_ne!(super::monitor_key(&s1), super::monitor_key(&s2));
        let k1 = Value::Keyword(Keyword::new(None, "g114"));
        let k2 = Value::Keyword(Keyword::new(None, "g114"));
        assert_eq!(super::monitor_key(&k1), super::monitor_key(&k2));
        // Exercise the test double's trait surface (coverage floor).
        let ext = DummyExt;
        assert_eq!(ext.class_name(), "DummyExt");
        assert_eq!(ext.print(), "DummyExt");
        assert!(ext.dyn_eq(&DummyExt));
        assert!(ext.as_any().is::<DummyExt>());
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        let mut h2 = std::collections::hash_map::DefaultHasher::new();
        ext.dyn_hash(&mut h1);
        ext.dyn_hash(&mut h2);
        assert_eq!(h1.finish(), h2.finish());
    }

    #[test]
    #[should_panic(expected = "deref of an unsettled future")]
    fn future_outcome_pending_panics() {
        let _ = future_outcome(&FutureState::Pending);
    }

    #[test]
    fn child_outcome_maps_every_caught_shape() {
        let mut child = Evaluator::new_bare("user");
        assert!(matches!(
            child_outcome(Ok(Ok(Value::Int(1))), &mut child),
            Ok(Value::Int(1))
        ));
        let thrown = Throwable {
            id: 1,
            class: ThrowClass::Exception,
            message: Some(std::sync::Arc::from("boom")),
            data: None,
            cause: None,
        };
        assert!(child_outcome(Ok(Err(Signal::Throw(thrown))), &mut child).is_err());
        // The analyzer-impossible case: pins the helper's total
        // contract directly.
        let err = child_outcome(Ok(Err(Signal::Recur(vec![]))), &mut child).unwrap_err();
        assert_eq!(err.class, ThrowClass::Error);
        assert_eq!(err.message.as_deref(), Some("recur escaped its loop or fn"));
        let err = child_outcome(Err(Box::new("x")), &mut child).unwrap_err();
        assert_eq!(err.class, ThrowClass::Error);
        assert_eq!(err.message.as_deref(), Some("x"));
    }

    #[test]
    fn future_body_outcome_maps_every_caught_shape() {
        let mut child = Evaluator::new_bare("user");
        assert!(matches!(
            future_body_outcome(Ok(Ok(Value::Int(1))), &mut child),
            FutureOutcome::Value(Value::Int(1))
        ));
        let thrown = Throwable {
            id: 1,
            class: ThrowClass::Exception,
            message: Some(std::sync::Arc::from("boom")),
            data: None,
            cause: None,
        };
        assert!(matches!(
            future_body_outcome(Ok(Err(Signal::Throw(thrown))), &mut child),
            FutureOutcome::Failed(_)
        ));
        let out = future_body_outcome(Ok(Err(Signal::Recur(vec![]))), &mut child);
        assert!(
            matches!(out, FutureOutcome::Failed(t) if t.message.as_deref() == Some("recur escaped its loop or fn"))
        );
        let out = future_body_outcome(Err(Box::new("x")), &mut child);
        assert!(matches!(out, FutureOutcome::Failed(t) if t.message.as_deref() == Some("x")));
    }

    #[test]
    fn delay_outcome_caches_or_restores() {
        let delay = Delay::new(Value::Int(0));
        assert!(matches!(
            delay_outcome(Ok(Value::Int(1)), &delay, Value::Int(0)),
            Ok(Value::Int(1))
        ));
        assert!(matches!(*delay.lock(), DelayState::Realized(Value::Int(1))));
        let delay = Delay::new(Value::Int(0));
        let thrown = Throwable {
            id: 1,
            class: ThrowClass::Exception,
            message: Some(std::sync::Arc::from("boom")),
            data: None,
            cause: None,
        };
        assert!(matches!(
            delay_outcome(Err(Signal::Throw(thrown)), &delay, Value::Int(0)),
            Err(Signal::Throw(_))
        ));
        assert!(matches!(*delay.lock(), DelayState::Failed(_)));
        // The analyzer-impossible case: the thunk is restored, so a
        // retry re-runs.
        let delay = Delay::new(Value::Int(0));
        assert!(matches!(
            delay_outcome(Err(Signal::Recur(vec![])), &delay, Value::Int(7)),
            Err(Signal::Recur(_))
        ));
        assert!(matches!(*delay.lock(), DelayState::Pending(Value::Int(7))));
    }

    #[test]
    fn await_latches_ignores_failures_until_barriers() {
        // Fence 3c: failures never surface from the wait itself (the
        // JVM's latch waits through them) — a zero-agent wait
        // returns at once without consulting any cell.
        let (_, rx) = mpsc::channel();
        assert!(await_latches(&[], &rx, None).unwrap());
        assert!(await_latches(&[], &rx, Some(Duration::from_millis(1))).unwrap());
    }

    #[test]
    fn validation_outcome_maps_every_verdict() {
        assert!(validation_outcome(Ok(Value::Bool(true))).is_ok());
        assert!(validation_outcome(Ok(Value::Bool(false))).is_err());
        let thrown = Throwable {
            id: 1,
            class: ThrowClass::Exception,
            message: Some(std::sync::Arc::from("boom")),
            data: None,
            cause: None,
        };
        assert!(validation_outcome(Err(Signal::Throw(thrown))).is_err());
        // The analyzer-impossible case: funnels through the shared
        // signal mapping like any other non-throw.
        assert!(validation_outcome(Err(Signal::Recur(vec![]))).is_err());
    }

    #[test]
    fn spawn_failed_reports_native_thread_error() {
        assert_eq!(check_spawn(Ok(7)).expect("ok"), 7);
        let err = check_spawn::<()>(Err(std::io::Error::other("boom"))).expect_err("err");
        assert_eq!(err.class, ThrowClass::RuntimeException);
        assert_eq!(err.message, "unable to create native thread");
    }

    #[test]
    fn install_worker_pushes_started_handle() {
        let pools = AgentPools::create().expect("pool starts");
        let mut handles = Vec::new();
        let spawned = thread::spawn(|| {});
        AgentPools::install_worker(&pools, &mut handles, Ok(spawned)).expect("install");
        assert_eq!(handles.len(), 1);
        for handle in handles.drain(..) {
            let _ = handle.join();
        }
    }

    #[test]
    fn install_worker_spawn_failure_tears_down() {
        let pools = AgentPools::create().expect("pool starts");
        // A live handle proves the teardown joins what did start.
        let mut handles = vec![thread::spawn(|| {})];
        let err =
            AgentPools::install_worker(&pools, &mut handles, Err(std::io::Error::other("boom")))
                .expect_err("spawn failure errors");
        assert_eq!(err.class, ThrowClass::RuntimeException);
        assert_eq!(err.message, "unable to create native thread");
        assert!(handles.is_empty());
        assert!(clj_value::unpoison(pools.inner.lock()).send_tx.is_none());
    }

    /// A rejection probe: records the handler invocation.
    struct RecordReject {
        fired: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl AgentAction for RecordReject {
        fn run(&mut self, state: &Value) -> Result<Value, Throwable> {
            Ok(state.clone())
        }

        fn fire_watches(
            &mut self,
            _agent: &Value,
            _old: &Value,
            _new: &Value,
            _watches: &Map,
        ) -> Result<(), Throwable> {
            Ok(())
        }

        fn handle_error(&mut self, _handler: &Value, _agent: &Value, _error: &Throwable) {
            self.fired.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn record_reject_runs_and_fires() {
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut probe = RecordReject { fired };
        let state = Value::Int(7);
        let out = probe.run(&state).expect("run ok");
        assert_eq!(out, state);
        probe
            .fire_watches(&Value::Nil, &Value::Nil, &Value::Nil, &new_map())
            .expect("fires ok");
    }

    #[test]
    fn complete_sendoff_spawn_failure_rejects_head() {
        let pools = AgentPools::create().expect("pool starts");
        let agent = Agent::new(Value::Int(0));
        agent.lock().error_handler = Some(Value::Nil);
        let inner = pools.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (head_tx, _head_rx) = mpsc::channel::<QueuedAction>();
        let fired = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let head = QueuedAction {
            pool: AgentPool::SendOff,
            exec: ExecTarget::Pool,
            action: Box::new(RecordReject {
                fired: std::sync::Arc::clone(&fired),
            }),
        };
        complete_sendoff(
            inner,
            head_tx,
            &agent,
            head,
            Err(std::io::Error::other("boom")),
        );
        assert!(fired.load(Ordering::Relaxed));
    }

    #[test]
    fn monitor_key_covers_every_value_category() {
        let mut eval = crate::boot();
        let samples = eval
            .eval_source(
                r#"
                nil
                (do
                  (declare unb)
                  (def v-var 1)
                  (defmulti mf identity)
                  (defrecord R [x])
                  (let [exec (executor)
                        f (future 1)]
                    @f
                    [nil true 1 1.5 (float 1.5) 1N 1000000000000000000000000000000N 1.5M 1/2
                     "s" \a 's :k '(1) [1] (first {:a 1}) {:a 1} #{1} #"a"
                     #uuid "00000000-0000-0000-0000-000000000000"
                     #inst "2020-01-01T00:00:00Z"
                     (java.net.URI. "https://example.com")
                     #'v-var (ex-info "e" {}) (transient [])
                     (atom 1) (delay 1) f (promise) (agent 1) (volatile! 1) (ref 1)
                     (lazy-seq nil) (->R 1) mf String (int-array 1) (vector-of :int 1) exec]))
                "#,
            )
            .unwrap();
        for vec_val in samples {
            if let Value::Vector(items) = vec_val {
                for item in items.iter() {
                    let k = monitor_key(&item);
                    assert_eq!(k, monitor_key(&item.clone()));
                }
            }
        }
        // Cover Unbound, TaggedLiteral, ReaderConditional directly too.
        let unbound = Value::Unbound(clj_value::Unbound {
            sym: Symbol::new(None, "unb"),
            var_id: 99,
        });
        let tagged = Value::TaggedLiteral {
            tag: Box::new(Symbol::new(None, "t")),
            form: Box::new(Value::Int(1)),
            id: 1,
        };
        let cond = Value::ReaderConditional {
            form: Box::new(Value::Vector(clj_value::Vector::from_vec(vec![]))),
            splicing: false,
            id: 2,
        };
        assert_ne!(monitor_key(&unbound), 0);
        assert_ne!(monitor_key(&tagged), 0);
        assert_ne!(monitor_key(&cond), 0);
    }
}
