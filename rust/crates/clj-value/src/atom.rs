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
    use super::{BoxedAtomScalar, box_atom_value, unbox_atom_value};
    use crate::{ExtensionValue, Value};
    use std::collections::hash_map::DefaultHasher;
    use std::hash::Hasher;
    use std::sync::Arc;

    #[test]
    fn boxed_scalar_extension_preserves_value_interfaces() {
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
}

/// Box immediate values whose JVM object identity must survive atom
/// storage and dereference. The JVM caches `Long` values in `-128..=127`
/// and `Character` values through `0x7f`; `Double` and `Float` do not
/// cache. Existing heap-backed values already carry their own identity.
#[must_use]
pub fn box_atom_value(value: Value) -> Value {
    let needs_box = match &value {
        Value::Int(n) => !(-128..=127).contains(n),
        Value::Double(_) | Value::Float(_) => true,
        Value::Char(c) => (*c as u32) >= 128,
        _ => false,
    };
    if needs_box {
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
