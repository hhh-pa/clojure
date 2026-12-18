// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Atoms (S6A): shared mutable cells mirroring `clojure.lang.Atom`
//! (`docs/spec/t1174/concurrency-contract.md`, `s6-pins.md` P2).
//!
//! The cell holds the current value, the `:validator` fn (if any),
//! the `:meta` map (if any), and the watches map (`{key fn}`, fired
//! in map seq order). Equality is shared-cell identity plus
//! equal meta (atoms have no value equality on the JVM); printing
//! follows the transient
//! `#object[…]` convention (the JVM's `deref-as-map` rendering is
//! deliberately not reproduced — see the concurrency contract).
//! Metadata lives behind the lock (it is mutable via
//! `alter-meta!`/`reset-meta!`), so [`Value::meta`] — which borrows —
//! cannot serve atoms; readers use [`Atom::meta`] (a clone) instead.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::{ExtensionValue, Map, PrintOpts, Value};

#[cfg(test)]
mod boxed_scalar_tests {
    use super::{
        BoxedAtomScalar, box_atom_value, reset_atom_scalar_if_unique, step_atom_int_if_unique,
        unbox_atom_value, unboxed_args, unique_boxed_atom_scalar,
    };
    use crate::{ExtensionValue, Value};
    use std::collections::hash_map::DefaultHasher;
    use std::hash::Hasher;
    use std::sync::Arc;

    #[test]
    fn unboxed_args_borrow_unless_an_argument_is_boxed() {
        let plain = [Value::Int(1), Value::Int(2)];
        assert!(matches!(
            unboxed_args(&plain),
            std::borrow::Cow::Borrowed(_)
        ));

        let boxed = [box_atom_value(Value::Int(1_000)), Value::Int(2)];
        let args = unboxed_args(&boxed);
        assert!(matches!(args, std::borrow::Cow::Owned(_)));
        assert_eq!(args.as_ref(), &[Value::Int(1_000), Value::Int(2)]);
    }

    #[test]
    fn boxed_atom_scalar_updates_preserve_value_interfaces() {
        let boxed: Arc<dyn ExtensionValue> = Arc::new(BoxedAtomScalar {
            value: Value::Float(1.25),
        });
        assert_eq!(boxed.class_name(), "java.lang.Float");
        assert_eq!(boxed.print(), "1.25");
        assert_eq!(boxed.print_str().as_deref(), Some("1.25"));
        assert_eq!(boxed.java_str().as_deref(), Some("1.25"));
        assert!(boxed.dyn_eq(boxed.as_ref()));
        let other: Arc<dyn ExtensionValue> = Arc::new(BoxedAtomScalar {
            value: Value::Float(2.5),
        });
        assert!(!boxed.dyn_eq(other.as_ref()));
        let mut hasher = DefaultHasher::new();
        boxed.dyn_hash(&mut hasher);
        assert_ne!(hasher.finish(), 0);

        let value = Value::Extension(Arc::clone(&boxed));
        assert_eq!(unbox_atom_value(&value), &Value::Float(1.25));
        assert!(matches!(
            box_atom_value(Value::Char('\u{80}')),
            Value::Extension(_)
        ));

        let mut current = box_atom_value(Value::Int(1_000));
        let returned = reset_atom_scalar_if_unique(&mut current, Value::Int(2_000)).unwrap();
        assert_eq!(unbox_atom_value(&current), &Value::Int(2_000));
        assert_eq!(unbox_atom_value(&returned), &Value::Int(2_000));

        let alias = current.clone();
        assert!(reset_atom_scalar_if_unique(&mut current, Value::Int(3_000)).is_none());
        assert_eq!(unbox_atom_value(&alias), &Value::Int(2_000));
        assert!(reset_atom_scalar_if_unique(&mut current, Value::Int(10)).is_none());
        assert_eq!(unbox_atom_value(&current), &Value::Int(2_000));

        let mut current = box_atom_value(Value::Int(1_000));
        let stepped = step_atom_int_if_unique(&mut current, 1, false);
        assert!(matches!(stepped, Some(Value::Nil)));
        assert_eq!(unbox_atom_value(&current), &Value::Int(1_001));

        let mut current = box_atom_value(Value::Int(2_000));
        let returned = step_atom_int_if_unique(&mut current, -1, true).unwrap();
        assert_eq!(unbox_atom_value(&current), &Value::Int(1_999));
        assert_eq!(unbox_atom_value(&returned), &Value::Int(1_999));

        let mut shared = box_atom_value(Value::Int(1_000));
        let alias = shared.clone();
        assert!(step_atom_int_if_unique(&mut shared, 1, false).is_none());
        assert_eq!(unbox_atom_value(&alias), &Value::Int(1_000));

        let mut overflow = box_atom_value(Value::Int(i64::MAX));
        assert!(step_atom_int_if_unique(&mut overflow, 1, false).is_none());
        assert_eq!(unbox_atom_value(&overflow), &Value::Int(i64::MAX));

        let mut cached = box_atom_value(Value::Int(128));
        assert!(step_atom_int_if_unique(&mut cached, -1, false).is_none());
        assert_eq!(unbox_atom_value(&cached), &Value::Int(128));

        let mut float = box_atom_value(Value::Float(1.25));
        assert!(unique_boxed_atom_scalar(&mut float).is_some());
        assert!(step_atom_int_if_unique(&mut float, 1, false).is_none());
        assert_eq!(unbox_atom_value(&float), &Value::Float(1.25));

        let mut immediate = Value::Int(1);
        assert!(step_atom_int_if_unique(&mut immediate, 1, false).is_none());
        assert_eq!(immediate, Value::Int(1));

        let mut other = Value::Extension(Arc::new(crate::RealizedSeq::new(crate::Seq::Eager {
            items: Arc::from([]),
            pos: 0,
        })));
        assert!(unique_boxed_atom_scalar(&mut other).is_none());
    }
}

/// A boxed scalar stored by an atom. `Value` keeps `Long`, floating
/// point, and `Character` values immediate for compactness; an atom
/// needs a shared object identity so dereferencing it can supply the
/// same expected reference to `compare-and-set!`.
#[derive(Debug)]
struct BoxedAtomScalar {
    value: Value,
}

impl ExtensionValue for BoxedAtomScalar {
    fn class_name(&self) -> String {
        crate::jvm_class_of(&self.value)
    }

    fn print(&self) -> String {
        crate::pr_to_string(&self.value, &PrintOpts::pr())
    }

    fn print_str(&self) -> Option<String> {
        Some(crate::str_of_value(&self.value))
    }

    fn java_str(&self) -> Option<String> {
        Some(crate::str_of_value(&self.value))
    }

    fn dyn_eq(&self, other: &dyn ExtensionValue) -> bool {
        other
            .as_any()
            .downcast_ref::<Self>()
            .is_some_and(|other| self.value == other.value)
    }

    fn dyn_hash(&self, state: &mut dyn std::hash::Hasher) {
        state.write_i32(crate::hasheq(&self.value));
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(self)
    }
}

fn atom_scalar_needs_box(value: &Value) -> bool {
    match value {
        Value::Int(n) => !(-128..=127).contains(n),
        Value::Double(_) | Value::Float(_) => true,
        Value::Char(c) => (*c as u32) >= 128,
        _ => false,
    }
}

fn unique_boxed_atom_scalar(value: &mut Value) -> Option<&mut BoxedAtomScalar> {
    let Value::Extension(ext) = value else {
        return None;
    };
    let extension = std::sync::Arc::get_mut(ext)?;
    let any = extension.as_any_mut()?;
    any.downcast_mut::<BoxedAtomScalar>()
}

/// Reuse an unaliased atom scalar box when publishing a reset value.
///
/// The object identity can only be observed through an outstanding
/// alias. `Arc::get_mut` therefore lets us reuse the allocation when
/// no caller retains the old box; shared boxes take the normal path.
#[inline]
#[must_use]
pub fn reset_atom_scalar_if_unique(current: &mut Value, replacement: Value) -> Option<Value> {
    if !atom_scalar_needs_box(&replacement) {
        return None;
    }
    unique_boxed_atom_scalar(current)?.value = replacement;
    Some(current.clone())
}

/// Step an unaliased boxed integer atom in place, preserving the box
/// whenever its identity has no external observers.
#[inline]
#[must_use]
pub fn step_atom_int_if_unique(current: &mut Value, delta: i64, keep_ret: bool) -> Option<Value> {
    {
        let scalar = unique_boxed_atom_scalar(current)?;
        let Value::Int(old) = &scalar.value else {
            return None;
        };
        let new = old.checked_add(delta)?;
        let new = Value::Int(new);
        if !atom_scalar_needs_box(&new) {
            return None;
        }
        scalar.value = new;
    }
    Some(if keep_ret {
        current.clone()
    } else {
        Value::Nil
    })
}

/// Box immediate values whose JVM object identity must survive atom
/// storage and dereference. The JVM caches `Long` values in `-128..=127`
/// and `Character` values through `0x7f`; `Double` and `Float` do not
/// cache. Existing heap-backed values already carry their own identity.
#[must_use]
pub fn box_atom_value(value: Value) -> Value {
    if atom_scalar_needs_box(&value) {
        Value::Extension(std::sync::Arc::new(BoxedAtomScalar { value }))
    } else {
        value
    }
}

/// Return an atom-boxed immediate's payload, or the input unchanged.
/// Used by numeric operations and value-level interfaces to make the
/// identity carrier transparent except to `identical?` and CAS.
#[must_use]
pub fn unbox_atom_value(value: &Value) -> &Value {
    match value {
        Value::Extension(ext) => ext
            .as_any()
            .downcast_ref::<BoxedAtomScalar>()
            .map_or(value, |boxed| &boxed.value),
        _ => value,
    }
}

/// A call's argument list with atom-boxed immediates unwrapped. Borrows
/// when no argument is boxed, so ordinary calls never allocate. Only
/// for value-based natives: identity-sensitive callers keep the box.
#[must_use]
pub fn unboxed_args(args: &[Value]) -> std::borrow::Cow<'_, [Value]> {
    if args.iter().any(|v| matches!(v, Value::Extension(_))) {
        std::borrow::Cow::Owned(args.iter().map(|v| unbox_atom_value(v).clone()).collect())
    } else {
        std::borrow::Cow::Borrowed(args)
    }
}

/// Fresh atom identities (print-only; equality is shared-cell).
static ATOM_ID: AtomicU64 = AtomicU64::new(1);

/// The mutable cell behind an [`Atom`]: the current value plus the
/// validator, metadata, watches, and publish generation.
#[derive(Clone, Debug)]
pub struct AtomState {
    /// The current value.
    pub value: Value,
    /// The validator fn (`None` = none installed — falsy `:validator`
    /// options never install, like the JVM's `setup-reference`).
    pub validator: Option<Value>,
    /// The metadata map (`None` = none).
    pub meta: Option<Map>,
    /// Watch fns keyed opaquely (nil fns install but never fire, like
    /// the JVM's `notifyWatches` null check).
    pub watches: Map,
}

/// A first-class atom value: an identity plus the shared cell.
/// Identity equality (same cell, equal meta); `counted?` is false,
/// like the JVM.
#[derive(Clone, Debug)]
pub struct Atom {
    id: u64,
    cell: Arc<Mutex<AtomState>>,
}

impl Atom {
    /// An atom over `value` (fresh identity, no validator, no meta,
    /// no watches).
    #[must_use]
    pub fn new(value: Value) -> Self {
        Self {
            id: ATOM_ID.fetch_add(1, Ordering::Relaxed),
            cell: Arc::new(Mutex::new(AtomState {
                value: box_atom_value(value),
                validator: None,
                meta: None,
                watches: crate::new_map(),
            })),
        }
    }

    /// The print identity.
    #[must_use]
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Whether `other` shares this atom's cell.
    #[must_use]
    pub fn same_cell(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.cell, &other.cell)
    }

    /// Lock the cell (short critical sections only; never across a
    /// `swap!` fn/validator/watch call — poison is unreachable).
    pub fn lock(&self) -> MutexGuard<'_, AtomState> {
        self.cell.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The metadata map, if any (cloned from behind the lock, for
    /// `meta` and `*print-meta*`).
    #[must_use]
    pub fn meta(&self) -> Option<Map> {
        self.lock().meta.clone()
    }

    /// The JVM class name.
    #[must_use]
    pub fn jvm_class(&self) -> &'static str {
        "clojure.lang.Atom"
    }
}
