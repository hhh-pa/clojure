// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Transients (S3): bulk-build buffers mirroring
//! `TransientVector`/`TransientArrayMap`/`TransientHashSet`
//! (`docs/spec/t1174/probes/probe19.clj`).
//!
//! Every op validates the edit flag, exactly like the JVM: any use
//! after [`TransientVector::persistent`] (mutating ops, reads, or a
//! second `persistent`) raises
//! [`TransientError::UseAfterPersistent`]. Methods take `&mut self`,
//! so the borrow checker enforces the JVM's single-threaded-use
//! rule statically. `persistent` drops metadata (a fresh transient
//! carries none).

use std::cell::UnsafeCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::{FxBuildHasher, Map, PackedStrings, Set, Value, Vector, new_map, new_set};

/// A transient failure: exact JVM message + class (probe19). The
/// evaluator (S4) raises these with the same text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransientError {
    /// `Transient used after persistent! call` (any op after
    /// `persistent`, including reads and a second call).
    UseAfterPersistent,
    /// `Can't pop empty vector`.
    EmptyPop,
    /// `assoc!` past the end (empty message, like the JDK).
    IndexOutOfBounds,
}

impl TransientError {
    /// The JVM message text.
    #[must_use]
    pub fn message(&self) -> &'static str {
        match self {
            TransientError::UseAfterPersistent => "Transient used after persistent! call",
            TransientError::EmptyPop => "Can't pop empty vector",
            TransientError::IndexOutOfBounds => "",
        }
    }

    /// The JVM exception class.
    #[must_use]
    pub fn jvm_class(&self) -> &'static str {
        match self {
            TransientError::UseAfterPersistent => "java.lang.IllegalAccessError",
            TransientError::EmptyPop => "java.lang.IllegalStateException",
            TransientError::IndexOutOfBounds => "java.lang.IndexOutOfBoundsException",
        }
    }
}

impl fmt::Display for TransientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message())
    }
}

impl std::error::Error for TransientError {}

#[inline]
fn ensure(valid: bool) -> Result<(), TransientError> {
    if valid {
        Ok(())
    } else {
        Err(TransientError::UseAfterPersistent)
    }
}

/// Minimum length before an all-`Str` generic transient packs into flat
/// [`PackedStrings`], keeping small string vectors zero-alloc on `nth`.
const PACK_STR_MIN: usize = 256;

/// Transient vector storage: all-`Int` buffers ride packed (8
/// bytes per element), all-char buffers too (4 bytes), and long
/// all-`Str` buffers compact into [`PackedStrings`] past
/// [`PACK_STR_MIN`] (#271); an empty buffer takes the type of its
/// first item, and the first foreign value converts to generic.
#[derive(Clone, Debug)]
enum TransientItems {
    Ints(Vec<i64>),
    Doubles(Vec<f64>),
    Chars(Vec<char>),
    Strs(PackedStrings),
    Generic(Vec<Value>),
}

/// Compact `items` plus trailing `extra` into [`PackedStrings`] if every
/// item is `Value::Str` and the total byte length fits `limit`.
fn try_pack_strs_bounded(items: &[Value], extra: &str, limit: usize) -> Option<PackedStrings> {
    let mut total = extra.len();
    if total > limit {
        return None;
    }
    let mut ps = PackedStrings::with_capacity(items.len() + 1, total);
    for item in items {
        let Value::Str(s) = item else {
            return None;
        };
        if s.len() > limit - total {
            return None;
        }
        total += s.len();
        ps.try_push(s);
    }
    ps.try_push(extra);
    Some(ps)
}

fn put_generic(x: &mut Vec<Value>, idx: usize, v: Value) -> Option<TransientItems> {
    let packed = match &v {
        Value::Str(s) if idx == x.len() && x.len() == PACK_STR_MIN => {
            try_pack_strs_bounded(x, s, u32::MAX as usize)
        }
        _ => None,
    };
    match packed {
        Some(ps) => Some(TransientItems::Strs(ps)),
        None => {
            put_at(x, idx, v);
            None
        }
    }
}

fn put_ints(x: &mut Vec<i64>, idx: usize, v: Value) -> Option<TransientItems> {
    match v {
        Value::Int(n) => {
            put_at(x, idx, n);
            None
        }
        Value::Double(d) if x.is_empty() => Some(TransientItems::Doubles(vec![d])),
        Value::Char(c) if x.is_empty() => Some(TransientItems::Chars(vec![c])),
        v => Some(TransientItems::Generic(boxed_with(x, Value::Int, idx, v))),
    }
}

fn put_doubles(x: &mut Vec<f64>, idx: usize, v: Value) -> Option<TransientItems> {
    match v {
        Value::Double(d) => {
            put_at(x, idx, d);
            None
        }
        Value::Int(n) if x.is_empty() => Some(TransientItems::Ints(vec![n])),
        Value::Char(c) if x.is_empty() => Some(TransientItems::Chars(vec![c])),
        v => Some(TransientItems::Generic(boxed_with(
            x,
            Value::Double,
            idx,
            v,
        ))),
    }
}

fn put_chars(x: &mut Vec<char>, idx: usize, v: Value) -> Option<TransientItems> {
    match v {
        Value::Char(c) => {
            put_at(x, idx, c);
            None
        }
        Value::Int(n) if x.is_empty() => Some(TransientItems::Ints(vec![n])),
        Value::Double(d) if x.is_empty() => Some(TransientItems::Doubles(vec![d])),
        v => Some(TransientItems::Generic(boxed_with(x, Value::Char, idx, v))),
    }
}

fn put_strs(ps: &mut PackedStrings, idx: usize, v: Value) -> Option<TransientItems> {
    let appended = match &v {
        Value::Str(s) if idx == ps.len() => ps.try_push(s),
        _ => false,
    };
    if appended {
        return None;
    }
    let mut g = ps.to_values();
    put_at(&mut g, idx, v);
    Some(TransientItems::Generic(g))
}

impl TransientItems {
    /// Put `v` at `idx` (`idx == len` appends; callers bound `idx`):
    /// an empty packed buffer retypes to `v`'s type, a foreign value
    /// converts a packed buffer to generic.
    #[inline]
    fn put(&mut self, idx: usize, v: Value) {
        let converted = match self {
            TransientItems::Generic(x) => put_generic(x, idx, v),
            TransientItems::Ints(x) => put_ints(x, idx, v),
            TransientItems::Doubles(x) => put_doubles(x, idx, v),
            TransientItems::Chars(x) => put_chars(x, idx, v),
            TransientItems::Strs(ps) => put_strs(ps, idx, v),
        };
        if let Some(next) = converted {
            *self = next;
        }
    }

    #[inline]
    fn len(&self) -> usize {
        match self {
            TransientItems::Ints(x) => x.len(),
            TransientItems::Doubles(x) => x.len(),
            TransientItems::Chars(x) => x.len(),
            TransientItems::Strs(ps) => ps.len(),
            TransientItems::Generic(x) => x.len(),
        }
    }
}

/// A packed buffer boxed to values, with `v` put at `idx`.
fn boxed_with<T: Copy>(x: &[T], box_item: fn(T) -> Value, idx: usize, v: Value) -> Vec<Value> {
    let mut g: Vec<Value> = x.iter().map(|n| box_item(*n)).collect();
    put_at(&mut g, idx, v);
    g
}

/// Append `v` with 1.5x growth past 256 KiB so large transients avoid
/// 2x doubling spikes without fragmenting smaller allocator size classes.
#[inline]
fn push_tight<T>(x: &mut Vec<T>, v: T) {
    let min_cap = (256 * 1024) / std::mem::size_of::<T>().max(1);
    if x.len() == x.capacity() && x.capacity() >= min_cap {
        x.reserve_exact(x.capacity() / 2);
    }
    x.push(v);
}

/// Set `x[idx]`, or append at `idx == len`.
#[inline]
fn put_at<T>(x: &mut Vec<T>, idx: usize, v: T) {
    if idx == x.len() {
        push_tight(x, v);
    } else {
        x[idx] = v;
    }
}

/// A transient vector: `conj!`/`pop!`/`assoc!` buffer.
#[derive(Clone, Debug)]
pub struct TransientVector {
    items: TransientItems,
    valid: bool,
}

impl TransientVector {
    /// An empty transient vector.
    #[must_use]
    pub fn new() -> Self {
        Self {
            items: TransientItems::Ints(Vec::new()),
            valid: true,
        }
    }

    /// A transient vector initialized with packed `Int` items.
    #[must_use]
    pub fn from_ints(xs: Vec<i64>) -> Self {
        Self {
            items: TransientItems::Ints(xs),
            valid: true,
        }
    }

    /// A transient vector initialized with packed `Double` items.
    #[must_use]
    pub fn from_doubles(xs: Vec<f64>) -> Self {
        Self {
            items: TransientItems::Doubles(xs),
            valid: true,
        }
    }

    /// A transient over `v`'s items.
    #[must_use]
    pub fn from_vector(v: &Vector) -> Self {
        let items = match v.typed_items() {
            Some(crate::value::TypedItems::Ints(x)) => TransientItems::Ints(x),
            Some(crate::value::TypedItems::Doubles(x)) => TransientItems::Doubles(x),
            Some(crate::value::TypedItems::Chars(x)) => TransientItems::Chars(x),
            Some(crate::value::TypedItems::Strs(ps)) => TransientItems::Strs(ps),
            None => TransientItems::Generic(v.iter().collect()),
        };
        Self { items, valid: true }
    }

    /// A transient over an owned `v`'s items, stealing unique buffers
    /// where available without reallocating.
    #[must_use]
    pub fn from_vector_owned(v: Vector) -> Self {
        let items = match v.into_typed_items() {
            Ok(crate::value::TypedItems::Ints(x)) => TransientItems::Ints(x),
            Ok(crate::value::TypedItems::Doubles(x)) => TransientItems::Doubles(x),
            Ok(crate::value::TypedItems::Chars(x)) => TransientItems::Chars(x),
            Ok(crate::value::TypedItems::Strs(ps)) => TransientItems::Strs(ps),
            Err(v) => TransientItems::Generic(v.into_vec()),
        };
        Self { items, valid: true }
    }

    #[inline]
    fn check(&self) -> Result<(), TransientError> {
        ensure(self.valid)
    }

    /// Append one value (`conj!` takes exactly one; arity is the
    /// core fn's job in S5). A foreign value into a packed buffer
    /// converts it to generic in place (the foreign value stays, so
    /// the buffer never re-packs).
    #[inline]
    pub fn conj(&mut self, v: Value) -> Result<(), TransientError> {
        self.check()?;
        let len = self.items.len();
        self.items.put(len, v);
        Ok(())
    }

    /// Drop the last value (empty errors).
    #[inline]
    pub fn pop(&mut self) -> Result<(), TransientError> {
        self.check()?;
        let empty = match &mut self.items {
            TransientItems::Ints(x) => x.pop().is_none(),
            TransientItems::Doubles(x) => x.pop().is_none(),
            TransientItems::Chars(x) => x.pop().is_none(),
            TransientItems::Strs(ps) => !ps.pop(),
            TransientItems::Generic(x) => x.pop().is_none(),
        };
        if empty {
            return Err(TransientError::EmptyPop);
        }
        Ok(())
    }

    /// Set index `idx` (`idx == len` appends, past that errors).
    #[inline]
    pub fn assoc(&mut self, idx: usize, v: Value) -> Result<(), TransientError> {
        self.check()?;
        if idx > self.items.len() {
            return Err(TransientError::IndexOutOfBounds);
        }
        self.items.put(idx, v);
        Ok(())
    }

    /// Append one integer (`conj!` fast path).
    #[inline]
    pub fn conj_int(&mut self, n: i64) -> Result<(), TransientError> {
        self.check()?;
        match &mut self.items {
            TransientItems::Ints(x) => {
                x.push(n);
                Ok(())
            }
            _ => self.conj(Value::Int(n)),
        }
    }

    /// Set index `idx` to an integer (`idx == len` appends, past that errors).
    #[inline]
    pub fn assoc_int(&mut self, idx: usize, n: i64) -> Result<(), TransientError> {
        self.check()?;
        match &mut self.items {
            TransientItems::Ints(x) => {
                if idx > x.len() {
                    return Err(TransientError::IndexOutOfBounds);
                }
                put_at(x, idx, n);
                Ok(())
            }
            _ => self.assoc(idx, Value::Int(n)),
        }
    }

    /// Read index `idx` (`None` past the end).
    #[inline]
    pub fn nth(&self, idx: usize) -> Result<Option<Value>, TransientError> {
        self.check()?;
        Ok(match &self.items {
            TransientItems::Ints(x) => x.get(idx).map(|n| Value::Int(*n)),
            TransientItems::Doubles(x) => x.get(idx).map(|d| Value::Double(*d)),
            TransientItems::Chars(x) => x.get(idx).map(|c| Value::Char(*c)),
            TransientItems::Strs(ps) => ps.get_str(idx).map(|s| Value::Str(Arc::from(s))),
            TransientItems::Generic(x) => x.get(idx).cloned(),
        })
    }

    /// The item count.
    #[inline]
    pub fn len(&self) -> Result<usize, TransientError> {
        self.check()?;
        Ok(self.items.len())
    }

    /// Whether the vector is empty.
    #[inline]
    pub fn is_empty(&self) -> Result<bool, TransientError> {
        Ok(self.len()? == 0)
    }

    /// Whether the buffer is still packed (all-`Int`, all-`Double`, all-char, or all-`Str`).
    #[must_use]
    /// `(assoc-in t [row col] v)` over a vector of vectors (#277, the
    /// scalar loop tier's owned matrices): set item `col` of the vector
    /// at `row`, copy-on-write (in place when nothing else holds the
    /// row, else on a copy, so no other value sees the change). The
    /// replaced item, or `None` (nothing changed) when the transient
    /// is invalid, the item at `row` is not a vector or `col` is not
    /// one of its indexes.
    pub fn assoc_in_row(&mut self, row: usize, col: usize, v: Value) -> Option<Value> {
        self.valid.then_some(())?;
        let TransientItems::Generic(rows) = &mut self.items else {
            return None;
        };
        let Some(Value::Vector(r)) = rows.get_mut(row) else {
            return None;
        };
        r.replace_nth_mut(col, v)
    }

    /// Read index `idx` (`None` past the end or when invalidated).
    #[inline(always)]
    pub fn nth_opt(&self, idx: usize) -> Option<Value> {
        if !self.valid {
            return None;
        }
        match &self.items {
            TransientItems::Ints(x) => x.get(idx).map(|n| Value::Int(*n)),
            TransientItems::Doubles(x) => x.get(idx).map(|d| Value::Double(*d)),
            TransientItems::Chars(x) => x.get(idx).map(|c| Value::Char(*c)),
            TransientItems::Strs(ps) => ps.get_str(idx).map(|s| Value::Str(Arc::from(s))),
            TransientItems::Generic(x) => x.get(idx).cloned(),
        }
    }

    /// The item at `idx` read in place through `f` (typed storage
    /// passes a stack copy): `None` past the end or when
    /// invalidated. The clone-free read for callers that only
    /// inspect the item.
    #[inline(always)]
    pub fn read_at<R>(&self, idx: usize, f: impl FnOnce(&Value) -> Option<R>) -> Option<R> {
        if !self.valid {
            return None;
        }
        match &self.items {
            TransientItems::Ints(x) => f(&Value::Int(*x.get(idx)?)),
            TransientItems::Doubles(x) => f(&Value::Double(*x.get(idx)?)),
            TransientItems::Chars(x) => f(&Value::Char(*x.get(idx)?)),
            TransientItems::Strs(ps) => f(&Value::Str(Arc::from(ps.get_str(idx)?))),
            TransientItems::Generic(x) => f(x.get(idx)?),
        }
    }

    /// Borrow or copy out the element at `idx` without building a
    /// temporary [`Value`] (`None` when invalidated or past the end).
    #[inline(always)]
    #[must_use]
    pub fn get_val_ref(&self, idx: usize) -> Option<crate::ValueRef<'_>> {
        if !self.valid {
            return None;
        }
        match &self.items {
            TransientItems::Ints(x) => x.get(idx).copied().map(crate::ValueRef::Int),
            TransientItems::Doubles(x) => x.get(idx).copied().map(crate::ValueRef::Double),
            TransientItems::Chars(x) => x.get(idx).copied().map(crate::ValueRef::Char),
            TransientItems::Strs(ps) => ps.get_str(idx).map(crate::ValueRef::Str),
            TransientItems::Generic(x) => x.get(idx).map(crate::ValueRef::Ref),
        }
    }

    /// Move the item at `idx` out of a generic buffer, leaving `nil`
    /// until the caller writes it back with [`assoc`](Self::assoc)
    /// (`None` when invalidated, packed, or out of bounds). The VM's
    /// fused `(assoc! t k (conj (nth t k) x))` updates the moved item
    /// in place, where a cloned read would leave it shared and make
    /// `conj` copy it whole.
    #[inline]
    pub fn take_at(&mut self, idx: usize) -> Option<Value> {
        if !self.valid {
            return None;
        }
        match &mut self.items {
            TransientItems::Generic(x) => x
                .get_mut(idx)
                .map(|slot| std::mem::replace(slot, Value::Nil)),
            _ => None,
        }
    }

    /// Set index `idx` to an integer, returning `false` on error.
    #[inline(always)]
    pub fn assoc_int_opt(&mut self, idx: usize, n: i64) -> bool {
        if !self.valid {
            return false;
        }
        match &mut self.items {
            TransientItems::Ints(x) => {
                if idx > x.len() {
                    return false;
                }
                put_at(x, idx, n);
                true
            }
            _ => self.assoc(idx, Value::Int(n)).is_ok(),
        }
    }

    /// Set index `idx` of a packed-int buffer to `n` (`idx == len`
    /// appends), answering the replaced integer (`Some(None)` for an
    /// append). `None` changes nothing: invalidated, another buffer,
    /// or `idx` past the end (the caller's general road).
    #[inline(always)]
    pub fn swap_int(&mut self, idx: usize, n: i64) -> Option<Option<i64>> {
        match &mut self.items {
            TransientItems::Ints(x) if self.valid && idx < x.len() => {
                Some(Some(std::mem::replace(&mut x[idx], n)))
            }
            TransientItems::Ints(x) if self.valid && idx == x.len() => {
                x.push(n);
                Some(None)
            }
            _ => None,
        }
    }

    /// Append an integer, returning `false` on error.
    #[inline(always)]
    pub fn conj_int_opt(&mut self, n: i64) -> bool {
        if !self.valid {
            return false;
        }
        match &mut self.items {
            TransientItems::Ints(x) => {
                push_tight(x, n);
                true
            }
            _ => self.conj(Value::Int(n)).is_ok(),
        }
    }

    /// Append an integer only when packed `Ints` already has spare
    /// capacity (`false` when reallocation, non-int buffer, or
    /// invalidation occurs; avoids heap growth and `Value` drop glue).
    #[inline(always)]
    pub fn conj_int_no_grow(&mut self, n: i64) -> bool {
        if !self.valid {
            return false;
        }
        if let TransientItems::Ints(x) = &mut self.items {
            if x.len() < x.capacity() {
                x.push(n);
                return true;
            }
        }
        false
    }

    /// The packed integer at `idx` (`None` when out of bounds, not packed
    /// `Ints`, or invalidated). The undo log reads an overwritten item here.
    #[inline(always)]
    pub fn int_at(&self, idx: usize) -> Option<i64> {
        if !self.valid {
            return None;
        }
        match &self.items {
            TransientItems::Ints(x) => x.get(idx).copied(),
            _ => None,
        }
    }

    /// Overwrite an existing packed integer slot in bounds, or append when
    /// `idx == len` and capacity allows (`false` when out of bounds,
    /// reallocation needed, non-int buffer, or invalidated; zero allocation).
    #[inline(always)]
    pub fn assoc_int_in_bounds(&mut self, idx: usize, n: i64) -> bool {
        if !self.valid {
            return false;
        }
        if let TransientItems::Ints(x) = &mut self.items {
            if let Some(slot) = x.get_mut(idx) {
                *slot = n;
                return true;
            }
            if idx == x.len() && x.len() < x.capacity() {
                x.push(n);
                return true;
            }
        }
        false
    }

    /// Append a `Double` only when packed `Doubles` already has spare
    /// capacity (`false` when reallocation, non-double buffer, or
    /// invalidation occurs; zero allocation and panic-free for `clj-bc`).
    #[inline(always)]
    pub fn conj_double_no_grow(&mut self, d: f64) -> bool {
        if !self.valid {
            return false;
        }
        if let TransientItems::Doubles(x) = &mut self.items {
            if x.len() < x.capacity() {
                x.push(d);
                return true;
            }
        }
        false
    }

    /// Overwrite an existing packed `Double` slot in bounds (`false` when out
    /// of bounds, non-double buffer, or invalidated; zero allocation, zero drop
    /// glue, panic-free for `clj-bc` bitcode).
    #[inline(always)]
    pub fn assoc_double_in_bounds(&mut self, idx: usize, d: f64) -> bool {
        if !self.valid {
            return false;
        }
        if let TransientItems::Doubles(x) = &mut self.items {
            if let Some(slot) = x.get_mut(idx) {
                *slot = d;
                return true;
            }
        }
        false
    }

    /// Overwrite an existing POD slot in a generic transient buffer with a
    /// `Bool` (`false` when out of bounds, non-generic, invalidated, or the
    /// overwritten slot holds a heap value; zero allocation, zero drop glue,
    /// panic-free for `clj-bc` bitcode).
    #[inline(always)]
    pub fn assoc_bool_in_bounds(&mut self, idx: usize, b: bool) -> bool {
        if !self.valid {
            return false;
        }
        if let TransientItems::Generic(x) = &mut self.items {
            if let Some(slot) = x.get_mut(idx) {
                if matches!(
                    slot,
                    Value::Nil
                        | Value::Bool(_)
                        | Value::Int(_)
                        | Value::Double(_)
                        | Value::Float(_)
                        | Value::Char(_)
                ) {
                    std::mem::forget(std::mem::replace(slot, Value::Bool(b)));
                    return true;
                }
            }
        }
        false
    }

    /// Borrow the packed integer slice mutably when valid and packed-`Int`.
    #[inline(always)]
    pub fn ints_mut(&mut self) -> Option<&mut [i64]> {
        if !self.valid {
            return None;
        }
        match &mut self.items {
            TransientItems::Ints(x) => Some(x.as_mut_slice()),
            _ => None,
        }
    }

    /// Borrow the packed `f64` slice mutably when valid and packed-`Double`.
    #[inline(always)]
    pub fn doubles_mut(&mut self) -> Option<&mut [f64]> {
        if !self.valid {
            return None;
        }
        match &mut self.items {
            TransientItems::Doubles(x) => Some(x.as_mut_slice()),
            _ => None,
        }
    }

    /// Whether this transient is valid and holds packed `Ints`. A boxed append
    /// of an int keeps such a buffer packed, so its undo is a plain pop.
    #[inline(always)]
    pub fn is_int_packed(&self) -> bool {
        self.valid && matches!(self.items, TransientItems::Ints(_))
    }

    /// Pop the last item from a packed scalar buffer (`false` when
    /// empty, generic, or invalidated; touches no `Value` drop glue).
    #[inline(always)]
    pub fn pop_scalar_opt(&mut self) -> bool {
        if !self.valid {
            return false;
        }
        match &mut self.items {
            TransientItems::Ints(x) => x.pop().is_some(),
            TransientItems::Doubles(x) => x.pop().is_some(),
            TransientItems::Chars(x) => x.pop().is_some(),
            TransientItems::Strs(_) | TransientItems::Generic(_) => false,
        }
    }

    pub fn is_packed(&self) -> bool {
        !matches!(self.items, TransientItems::Generic(_))
    }

    /// Freeze into a persistent vector (invalidates this transient).
    pub fn persistent(&mut self) -> Result<Vector, TransientError> {
        self.check()?;
        self.valid = false;
        let items = std::mem::replace(&mut self.items, TransientItems::Ints(Vec::new()));
        // Zero-copy for packed runs (no re-scan); growth slack is shed
        // first — the frozen vector never grows, and generic buffers shed
        // excess capacity before trie construction so peak stays tight.
        Ok(match items {
            TransientItems::Ints(mut x) => {
                shed_slack(&mut x);
                Vector::from_flat_ints(x)
            }
            TransientItems::Doubles(mut x) => {
                shed_slack(&mut x);
                Vector::from_flat_doubles(x)
            }
            TransientItems::Chars(mut x) => {
                shed_slack(&mut x);
                Vector::from_flat_chars(x)
            }
            TransientItems::Strs(mut ps) => {
                ps.shed_slack();
                Vector::from_packed_strs(ps)
            }
            TransientItems::Generic(mut x) => {
                shed_slack(&mut x);
                Vector::from_vec(x)
            }
        })
    }
}

impl Default for TransientVector {
    fn default() -> Self {
        Self::new()
    }
}

/// Release excess capacity above `1024` trailing slots before freezing.
fn shed_slack<T>(items: &mut Vec<T>) {
    if items.capacity() - items.len() > 1024 {
        items.shrink_to_fit();
    }
}

/// The simulated array capacity growth
/// (`TransientArrayMap.newCapacity`: `min(ceil(n*1.65),128)`, even).
fn transient_capacity(n: usize) -> usize {
    let grown = ((n as f64 * 1.65).ceil() as usize).min(128);
    grown + (grown & 1)
}

/// A transient map: `assoc!`/`dissoc!` buffer with insertion-ordered
/// freeze while the result stays shaped (re-assoc keeps the
/// original key and position); bigger freezes iterate the trie's
/// own order, like every plain hash-map.
///
/// `len`/`cap` simulate the JVM array (slots, 2 per pair):
/// appends below capacity never promote; a full array promotes to
/// hash when holding 128 slots or receiving a non-keyword key,
/// else grows (`newCapacity`) for keyword keys. A hash source
/// starts promoted. `dissoc!` swap-removes (the JVM moves the last
/// pair into the hole).
#[derive(Clone, Debug)]
enum TransientMapStorage {
    Small {
        entries: Vec<(Value, Value)>,
    },
    Promoted {
        map: HashMap<Value, Value, FxBuildHasher>,
    },
}

#[derive(Clone, Debug)]
pub struct TransientMap {
    storage: TransientMapStorage,
    valid: bool,
    len: usize,
    cap: usize,
    promoted: bool,
}

#[allow(clippy::mutable_key_type)]
impl TransientMap {
    /// An empty transient map.
    #[must_use]
    pub fn new() -> Self {
        Self {
            storage: TransientMapStorage::Small {
                entries: Vec::new(),
            },
            valid: true,
            len: 0,
            cap: 16,
            promoted: false,
        }
    }

    /// A transient over `m`'s entries (iteration order kept —
    /// insertion for shaped maps, the trie's own for hashed ones;
    /// hash sources start promoted with their exact array size).
    #[must_use]
    pub fn from_map(m: &Map) -> Self {
        if m.is_hashy() {
            let mut map = HashMap::with_capacity_and_hasher(m.size(), FxBuildHasher::default());
            for (k, v) in m.iter() {
                map.insert(k.clone(), v.clone());
            }
            Self {
                storage: TransientMapStorage::Promoted { map },
                valid: true,
                len: m.size() * 2,
                cap: (m.size() * 2).max(16),
                promoted: true,
            }
        } else {
            let mut entries = Vec::with_capacity(m.size());
            for (k, v) in m.iter() {
                entries.push((k.clone(), v.clone()));
            }
            Self {
                storage: TransientMapStorage::Small { entries },
                valid: true,
                len: m.size() * 2,
                cap: (m.size() * 2).max(16),
                promoted: false,
            }
        }
    }

    fn check(&self) -> Result<(), TransientError> {
        ensure(self.valid)
    }

    /// Whether this is a hash transient (promoted or hash-born).
    #[must_use]
    pub fn is_hashy(&self) -> bool {
        self.promoted
    }

    /// Assoc a key/value pair.
    pub fn assoc(&mut self, k: Value, v: Value) -> Result<(), TransientError> {
        self.check()?;
        match &mut self.storage {
            TransientMapStorage::Promoted { map } => {
                map.insert(k, v);
            }
            TransientMapStorage::Small { entries } => {
                if let Some(pair) = entries.iter_mut().find(|(ek, _)| ek == &k) {
                    pair.1 = v;
                    return Ok(());
                }
                let promote = !self.promoted
                    && (self.len >= 128 || (self.len >= 16 && !matches!(k, Value::Keyword(_))));
                if promote {
                    self.promoted = true;
                    let mut map = HashMap::with_capacity_and_hasher(
                        entries.len() + 1,
                        FxBuildHasher::default(),
                    );
                    for (ek, ev) in std::mem::take(entries) {
                        map.insert(ek, ev);
                    }
                    map.insert(k, v);
                    self.storage = TransientMapStorage::Promoted { map };
                } else {
                    if self.len < self.cap {
                        self.len += 2;
                    } else {
                        self.cap = transient_capacity(self.cap);
                        self.len += 2;
                    }
                    entries.push((k, v));
                }
            }
        }
        Ok(())
    }

    /// Drop a key (missing is a no-op; the last pair moves into the
    /// hole, like the JVM).
    pub fn dissoc(&mut self, k: &Value) -> Result<(), TransientError> {
        self.check()?;
        match &mut self.storage {
            TransientMapStorage::Promoted { map } => {
                map.remove(k);
            }
            TransientMapStorage::Small { entries } => {
                if let Some(i) = entries.iter().position(|(ek, _)| ek == k) {
                    entries.swap_remove(i);
                    self.len = self.len.saturating_sub(2);
                }
            }
        }
        Ok(())
    }

    /// Look up a key.
    pub fn get(&self, k: &Value) -> Result<Option<&Value>, TransientError> {
        self.check()?;
        match &self.storage {
            TransientMapStorage::Promoted { map } => Ok(map.get(k)),
            TransientMapStorage::Small { entries } => {
                Ok(entries.iter().find(|(ek, _)| ek == k).map(|(_, ev)| ev))
            }
        }
    }

    /// The entry count.
    pub fn len(&self) -> Result<usize, TransientError> {
        self.check()?;
        match &self.storage {
            TransientMapStorage::Promoted { map } => Ok(map.len()),
            TransientMapStorage::Small { entries, .. } => Ok(entries.len()),
        }
    }

    /// Whether the map is empty.
    pub fn is_empty(&self) -> Result<bool, TransientError> {
        Ok(self.len()? == 0)
    }

    /// Freeze into a persistent map (invalidates this transient).
    /// The class comes from the promotion simulation, never the
    /// content (an unpromoted array keeps array class at any size).
    pub fn persistent(&mut self) -> Result<Map, TransientError> {
        self.check()?;
        self.valid = false;
        match std::mem::replace(
            &mut self.storage,
            TransientMapStorage::Small {
                entries: Vec::new(),
            },
        ) {
            TransientMapStorage::Promoted { map } => {
                let mut keys = Vec::with_capacity(map.len());
                let mut vals = Vec::with_capacity(map.len());
                for (k, v) in map {
                    keys.push(k);
                    vals.push(v);
                }
                Ok(Map::from_parts(keys, vals, true))
            }
            TransientMapStorage::Small { entries, .. } => {
                let mut map = new_map();
                for (k, v) in entries {
                    map = map.insert(k, v);
                }
                Ok(map.with_hashy(self.promoted))
            }
        }
    }
}

impl Default for TransientMap {
    fn default() -> Self {
        Self::new()
    }
}

/// Storage strategy for transient sets: linear scan for small sets ($\le 16$
/// members) avoiding hash set allocation, promoted to a hash set beyond that.
#[derive(Clone, Debug)]
enum TransientSetStorage {
    Small(Vec<Value>),
    Promoted {
        members: Vec<Value>,
        index: HashSet<Value, FxBuildHasher>,
    },
}

/// A transient set: `conj!`/`disj!` buffer with insertion-ordered
/// freeze (re-conj keeps the original member).
#[derive(Clone, Debug)]
pub struct TransientSet {
    storage: TransientSetStorage,
    valid: bool,
}

#[allow(clippy::mutable_key_type)]
impl TransientSet {
    /// An empty transient set.
    #[must_use]
    pub fn new() -> Self {
        Self {
            storage: TransientSetStorage::Small(Vec::new()),
            valid: true,
        }
    }

    /// A transient over `s`'s members (insertion order kept).
    #[must_use]
    pub fn from_set(s: &Set) -> Self {
        if s.size() >= 16 {
            let mut index = HashSet::with_capacity_and_hasher(s.size(), FxBuildHasher::default());
            let mut members = Vec::with_capacity(s.size());
            for m in s.iter() {
                index.insert(m.clone());
                members.push(m.clone());
            }
            Self {
                storage: TransientSetStorage::Promoted { members, index },
                valid: true,
            }
        } else {
            let mut members = Vec::with_capacity(s.size());
            for m in s.iter() {
                members.push(m.clone());
            }
            Self {
                storage: TransientSetStorage::Small(members),
                valid: true,
            }
        }
    }

    fn check(&self) -> Result<(), TransientError> {
        ensure(self.valid)
    }

    /// Add a member (present is a no-op, keeping the original).
    pub fn conj(&mut self, v: Value) -> Result<(), TransientError> {
        self.check()?;
        match &mut self.storage {
            TransientSetStorage::Small(members) => {
                if members.contains(&v) {
                    return Ok(());
                }
                if members.len() >= 16 {
                    let mut index = HashSet::with_capacity_and_hasher(
                        members.len() + 1,
                        FxBuildHasher::default(),
                    );
                    for m in members.iter() {
                        index.insert(m.clone());
                    }
                    index.insert(v.clone());
                    let mut m = std::mem::take(members);
                    m.push(v);
                    self.storage = TransientSetStorage::Promoted { members: m, index };
                } else {
                    members.push(v);
                }
            }
            TransientSetStorage::Promoted { members, index } => {
                if index.insert(v.clone()) {
                    members.push(v);
                }
            }
        }
        Ok(())
    }

    /// Drop a member (missing is a no-op).
    pub fn disj(&mut self, v: &Value) -> Result<(), TransientError> {
        self.check()?;
        match &mut self.storage {
            TransientSetStorage::Small(members) => {
                if let Some(i) = members.iter().position(|m| m == v) {
                    members.swap_remove(i);
                }
            }
            TransientSetStorage::Promoted { members, index } => {
                if index.remove(v) {
                    members.retain(|m| m != v);
                }
            }
        }
        Ok(())
    }

    /// Whether a member is present.
    pub fn contains(&self, v: &Value) -> Result<bool, TransientError> {
        self.check()?;
        match &self.storage {
            TransientSetStorage::Small(members) => Ok(members.contains(v)),
            TransientSetStorage::Promoted { index, .. } => Ok(index.contains(v)),
        }
    }

    /// The member count.
    pub fn len(&self) -> Result<usize, TransientError> {
        self.check()?;
        match &self.storage {
            TransientSetStorage::Small(members) => Ok(members.len()),
            TransientSetStorage::Promoted { members, .. } => Ok(members.len()),
        }
    }

    /// Whether the set is empty.
    pub fn is_empty(&self) -> Result<bool, TransientError> {
        Ok(self.len()? == 0)
    }

    /// Freeze into a persistent set (invalidates this transient).
    /// The lookup index is dropped before the build (not after), so
    /// its duplicate members are not live alongside the persistent
    /// set under construction (#221 R3: peak trim for transient
    /// builds).
    pub fn persistent(&mut self) -> Result<Set, TransientError> {
        self.check()?;
        self.valid = false;
        let members =
            match std::mem::replace(&mut self.storage, TransientSetStorage::Small(Vec::new())) {
                TransientSetStorage::Small(members) => members,
                TransientSetStorage::Promoted { members, mut index } => {
                    index.clear();
                    index.shrink_to_fit();
                    members
                }
            };
        let mut set = new_set();
        for v in members {
            set = set.insert(v);
        }
        Ok(set)
    }
}

impl Default for TransientSet {
    fn default() -> Self {
        Self::new()
    }
}

/// Which persistent type a transient builds.
#[derive(Clone, Debug)]
pub enum TransientKind {
    /// `clojure.lang.PersistentVector$TransientVector`.
    Vector(TransientVector),
    /// `clojure.lang.PersistentArrayMap$TransientArrayMap`.
    Map(TransientMap),
    /// `clojure.lang.PersistentHashSet$TransientHashSet`.
    Set(TransientSet),
}

impl TransientKind {
    /// The JVM class name (for casts, `seq` errors, and printing).
    /// Map transients report hash past promotion.
    #[must_use]
    pub fn jvm_class(&self) -> &'static str {
        match self {
            TransientKind::Vector(_) => "clojure.lang.PersistentVector$TransientVector",
            TransientKind::Map(m) if m.is_hashy() => {
                "clojure.lang.PersistentHashMap$TransientHashMap"
            }
            TransientKind::Map(_) => "clojure.lang.PersistentArrayMap$TransientArrayMap",
            TransientKind::Set(_) => "clojure.lang.PersistentHashSet$TransientHashSet",
        }
    }
}

/// Fresh transient identities (print-only; equality is shared-cell).
static TRANSIENT_ID: AtomicU64 = AtomicU64::new(1);

/// A short critical section shared by the runtime and bitcode helpers.
/// `std::sync::Mutex`'s poison check and contended path are out-of-line
/// symbols an AOT link cannot resolve (#191).
pub struct InlineLock<T> {
    locked: AtomicBool,
    data: UnsafeCell<T>,
}

// SAFETY: `data` is only reached through an `InlineGuard`, which
// exists only while `locked` is held (Acquire on lock, Release on
// unlock), so threads access the buffer one at a time — `Mutex<T>`'s
// `Sync` condition. As for `Mutex`, moving access between threads
// requires `T: Send`; sharing the guard itself requires `T: Sync`.
unsafe impl<T: Send> Sync for InlineLock<T> {}

/// Transient buffer cell. Only transients expose the paired raw
/// lock/unlock operations for thread-confined scalar loops.
pub type TransientLock = InlineLock<TransientKind>;

/// Exclusive access to a transient until the guard drops.
pub type TransientGuard<'a> = InlineGuard<'a, TransientKind>;

impl fmt::Debug for TransientLock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransientLock").finish_non_exhaustive()
    }
}

impl<T> InlineLock<T> {
    #[must_use]
    pub fn new(kind: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            data: UnsafeCell::new(kind),
        }
    }

    #[inline]
    pub fn lock(&self) -> InlineGuard<'_, T> {
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.locked.load(Ordering::Relaxed) {
                std::hint::spin_loop();
            }
        }
        let data = self.data.get();
        // SAFETY: the lock is held from here until the guard drops, so
        // this is the only live reference to the buffer for the
        // guard's lifetime (the one place the cell is dereferenced).
        let data = unsafe { &mut *data };
        InlineGuard { lock: self, data }
    }
}

impl TransientLock {
    /// Acquire the lock and return the raw `(ptr, len)` of a valid,
    /// non-empty packed-`Int` transient vector, holding the lock until
    /// [`unlock_raw`](Self::unlock_raw). Returns `None` (releasing the
    /// lock) for empty, non-`Int`, non-vector, or invalidated buffers.
    #[inline]
    pub fn lock_ints_ptr(&self) -> Option<(*mut i64, usize)> {
        let mut guard = self.lock();
        let pair = match &mut *guard {
            TransientKind::Vector(tv) => tv
                .ints_mut()
                .filter(|s| !s.is_empty())
                .map(|s| (s.as_mut_ptr(), s.len())),
            _ => None,
        };
        if pair.is_some() {
            std::mem::forget(guard);
        }
        pair
    }

    /// Acquire the lock and return the raw `(ptr, len)` of a valid,
    /// non-empty packed-`Double` transient vector, holding the lock until
    /// [`unlock_raw`](Self::unlock_raw).
    #[inline]
    pub fn lock_doubles_ptr(&self) -> Option<(*mut f64, usize)> {
        let mut guard = self.lock();
        let pair = match &mut *guard {
            TransientKind::Vector(tv) => tv
                .doubles_mut()
                .filter(|s| !s.is_empty())
                .map(|s| (s.as_mut_ptr(), s.len())),
            _ => None,
        };
        if pair.is_some() {
            std::mem::forget(guard);
        }
        pair
    }

    /// Release a lock previously acquired via [`lock_ints_ptr`](Self::lock_ints_ptr).
    #[inline]
    pub fn unlock_raw(&self) {
        self.locked.store(false, Ordering::Release);
    }
}

/// RAII lock guard for [`InlineLock`]: exclusive access to the
/// buffer until it drops (which releases the lock).
pub struct InlineGuard<'a, T> {
    lock: &'a InlineLock<T>,
    data: &'a mut T,
}

impl<T> Deref for InlineGuard<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.data
    }
}

impl<T> DerefMut for InlineGuard<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.data
    }
}

impl<T> Drop for InlineGuard<'_, T> {
    #[inline]
    fn drop(&mut self) {
        self.lock.locked.store(false, Ordering::Release);
    }
}

/// A first-class transient value: shared mutable buffer plus the
/// source metadata (invisible to `meta`, restored by
/// `persistent!`). Identity equality (same cell); only `counted?`
/// among the type predicates. The metadata rides behind an `Arc`:
/// an inline `Map` would inflate this struct past 100 bytes, and
/// every `Value` pays the largest variant's size inline (#221 R1).
#[derive(Clone, Debug)]
pub struct Transient {
    id: u64,
    cell: Arc<TransientLock>,
    meta: Option<Arc<Map>>,
}

impl Transient {
    /// A transient over `kind` (fresh identity, no metadata).
    #[must_use]
    pub fn new(kind: TransientKind) -> Self {
        Self::with_meta(kind, None)
    }

    /// A transient over `kind` carrying the source metadata.
    #[must_use]
    pub fn with_meta(kind: TransientKind, meta: Option<Map>) -> Self {
        Self {
            id: TRANSIENT_ID.fetch_add(1, Ordering::Relaxed),
            cell: Arc::new(TransientLock::new(kind)),
            meta: meta.map(Arc::new),
        }
    }

    /// The print identity.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether `other` shares this transient's buffer.
    #[must_use]
    pub fn same_cell(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cell, &other.cell)
    }

    /// The source metadata (restored by `persistent!`).
    #[must_use]
    pub fn source_meta(&self) -> Option<&Map> {
        self.meta.as_deref()
    }

    /// Lock the buffer (single-threaded use; poison is unreachable).
    #[inline]
    pub fn lock(&self) -> TransientGuard<'_> {
        self.cell.lock()
    }

    /// Acquire the buffer lock and return the raw `(ptr, len)` of a valid
    /// packed-`Int` transient vector, holding the lock until
    /// [`unlock_raw`](Self::unlock_raw).
    #[inline]
    pub fn lock_ints_ptr(&self) -> Option<(*mut i64, usize)> {
        self.cell.lock_ints_ptr()
    }

    /// Acquire the buffer lock and return the raw `(ptr, len)` of a valid
    /// packed-`Double` transient vector, holding the lock until
    /// [`unlock_raw`](Self::unlock_raw).
    #[inline]
    pub fn lock_doubles_ptr(&self) -> Option<(*mut f64, usize)> {
        self.cell.lock_doubles_ptr()
    }

    /// Release a lock previously acquired via [`lock_ints_ptr`](Self::lock_ints_ptr).
    #[inline]
    pub fn unlock_raw(&self) {
        self.cell.unlock_raw();
    }

    /// The JVM class name of the buffer kind (live: map
    /// transients report hash past promotion).
    #[must_use]
    pub fn jvm_class(&self) -> &'static str {
        self.lock().jvm_class()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Transient, TransientError, TransientKind, TransientMap, TransientSet, TransientVector,
    };
    use crate::{Keyword, Value};
    use std::sync::atomic::Ordering;

    fn kw(name: &str) -> Value {
        Value::Keyword(Keyword::new(None, name))
    }

    #[test]
    fn take_at_moves_generic_items_only() {
        let mut tv = TransientVector::new();
        tv.conj(kw("a")).unwrap();
        tv.conj(kw("b")).unwrap();
        assert_eq!(tv.take_at(1), Some(kw("b")));
        assert_eq!(tv.nth(1).unwrap(), Some(Value::Nil));
        assert_eq!(tv.take_at(2), None);
        tv.assoc(1, kw("c")).unwrap();
        assert_eq!(tv.nth(1).unwrap(), Some(kw("c")));
        let mut packed = TransientVector::new();
        packed.conj_int(7).unwrap();
        assert_eq!(packed.take_at(0), None);
        tv.persistent().unwrap();
        assert_eq!(tv.take_at(0), None);
    }

    #[test]
    fn error_display_matches_message() {
        assert_eq!(
            TransientError::UseAfterPersistent.to_string(),
            "Transient used after persistent! call"
        );
        assert_eq!(
            TransientError::EmptyPop.to_string(),
            "Can't pop empty vector"
        );
        assert_eq!(TransientError::IndexOutOfBounds.to_string(), "");
    }

    #[test]
    fn vector_is_empty_and_default() {
        let mut t = TransientVector::default();
        assert!(t.is_empty().unwrap());
        t.conj(Value::Int(1)).unwrap();
        assert!(!t.is_empty().unwrap());
        assert_eq!(t.len().unwrap(), 1);
    }

    #[test]
    fn vector_assoc_int_branches() {
        let mut t = TransientVector::new();
        t.assoc_int(0, 42).unwrap();
        assert_eq!(t.nth(0).unwrap(), Some(Value::Int(42)));
        t.assoc_int(0, 100).unwrap();
        assert_eq!(t.nth(0).unwrap(), Some(Value::Int(100)));
        assert_eq!(
            t.assoc_int(5, 999).unwrap_err(),
            TransientError::IndexOutOfBounds
        );
        let mut tc = TransientVector::from_vector(&crate::Vector::from_vec(vec![Value::Char('a')]));
        tc.assoc_int(0, 123).unwrap();
        assert_eq!(tc.nth(0).unwrap(), Some(Value::Int(123)));
    }

    #[test]
    fn vector_int_at_is_none_once_persistent() {
        let mut tv = TransientVector::new();
        assert!(tv.conj_int_opt(7));
        assert_eq!(tv.int_at(0), Some(7));
        assert_eq!(tv.int_at(1), None);
        let _frozen = tv.persistent().unwrap();
        assert_eq!(tv.int_at(0), None);
    }

    #[test]
    fn vector_int_packed_flag_follows_buffer_and_validity() {
        let mut ints = TransientVector::new();
        assert!(ints.conj_int_opt(7));
        assert!(ints.is_int_packed());
        let generic =
            TransientVector::from_vector(&crate::Vector::from_vec(vec![Value::Char('a')]));
        assert!(!generic.is_int_packed());
        assert_eq!(generic.int_at(0), None);
        let _frozen = ints.persistent().unwrap();
        assert!(!ints.is_int_packed());
    }

    #[test]
    fn map_assoc_grows_for_keyword_keys() {
        let mut t = TransientMap::new();
        for i in 0..8 {
            t.assoc(kw(&format!("k{i}")), Value::Int(i)).unwrap();
        }
        assert!(!t.is_hashy());
        t.assoc(kw("k8"), Value::Int(8)).unwrap();
        assert!(!t.is_hashy());
        assert_eq!(t.len().unwrap(), 9);
        assert_eq!(t.get(&kw("k8")).unwrap(), Some(&Value::Int(8)));
    }

    #[test]
    fn map_assoc_promotes_for_non_keyword_keys() {
        let mut t = TransientMap::new();
        for i in 0..8 {
            t.assoc(kw(&format!("k{i}")), Value::Int(i)).unwrap();
        }
        assert!(!t.is_hashy());
        t.assoc(Value::Int(99), Value::Int(99)).unwrap();
        assert!(t.is_hashy());
        assert_eq!(t.len().unwrap(), 9);
        // Assoc past promotion skips the capacity check (the `!promoted` guard).
        t.assoc(Value::Int(100), Value::Int(100)).unwrap();
        assert_eq!(t.len().unwrap(), 10);
        assert_eq!(t.get(&Value::Int(100)).unwrap(), Some(&Value::Int(100)));
    }

    #[test]
    fn map_dissoc_moves_last_into_hole() {
        let mut t = TransientMap::new();
        t.assoc(kw("a"), Value::Int(1)).unwrap();
        t.assoc(kw("b"), Value::Int(2)).unwrap();
        t.assoc(kw("c"), Value::Int(3)).unwrap();
        t.dissoc(&kw("a")).unwrap();
        assert_eq!(t.len().unwrap(), 2);
        assert_eq!(t.get(&kw("a")).unwrap(), None);
        assert_eq!(t.get(&kw("b")).unwrap(), Some(&Value::Int(2)));
        assert_eq!(t.get(&kw("c")).unwrap(), Some(&Value::Int(3)));
        t.dissoc(&kw("missing")).unwrap();
        assert_eq!(t.len().unwrap(), 2);
    }

    #[test]
    fn map_is_empty_and_default() {
        let mut t = TransientMap::default();
        assert!(t.is_empty().unwrap());
        t.assoc(kw("a"), Value::Int(1)).unwrap();
        assert!(!t.is_empty().unwrap());
    }

    #[test]
    fn set_is_empty_and_default() {
        let mut t = TransientSet::default();
        assert!(t.is_empty().unwrap());
        t.conj(Value::Int(1)).unwrap();
        assert!(!t.is_empty().unwrap());
    }

    #[test]
    fn set_from_set_and_promoted_branches() {
        let s = crate::Set::from_items_checked(vec![Value::Int(1)]).unwrap();
        let mut ts = TransientSet::from_set(&s);
        assert_eq!(ts.len().unwrap(), 1);
        assert!(ts.contains(&Value::Int(1)).unwrap());
        assert!(!ts.contains(&Value::Int(2)).unwrap());
        ts.disj(&Value::Int(99)).unwrap();
        ts.disj(&Value::Int(1)).unwrap();
        assert_eq!(ts.len().unwrap(), 0);

        // Promoted path (>= 16 items)
        for i in 0..20 {
            ts.conj(Value::Int(i)).unwrap();
        }
        assert_eq!(ts.len().unwrap(), 20);
        ts.conj(Value::Int(5)).unwrap(); // dup
        assert_eq!(ts.len().unwrap(), 20);
        assert!(ts.contains(&Value::Int(5)).unwrap());
        assert!(!ts.contains(&Value::Int(99)).unwrap());
        ts.disj(&Value::Int(99)).unwrap();
        ts.disj(&Value::Int(5)).unwrap();
        assert_eq!(ts.len().unwrap(), 19);
        let frozen = ts.persistent().unwrap();
        assert_eq!(frozen.size(), 19);

        // from_set with >= 16 items
        let ts_promoted = TransientSet::from_set(&frozen);
        assert_eq!(ts_promoted.len().unwrap(), 19);
        assert!(ts_promoted.contains(&Value::Int(0)).unwrap());
    }

    #[test]
    fn transient_same_cell() {
        let t = Transient::new(TransientKind::Vector(TransientVector::new()));
        assert!(t.same_cell(&t.clone()));
        let u = Transient::new(TransientKind::Vector(TransientVector::new()));
        assert!(!t.same_cell(&u));
    }

    #[test]
    fn transient_lock_debug_and_guard() {
        let t = Transient::new(TransientKind::Vector(TransientVector::new()));
        let dbg = format!("{t:?}");
        assert!(dbg.contains("TransientLock"));
        let mut guard = t.lock();
        assert_eq!(
            guard.jvm_class(),
            "clojure.lang.PersistentVector$TransientVector"
        );
        let _ = &*guard;
        let _ = &mut *guard;
        drop(guard);

        // Exercise the spin loop when the lock is already held.
        t.cell.locked.store(true, Ordering::SeqCst);
        let cell = &t.cell;
        std::thread::scope(|s| {
            s.spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(5));
                cell.locked.store(false, Ordering::SeqCst);
            });
            let _g = t.lock();
        });
    }

    #[test]
    fn transient_vector_opt_helpers_and_persistent_shrink() {
        let mut tv = TransientVector::new();
        assert!(tv.conj_int_opt(10));
        assert!(tv.conj_int_opt(20));
        assert_eq!(tv.nth_opt(0), Some(Value::Int(10)));
        assert_eq!(tv.nth_opt(1), Some(Value::Int(20)));
        assert_eq!(tv.nth_opt(2), None);
        assert!(tv.assoc_int_opt(1, 25));
        assert!(!tv.assoc_int_opt(5, 50));
        assert_eq!(tv.nth_opt(1), Some(Value::Int(25)));

        let mut no_grow = TransientVector::new();
        assert!(!no_grow.conj_int_no_grow(1));
        assert!(!no_grow.assoc_int_in_bounds(0, 1));
        assert!(no_grow.conj_int_opt(1));
        assert!(no_grow.conj_int_no_grow(2));
        assert!(no_grow.assoc_int_in_bounds(2, 3));
        assert!(!no_grow.assoc_int_in_bounds(4, 5));
        assert_eq!(no_grow.nth_opt(1), Some(Value::Int(2)));
        assert_eq!(no_grow.nth_opt(2), Some(Value::Int(3)));

        // Generic transient
        let mut tg = TransientVector::new();
        let foo_val = Value::Str(std::sync::Arc::from("foo"));
        tg.conj(foo_val.clone()).unwrap();
        assert!(tg.conj_int_opt(42));
        assert_eq!(tg.nth_opt(0), Some(foo_val));
        assert_eq!(tg.nth_opt(1), Some(Value::Int(42)));
        assert_eq!(tg.nth_opt(2), None);
        assert!(tg.assoc_int_opt(1, 99));
        assert_eq!(tg.nth_opt(1), Some(Value::Int(99)));

        // Char transient
        let mut tc = TransientVector::from_vector(&crate::Vector::from_chars(vec!['a', 'b']));
        assert_eq!(tc.nth_opt(0), Some(Value::Char('a')));
        assert_eq!(tc.nth_opt(2), None);
        // conj_int_opt promotes char transient to generic
        assert!(tc.conj_int_opt(77));
        assert_eq!(tc.nth_opt(2), Some(Value::Int(77)));

        // In-place reads over every storage
        let some = |v: &Value| Some(v.clone());
        assert_eq!(tv.read_at(1, some), Some(Value::Int(25)));
        assert_eq!(tv.read_at(2, some), None);
        assert_eq!(
            tg.read_at(0, some),
            Some(Value::Str(std::sync::Arc::from("foo")))
        );
        assert_eq!(tg.read_at(2, some), None);
        let tc2 = TransientVector::from_vector(&crate::Vector::from_chars(vec!['a', 'b']));
        assert_eq!(tc2.read_at(1, some), Some(Value::Char('b')));
        assert_eq!(tc2.read_at(2, some), None);

        // Swapping an int in place: replace, append, and every refusal
        let mut ts = TransientVector::new();
        assert!(ts.conj_int_opt(1));
        assert_eq!(ts.swap_int(0, 5), Some(Some(1)));
        assert_eq!(ts.swap_int(1, 6), Some(None));
        assert_eq!(ts.swap_int(3, 7), None);
        assert_eq!(ts.nth_opt(0), Some(Value::Int(5)));
        assert_eq!(ts.nth_opt(1), Some(Value::Int(6)));
        assert_eq!(tg.swap_int(0, 1), None);

        // Invalid transient
        let mut t_inv = TransientVector::new();
        let _ = t_inv.persistent().unwrap();
        assert_eq!(t_inv.nth_opt(0), None);
        assert_eq!(t_inv.read_at(0, some), None);
        assert_eq!(t_inv.swap_int(0, 1), None);
        assert!(!t_inv.conj_int_opt(1));
        assert!(!t_inv.assoc_int_opt(0, 1));

        // Persistent shrink condition
        let mut t_shrink_ints = TransientVector::new();
        let mut t_shrink_chars =
            TransientVector::from_vector(&crate::Vector::from_chars(vec!['x']));
        let mut t_shrink_generic =
            TransientVector::from_vector(&crate::Vector::from_vec(vec![Value::Bool(true)]));
        for items in [
            &mut t_shrink_ints.items,
            &mut t_shrink_chars.items,
            &mut t_shrink_generic.items,
        ] {
            if let super::TransientItems::Ints(v) = items {
                v.reserve(2000);
                v.push(1);
            }
            if let super::TransientItems::Chars(v) = items {
                v.reserve(2000);
            }
            if let super::TransientItems::Generic(v) = items {
                v.reserve(2000);
            }
        }
        let _ = t_shrink_ints.persistent().unwrap();
        let _ = t_shrink_chars.persistent().unwrap();
        let _ = t_shrink_generic.persistent().unwrap();

        // Panic-free bitcode helpers: get_val_ref, assoc_int_in_bounds, pop_scalar_opt
        let mut tbi = TransientVector::new();
        assert!(tbi.conj_int_opt(10));
        assert!(matches!(tbi.get_val_ref(0), Some(crate::ValueRef::Int(10))));
        assert!(tbi.get_val_ref(1).is_none());
        assert!(tbi.assoc_int_in_bounds(0, 99));
        assert!(!tbi.assoc_int_in_bounds(5, 99));
        assert!(matches!(tbi.get_val_ref(0), Some(crate::ValueRef::Int(99))));
        assert!(tbi.pop_scalar_opt());
        assert!(!tbi.pop_scalar_opt());

        let mut tbc = TransientVector::from_vector(&crate::Vector::from_chars(vec!['z']));
        assert!(matches!(
            tbc.get_val_ref(0),
            Some(crate::ValueRef::Char('z'))
        ));
        assert!(!tbc.assoc_int_in_bounds(0, 1));
        assert!(!tbc.conj_int_no_grow(1));
        assert!(tbc.pop_scalar_opt());

        let mut tbg =
            TransientVector::from_vector(&crate::Vector::from_vec(vec![Value::Bool(true)]));
        assert!(matches!(
            tbg.get_val_ref(0),
            Some(crate::ValueRef::Ref(Value::Bool(true)))
        ));
        assert!(!tbg.pop_scalar_opt());
        let _ = tbg.persistent().unwrap();
        assert!(tbg.get_val_ref(0).is_none());
        assert!(!tbg.assoc_int_in_bounds(0, 1));
        assert!(!tbg.conj_int_no_grow(1));
        assert!(!tbg.pop_scalar_opt());
        assert!(tbg.ints_mut().is_none());

        // lock_ints_ptr / unlock_raw: hit on non-empty packed ints, miss on empty/chars/map/invalidated
        let te = Transient::new(TransientKind::Vector(TransientVector::new()));
        assert!(te.lock_ints_ptr().is_none());
        let mut tvi = TransientVector::new();
        tvi.conj(Value::Int(7)).unwrap();
        let ti = Transient::new(TransientKind::Vector(tvi));
        let (ptr, len) = ti.lock_ints_ptr().expect("packed ints");
        assert!(!ptr.is_null());
        assert_eq!(len, 1);
        ti.unlock_raw();
        assert!(t_inv.ints_mut().is_none());
        let mut tvi_inv = TransientVector::new();
        tvi_inv.conj(Value::Int(7)).unwrap();
        let _ = tvi_inv.persistent().unwrap();
        let ti_inv = Transient::new(TransientKind::Vector(tvi_inv));
        assert!(ti_inv.lock_ints_ptr().is_none());

        let tc = Transient::new(TransientKind::Vector(TransientVector::from_vector(
            &crate::Vector::from_chars(vec!['a']),
        )));
        assert!(tc.lock_ints_ptr().is_none());
        let tm = Transient::new(TransientKind::Map(TransientMap::new()));
        assert!(tm.lock_ints_ptr().is_none());

        // PackedStrings promotion, operations, pop, assoc fallback, and bounds
        assert!(super::try_pack_strs_bounded(&[], "abcd", 2).is_none());
        assert!(super::try_pack_strs_bounded(&[Value::Int(1)], "a", 10).is_none());
        assert!(
            super::try_pack_strs_bounded(&[Value::Str(std::sync::Arc::from("abc"))], "d", 3)
                .is_none()
        );
        let mut tv_str = TransientVector::new();
        for i in 0..=super::PACK_STR_MIN + 2 {
            tv_str
                .conj(Value::Str(std::sync::Arc::from(i.to_string())))
                .unwrap();
        }
        assert!(tv_str.is_packed());
        assert_eq!(tv_str.len().unwrap(), super::PACK_STR_MIN + 3);
        assert_eq!(
            tv_str.nth(0).unwrap(),
            Some(Value::Str(std::sync::Arc::from("0")))
        );
        assert_eq!(
            tv_str.nth_opt(1),
            Some(Value::Str(std::sync::Arc::from("1")))
        );
        assert_eq!(
            tv_str.read_at(2, |v| Some(v.clone())),
            Some(Value::Str(std::sync::Arc::from("2")))
        );
        assert!(matches!(
            tv_str.get_val_ref(3),
            Some(crate::ValueRef::Str("3"))
        ));
        assert!(!tv_str.pop_scalar_opt());
        tv_str.pop().unwrap();
        let frozen = tv_str.persistent().unwrap();
        assert!(frozen.as_packed_strs().is_some());
        let mut tv_from_ref = TransientVector::from_vector(&frozen);
        assert!(tv_from_ref.is_packed());
        tv_from_ref.assoc(0, Value::Int(42)).unwrap();
        assert!(!tv_from_ref.is_packed());
        let tv_owned = TransientVector::from_vector_owned(frozen);
        assert!(tv_owned.is_packed());

        // Packed Double transient vector: retyping, ops, widening, fast bitcode helpers, lock
        let mut tv_from_empty = TransientVector::new();
        tv_from_empty.conj(Value::Double(1.0)).unwrap();
        tv_from_empty.conj(Value::Double(2.0)).unwrap();
        assert_eq!(tv_from_empty.len().unwrap(), 2);
        assert_eq!(tv_from_empty.nth(0).unwrap(), Some(Value::Double(1.0)));
        assert_eq!(tv_from_empty.nth_opt(1), Some(Value::Double(2.0)));
        assert_eq!(
            tv_from_empty.read_at(0, |v| Some(v.clone())),
            Some(Value::Double(1.0))
        );
        assert!(matches!(
            tv_from_empty.get_val_ref(1),
            Some(crate::ValueRef::Double(x)) if x == 2.0
        ));
        assert!(tv_from_empty.doubles_mut().is_some());
        assert!(tv_from_empty.assoc_double_in_bounds(0, 3.5));
        assert_eq!(tv_from_empty.nth(0).unwrap(), Some(Value::Double(3.5)));
        assert!(!tv_from_empty.assoc_double_in_bounds(9, 4.0));
        assert!(tv_from_empty.pop_scalar_opt());
        assert!(tv_from_empty.conj_double_no_grow(4.5));
        tv_from_empty.pop().unwrap();
        tv_from_empty.pop().unwrap();
        assert!(tv_from_empty.pop().is_err());
        // Empty Doubles retypes to Ints or Chars
        tv_from_empty.conj(Value::Int(7)).unwrap();
        assert!(tv_from_empty.ints_mut().is_some());

        let mut tv_d_to_c = TransientVector::from_vector(&crate::Vector::from_doubles(vec![1.0]));
        tv_d_to_c.pop().unwrap();
        tv_d_to_c.conj(Value::Char('z')).unwrap();
        tv_d_to_c.pop().unwrap();
        // Empty Chars retypes to Doubles
        tv_d_to_c.conj(Value::Double(2.25)).unwrap();
        assert!(tv_d_to_c.doubles_mut().is_some());
        // Non-empty Doubles widens to Generic on foreign item
        tv_d_to_c.conj(Value::Int(9)).unwrap();
        assert!(tv_d_to_c.doubles_mut().is_none());

        // conj_double_no_grow misses: full capacity, non-double, invalid
        let mut tv_full =
            TransientVector::from_vector_owned(crate::Vector::from_doubles(vec![1.0, 2.0]));
        assert!(tv_full.doubles_mut().is_some());
        while tv_full.conj_double_no_grow(0.0) {}
        assert!(!tv_full.conj_double_no_grow(0.0));
        let frozen_d = tv_full.persistent().unwrap();
        assert!(frozen_d.as_flat_doubles().is_some());
        assert!(tv_full.doubles_mut().is_none());
        assert!(!tv_full.conj_double_no_grow(1.0));
        assert!(!tv_full.assoc_double_in_bounds(0, 5.0));

        let mut tv_ints = TransientVector::from_vector(&crate::Vector::from_ints(vec![1, 2]));
        assert!(!tv_ints.assoc_double_in_bounds(0, 1.0));
        assert!(!tv_ints.conj_double_no_grow(1.0));
        assert!(tv_ints.doubles_mut().is_none());
        let mut tv_mixed = TransientVector::from_vector(&crate::Vector::from_vec(vec![
            Value::Double(1.0),
            Value::Int(2),
        ]));
        assert!(!tv_mixed.assoc_double_in_bounds(0, 3.5));

        // lock_doubles_ptr hit (non-empty Doubles) and misses (empty Doubles, Ints, Map)
        let td = crate::Transient::new(crate::TransientKind::Vector(TransientVector::from_vector(
            &crate::Vector::from_doubles(vec![1.5, 2.5]),
        )));
        let (dptr, dlen) = td.lock_doubles_ptr().expect("doubles lock");
        assert!(!dptr.is_null());
        assert_eq!(dlen, 2);
        td.unlock_raw();
        let td_empty = crate::Transient::new(crate::TransientKind::Vector({
            let mut tv = TransientVector::from_vector(&crate::Vector::from_doubles(vec![1.0]));
            tv.pop().unwrap();
            tv
        }));
        assert!(td_empty.lock_doubles_ptr().is_none());
        let tm = crate::Transient::new(crate::TransientKind::Map(crate::TransientMap::new()));
        assert!(tm.lock_doubles_ptr().is_none());

        // push_tight 1.5x growth past 256 KiB via conj_int_opt and conj/put_at
        let mut tv_big_opt = TransientVector::new();
        for i in 0..=32_768_i64 {
            assert!(tv_big_opt.conj_int_opt(i));
        }
        assert_eq!(tv_big_opt.len().unwrap(), 32_769);

        let mut tv_big_conj = TransientVector::new();
        for i in 0..=32_768_i64 {
            tv_big_conj.conj(Value::Int(i)).unwrap();
        }
        assert_eq!(tv_big_conj.len().unwrap(), 32_769);
    }
}
#[test]
fn boolean_overwrite_accepts_only_live_generic_scalar_slots() {
    use crate::{Value, Vector};

    let mut integers = super::TransientVector::from_ints(vec![7]);
    assert!(!integers.assoc_bool_in_bounds(0, true));
    let vv = Vector::from_vec(vec![Value::Nil, Value::Str(std::sync::Arc::from("s"))]);
    let mut tv = super::TransientVector::from_vector(&vv);
    assert!(tv.assoc_bool_in_bounds(0, true));
    assert!(!tv.assoc_bool_in_bounds(1, false));
    assert!(!tv.assoc_bool_in_bounds(2, false));
    assert_eq!(tv.persistent().unwrap().get(0), Some(Value::Bool(true)));
    assert!(!tv.assoc_bool_in_bounds(0, false));
}
