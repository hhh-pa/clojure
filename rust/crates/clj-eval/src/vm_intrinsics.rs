// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! VM intrinsics (#226): the three-argument hot `clojure.core`
//! calls (`nth`/`get` with a not-found value, `assoc!`) computed in
//! place, plus the shared fast-path helpers behind the
//! shape-specialized ops (`crate::vm_ops`).
//!
//! A direct call to one of these (still validated per site like any
//! direct native) reads its local and literal operands by reference
//! — no argument buffer, no clone of the collection — and answers
//! inline when every argument has a type the fast path covers. Each
//! covered case returns exactly what the native returns; anything
//! else (other types, out-of-range indexes, errors) runs the native
//! itself over the same values, so every error text and edge case
//! stays the native's.

use clj_value::{TransientKind, Value};

/// `mod` over `Int`s (`None` for a zero divisor): Java `%`
/// adjusted to the divisor's sign (`(mod MIN -1)` is 0).
pub(crate) fn java_mod(x: i64, y: i64) -> Option<i64> {
    if y == 0 {
        return None;
    }
    let r = x.wrapping_rem(y);
    if r == 0 || (r > 0) == (y > 0) {
        Some(r)
    } else {
        r.checked_add(y)
    }
}

/// An index that every `int`-coercing reader takes as-is
/// (`0..=i32::MAX`).
pub(crate) fn index(v: &Value) -> Option<usize> {
    match v {
        Value::Int(n) if (0..=i64::from(i32::MAX)).contains(n) => usize::try_from(*n).ok(),
        _ => None,
    }
}

/// Update an in-range cell of an unshared matrix.
pub(crate) fn assoc_matrix_cell(
    coll: &mut Value,
    row: &Value,
    column: &Value,
    value: &mut Value,
) -> bool {
    let (Some(row), Some(column)) = (index(row), index(column)) else {
        return false;
    };
    assoc_matrix_cell_idx(coll, row, column, value)
}

/// [`assoc_matrix_cell`] over already-validated indexes, so callers
/// holding borrows skip cloning key values for the hit path.
pub(crate) fn assoc_matrix_cell_idx(
    coll: &mut Value,
    row: usize,
    column: usize,
    value: &mut Value,
) -> bool {
    let Value::Vector(matrix) = coll else {
        return false;
    };
    matrix.assoc_nested_unique(row, column, value)
}

/// Update two cells of one row in an owned matrix. `false` leaves both
/// values untouched for the ordered general `assoc-in` fallback.
pub(crate) fn assoc_matrix_pair(
    coll: &mut Value,
    row: &Value,
    column1: &Value,
    value1: &mut Value,
    column2: &Value,
    value2: &mut Value,
) -> bool {
    let (Some(row), Some(column1), Some(column2)) = (index(row), index(column1), index(column2))
    else {
        return false;
    };
    let Value::Vector(matrix) = coll else {
        return false;
    };
    matrix.assoc_nested_pair_unique(row, column1, value1, column2, value2)
}

/// Non-mutating guard for the generated paired `assoc-in` fast path.
/// The AOT caller passes raw integer payloads after checking the Value tags.
pub(crate) fn assoc_matrix_pair_eligible(
    coll: &Value,
    row: i64,
    column1: i64,
    column2: i64,
) -> bool {
    let (Some(row), Some(column1), Some(column2)) =
        (index_i64(row), index_i64(column1), index_i64(column2))
    else {
        return false;
    };
    let Value::Vector(matrix) = coll else {
        return false;
    };
    matrix.can_assoc_nested_pair_unique(row, column1, column2)
}

#[inline]
fn index_i64(n: i64) -> Option<usize> {
    if (0..=i64::from(i32::MAX)).contains(&n) {
        usize::try_from(n).ok()
    } else {
        None
    }
}

/// `nth` of a vector, transient vector, or string at an `int`
/// index: in range answers the item; with `not-found`, past either
/// end answers that (the native's `int` coercion fails wider
/// indexes).
pub(crate) fn nth_of(coll: &Value, idx: &Value, not_found: Option<&Value>) -> Option<Value> {
    let Value::Int(n) = idx else {
        return None;
    };
    let i = usize::try_from(i32::try_from(*n).ok()?).ok();
    match (nth_item(coll, i)?, not_found) {
        (Some(v), _) => Some(v),
        (None, Some(nf)) => Some(nf.clone()),
        (None, None) => None,
    }
}

fn nth_item(coll: &Value, i: Option<usize>) -> Option<Option<Value>> {
    match coll {
        Value::Vector(v) => Some(i.and_then(|i| v.get(i))),
        Value::Array(a) => {
            Some(i.and_then(|i| (i < a.len()).then(|| crate::arrays::array_read(a, i))))
        }
        Value::Str(s) => Some(i.and_then(|i| crate::coll::str_char_at(s, i).map(Value::Char))),
        Value::Transient(t) => transient_nth(t, i),
        Value::Extension(_) => {
            if let Some(sp) = crate::lazy::as_splitvec(coll) {
                Some(i.and_then(|i| sp.nth(i)))
            } else {
                crate::lazy::as_subvector(coll).map(|sv| i.and_then(|i| sv.nth(i)))
            }
        }
        _ => None,
    }
}

/// `nth` of a transient vector (`None` for other transients — the
/// native's error — or a frozen one).
fn transient_nth(t: &clj_value::Transient, i: Option<usize>) -> Option<Option<Value>> {
    match &*t.lock() {
        TransientKind::Vector(tv) => match i {
            Some(i) => tv.nth(i).ok(),
            None => Some(None),
        },
        _ => None,
    }
}

/// `get` of a map/set (scalar keys), vector (in-range `int` keys),
/// or string (`int` keys), `nil` included.
pub(crate) fn get_of(coll: &Value, key: &Value, not_found: Option<&Value>) -> Option<Value> {
    let found = match coll {
        Value::Nil => Some(None),
        Value::Map(m) => get_map(m, key),
        Value::Set(s) => get_set(s, key),
        Value::Vector(v) => index(key).map(|i| v.get(i)),
        Value::Str(s) => get_str(s, key),
        Value::Transient(t) => get_transient(t, key),
        Value::Extension(_) => get_subvec(coll, key),
        _ => None,
    }?;
    Some(found.unwrap_or_else(|| not_found.map_or(Value::Nil, Value::clone)))
}

fn get_map(m: &clj_value::Map, key: &Value) -> Option<Option<Value>> {
    (!m.is_sorted() && is_lookup_key(key)).then(|| m.get(key).cloned())
}

fn get_set(s: &clj_value::Set, key: &Value) -> Option<Option<Value>> {
    (!s.is_sorted() && is_lookup_key(key)).then(|| s.get(key).cloned())
}

fn get_subvec(coll: &Value, key: &Value) -> Option<Option<Value>> {
    if let Some(sp) = crate::lazy::as_splitvec(coll) {
        return Some(index(key).and_then(|i| sp.nth(i)));
    }
    let sv = crate::lazy::as_subvector(coll)?;
    Some(index(key).and_then(|i| sv.nth(i)))
}

fn get_str(s: &std::sync::Arc<str>, key: &Value) -> Option<Option<Value>> {
    let Value::Int(n) = key else {
        return None;
    };
    Some(
        usize::try_from(*n as i32)
            .ok()
            .and_then(|i| crate::coll::str_char_at(s, i).map(Value::Char)),
    )
}

fn get_transient(t: &clj_value::Transient, key: &Value) -> Option<Option<Value>> {
    if !is_scalar_key(key) {
        return None;
    }
    let guard = t.lock();
    let TransientKind::Map(tm) = &*guard else {
        return None;
    };
    Some(tm.get(key).ok()?.cloned())
}

/// Keys an unsorted map or set looks up exactly as given (#271): all
/// but extension values. `get` and `contains?` realize only a pending
/// seq key (`lazy::realize_key`), an extension, so tuple keys such as
/// `[r c]` and doubles look up here as the natives would, without the
/// generic core call.
pub(crate) fn is_lookup_key(k: &Value) -> bool {
    !matches!(k, Value::Extension(_))
}

/// Keys whose lookup needs no realization (equality is structural
/// and cheap).
pub(crate) fn is_scalar_key(k: &Value) -> bool {
    matches!(
        k,
        Value::Keyword(_)
            | Value::Int(_)
            | Value::Str(_)
            | Value::Char(_)
            | Value::Symbol(_)
            | Value::Bool(_)
            | Value::Nil
    )
}

/// `count` of `nil`, a vector, map, set, or string (UTF-16 units,
/// like the native).
/// `count` of a live transient, by kind (`None` once frozen, so
/// the caller falls back to the native error).
fn transient_len(t: &clj_value::Transient) -> Option<usize> {
    let guard = t.lock();
    match &*guard {
        TransientKind::Vector(tv) => tv.len().ok(),
        TransientKind::Map(tm) => tm.len().ok(),
        TransientKind::Set(ts) => ts.len().ok(),
    }
}

pub(crate) fn count_of(v: &Value) -> Option<Value> {
    let n = match v {
        Value::Nil => 0,
        Value::Vector(v) => v.len(),
        Value::Array(a) => a.len(),
        Value::Map(m) => m.size(),
        Value::Set(s) => s.size(),
        Value::Str(s) => crate::coll::str_utf16_len(s),
        Value::Transient(t) => transient_len(t)?,
        Value::Extension(_) => match crate::lazy::as_splitvec(v) {
            Some(sp) => sp.len(),
            None => crate::lazy::as_subvector(v)?.len(),
        },
        _ => return None,
    };
    i64::try_from(n).ok().map(Value::Int)
}

/// `contains?` of an unsorted map, set, vector, or nil.
pub(crate) fn contains_test(coll: &Value, key: &Value) -> Option<bool> {
    match coll {
        Value::Map(m) if !m.is_sorted() && is_lookup_key(key) => Some(m.contains_key(key)),
        Value::Set(s) if !s.is_sorted() && is_lookup_key(key) => Some(s.contains(key)),
        Value::Vector(v) => match key {
            Value::Int(n) => match usize::try_from(*n as i32) {
                Ok(idx) => Some(idx < v.len()),
                Err(_) => Some(false),
            },
            _ => None,
        },
        Value::Nil => Some(false),
        _ => None,
    }
}

/// `=` over same-kind scalars (`None` for every other pair: numeric
/// categories, collections, and mixed kinds take the native).
#[inline]
pub(crate) fn scalar_eq(a: &Value, b: &Value) -> Option<bool> {
    Some(match (a, b) {
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Char(x), Value::Char(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Nil, Value::Nil) => true,
        (Value::Keyword(x), Value::Keyword(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        // Two flat long vectors compare their longs (#271 Slice 6m), as
        // do subvector windows over them (#277).
        (Value::Vector(_) | Value::Extension(_), Value::Vector(_) | Value::Extension(_)) => {
            flat_ints(a)? == flat_ints(b)?
        }
        _ => return None,
    })
}

/// The longs of a flat long vector, or of a subvector's window over one.
fn flat_ints(v: &Value) -> Option<&[i64]> {
    if let Value::Vector(x) = v {
        return x.as_flat_ints();
    }
    let sv = crate::lazy::as_subvector(v)?;
    sv.vec()
        .as_flat_ints()?
        .get(sv.start()..sv.start() + sv.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clj_value::{
        Array, ArrayDesc, ArrayStore, BaseType, Keyword, Transient, TransientKind, TransientVector,
        Vector,
    };

    #[test]
    fn flat_long_vectors_compare_inline_271() {
        let v = |xs: &[i64]| Value::Vector(Vector::from_ints(xs.to_vec()));
        assert_eq!(scalar_eq(&v(&[0, 0]), &v(&[0, 0])), Some(true));
        assert_eq!(scalar_eq(&v(&[0, 0]), &v(&[0, 1])), Some(false));
        let items = Value::Vector(Vector::from_vec(vec![Value::Nil]));
        assert_eq!(scalar_eq(&v(&[0]), &items), None);
        // Subvector windows over flat longs compare by their window.
        let sub = |xs: &[i64], a, b| {
            Value::Extension(std::sync::Arc::new(clj_value::SubVectorValue::new(
                Vector::from_ints(xs.to_vec()),
                a,
                b,
            )))
        };
        assert_eq!(scalar_eq(&sub(&[5, 1, 2], 1, 3), &v(&[1, 2])), Some(true));
        assert_eq!(scalar_eq(&v(&[1, 2]), &sub(&[1, 3, 9], 0, 2)), Some(false));
        let boxed = Value::Extension(std::sync::Arc::new(clj_value::SubVectorValue::new(
            Vector::from_vec(vec![Value::Nil, Value::Nil]),
            0,
            1,
        )));
        assert_eq!(scalar_eq(&boxed, &sub(&[1], 0, 1)), None);
        assert_eq!(scalar_eq(&v(&[1]), &Value::Int(1)), None);
    }

    #[test]
    fn tuple_and_double_keys_look_up_inline_271() {
        let tuple =
            |a: i64, b: i64| Value::Vector(Vector::from_vec(vec![Value::Int(a), Value::Int(b)]));
        // 20 entries: a hash (trie) map, past the shaped maps.
        let m = Value::Map(clj_value::Map::from_kvs_last_wins(
            (0..20).map(|i| (tuple(i, i + 1), Value::Int(i))).collect(),
        ));
        assert_eq!(get_of(&m, &tuple(3, 4), None), Some(Value::Int(3)));
        assert_eq!(
            get_of(&m, &tuple(4, 3), Some(&Value::Int(-1))),
            Some(Value::Int(-1))
        );
        assert_eq!(contains_test(&m, &tuple(19, 20)), Some(true));
        let s = Value::Set(
            clj_value::new_set()
                .insert(Value::Double(1.5))
                .insert(tuple(1, 2)),
        );
        assert_eq!(
            get_of(&s, &Value::Double(1.5), None),
            Some(Value::Double(1.5))
        );
        assert_eq!(contains_test(&s, &tuple(1, 2)), Some(true));
        // An extension key (a pending seq realizes first) is left to the
        // natives.
        let seq = Value::Extension(std::sync::Arc::new(clj_value::RealizedSeq::new(
            clj_value::Seq::eager(vec![Value::Int(3), Value::Int(4)]).expect("seq"),
        )));
        assert!(!is_lookup_key(&seq));
        assert_eq!(get_of(&m, &seq, None), None);
        assert_eq!(contains_test(&s, &seq), None);
    }

    #[test]
    fn nth_of_coverage_arms() {
        let v = Value::Vector(Vector::new_sync());
        assert_eq!(nth_of(&v, &Value::Nil, None), None);
        assert_eq!(nth_of(&v, &Value::Int(99), None), None);

        let s = Value::Str(std::sync::Arc::from("abc"));
        assert_eq!(nth_of(&s, &Value::Int(0), None), Some(Value::Char('a')));

        let arr = Value::Array(Array::new(
            ArrayDesc::flat(BaseType::Object),
            ArrayStore::Objs(vec![Value::Int(10)]),
        ));
        assert_eq!(nth_of(&arr, &Value::Int(0), None), Some(Value::Int(10)));

        let tv = Value::Transient(Transient::new(
            TransientKind::Vector(TransientVector::new()),
        ));
        assert_eq!(nth_of(&tv, &Value::Int(0), None), None);
        assert_eq!(
            nth_of(&tv, &Value::Int(-1), Some(&Value::Nil)),
            Some(Value::Nil)
        );

        let tm = Value::Transient(Transient::new(TransientKind::Map(
            clj_value::TransientMap::new(),
        )));
        assert_eq!(nth_of(&tm, &Value::Int(0), None), None);

        let kw = Value::Keyword(Keyword::new(None, "k"));
        assert_eq!(get_of(&tm, &Value::Vector(Vector::new_sync()), None), None);
        assert_eq!(get_of(&tm, &kw, None), Some(Value::Nil));
        assert_eq!(get_of(&tm, &kw, Some(&Value::Int(7))), Some(Value::Int(7)));
        assert_eq!(get_of(&tv, &kw, None), None);

        let mut t_map = clj_value::TransientMap::new();
        t_map.assoc(kw.clone(), Value::Int(99)).unwrap();
        let tm_with_val = Value::Transient(Transient::new(TransientKind::Map(t_map)));
        assert_eq!(get_of(&tm_with_val, &kw, None), Some(Value::Int(99)));

        // Split vectors answer nth/get/count from their spans.
        let sp = Value::Extension(std::sync::Arc::new(clj_value::SplitVecValue::new(
            std::sync::Arc::from("10 010 7"),
            std::sync::Arc::new(vec![(0, 2), (3, 3), (7, 1)]),
        )));
        assert_eq!(
            nth_of(&sp, &Value::Int(1), None),
            Some(Value::Str(std::sync::Arc::from("010")))
        );
        assert_eq!(
            nth_of(&sp, &Value::Int(9), Some(&Value::Nil)),
            Some(Value::Nil)
        );
        assert_eq!(
            get_of(&sp, &Value::Int(2), None),
            Some(Value::Str(std::sync::Arc::from("7")))
        );
        assert_eq!(count_of(&sp), Some(Value::Int(3)));
    }
}
