// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Pure fast-path operations compiled into the `clj-bc` LLVM bitcode.

use std::sync::Arc;

use clj_value::{ArrayStore, TransientKind, Value, ValueRef};

use crate::{OutSlot, clone_fast, is_transient_vec, transient_vec_len};

/// Maximum string byte length scanned inline for `is_ascii`.
const MAX_INLINE_STR_BYTES: usize = 128;

/// Host runtime callback returning `1` when `&Value` is a long ASCII string.
pub type StrAsciiFn = extern "C" fn(&Value) -> u8;

/// Unary bitcode opcodes.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BcOp1 {
    Inc = 0,
    Dec = 1,
    Neg = 2,
    BitNot = 3,
    ZeroP = 4,
    PosP = 5,
    NegP = 6,
    EvenP = 7,
    OddP = 8,
    Not = 9,
    NilP = 10,
    SomeP = 11,
    StringP = 12,
    IntCast = 13,
    LongCast = 14,
    DoubleCast = 15,
    Count = 16,
    EmptyP = 17,
    Peek = 18,
    First = 19,
    PopBang = 20,
}

/// Binary bitcode opcodes.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BcOp2 {
    Add = 0,
    Sub = 1,
    Mul = 2,
    Lt = 3,
    Lte = 4,
    Gt = 5,
    Gte = 6,
    NumEq = 7,
    Eq = 8,
    NotEq = 9,
    Quot = 10,
    Rem = 11,
    Mod = 12,
    BitAnd = 13,
    BitOr = 14,
    BitXor = 15,
    Shl = 16,
    Shr = 17,
    Ushr = 18,
    Min = 19,
    Max = 20,
    Nth = 21,
    Get = 22,
    Contains = 23,
    StrStartsWith = 24,
    StrEndsWith = 25,
    StrIncludes = 26,
    ConjBang = 27,
    Aget = 28,
}

/// Ternary bitcode opcodes.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BcOp3 {
    AssocBang = 0,
    Nth3 = 1,
    Get3 = 2,
    Aset = 3,
}

pub(crate) const OP1_SYMBOLS: &[(&str, &str)] = &[
    ("inc", "rt_bc_1_inc"),
    ("inc'", "rt_bc_1_inc"),
    ("dec", "rt_bc_1_dec"),
    ("dec'", "rt_bc_1_dec"),
    ("-", "rt_bc_1_neg"),
    ("-'", "rt_bc_1_neg"),
    ("bit-not", "rt_bc_1_bit_not"),
    ("zero?", "rt_bc_1_zero_p"),
    ("pos?", "rt_bc_1_pos_p"),
    ("neg?", "rt_bc_1_neg_p"),
    ("even?", "rt_bc_1_even_p"),
    ("odd?", "rt_bc_1_odd_p"),
    ("not", "rt_bc_1_not"),
    ("nil?", "rt_bc_1_nil_p"),
    ("some?", "rt_bc_1_some_p"),
    ("string?", "rt_bc_1_string_p"),
    ("int", "rt_bc_1_int"),
    ("long", "rt_bc_1_long"),
    ("double", "rt_bc_1_double"),
    ("count", "rt_bc_1_count"),
    ("empty?", "rt_bc_1_empty_p"),
    ("peek", "rt_bc_1_peek"),
    ("first", "rt_bc_1_first"),
    ("pop!", "rt_bc_1_pop_bang"),
];

pub(crate) const OP2_SYMBOLS: &[(&str, &str)] = &[
    ("+", "rt_bc_2_add"),
    ("+'", "rt_bc_2_add"),
    ("-", "rt_bc_2_sub"),
    ("-'", "rt_bc_2_sub"),
    ("*", "rt_bc_2_mul"),
    ("*'", "rt_bc_2_mul"),
    ("<", "rt_bc_2_lt"),
    ("<=", "rt_bc_2_lte"),
    (">", "rt_bc_2_gt"),
    (">=", "rt_bc_2_gte"),
    ("==", "rt_bc_2_num_eq"),
    ("=", "rt_bc_2_eq"),
    ("not=", "rt_bc_2_not_eq"),
    ("quot", "rt_bc_2_quot"),
    ("rem", "rt_bc_2_rem"),
    ("mod", "rt_bc_2_mod"),
    ("bit-and", "rt_bc_2_bit_and"),
    ("bit-or", "rt_bc_2_bit_or"),
    ("bit-xor", "rt_bc_2_bit_xor"),
    ("bit-shift-left", "rt_bc_2_shl"),
    ("bit-shift-right", "rt_bc_2_shr"),
    ("unsigned-bit-shift-right", "rt_bc_2_ushr"),
    ("min", "rt_bc_2_min"),
    ("max", "rt_bc_2_max"),
    ("nth", "rt_bc_2_nth"),
    ("get", "rt_bc_2_get"),
    ("contains?", "rt_bc_2_contains"),
    ("conj!", "rt_bc_2_conj_bang"),
    ("aget", "rt_bc_2_aget"),
];

pub(crate) const OP3_SYMBOLS: &[(&str, &str)] = &[
    ("assoc!", "rt_bc_3_assoc_bang"),
    ("aset", "rt_bc_3_aset"),
    ("nth", "rt_bc_3_nth"),
    ("get", "rt_bc_3_get"),
];

pub(crate) const STR2_SYMBOLS: &[(&str, &str)] = &[
    ("starts-with?", "rt_bc_2_str_starts_with"),
    ("ends-with?", "rt_bc_2_str_ends_with"),
    ("includes?", "rt_bc_2_str_includes"),
];

/// Map `(clojure.core name, arity)` to its bitcode entrypoint symbol, if covered.
#[must_use]
pub fn bc_op_symbol(name: &str, arity: usize) -> Option<&'static str> {
    let table = match arity {
        1 => OP1_SYMBOLS,
        2 => OP2_SYMBOLS,
        3 => OP3_SYMBOLS,
        _ => return None,
    };
    table.iter().find(|(n, _)| *n == name).map(|(_, sym)| *sym)
}

/// Map `(namespace, name, arity)` to its bitcode entrypoint symbol, if covered.
#[must_use]
pub fn bc_ns_op_symbol(ns: Option<&str>, name: &str, arity: usize) -> Option<&'static str> {
    match ns {
        Some("clojure.core") | None => bc_op_symbol(name, arity),
        Some("clojure.string") if arity == 2 => STR2_SYMBOLS
            .iter()
            .find(|(n, _)| *n == name)
            .map(|(_, sym)| *sym),
        _ => None,
    }
}

/// Effect-position (`do` discarded result) transient bitcode symbol, skipping
/// the redundant transient `Arc` clone/drop when mutation succeeds.
#[must_use]
pub fn bc_fx_symbol(name: &str, arity: usize) -> Option<&'static str> {
    match (name, arity) {
        ("pop!", 1) => Some("rt_bc_1_pop_bang_fx"),
        ("conj!", 2) => Some("rt_bc_2_conj_bang_fx"),
        ("assoc!", 3) => Some("rt_bc_3_assoc_bang_fx"),
        _ => None,
    }
}

#[inline]
fn is_ascii_cached(v: &Value, s: &Arc<str>, str_ascii: Option<StrAsciiFn>) -> bool {
    if s.len() <= MAX_INLINE_STR_BYTES {
        return s.is_ascii();
    }
    str_ascii.is_some_and(|f| f(v) != 0)
}

#[inline]
fn write_val<O: OutSlot>(out: &mut O, val: Value) -> bool {
    out.write_value(val);
    true
}

#[inline(always)]
fn finish_bang<O: OutSlot>(out: &mut O, ok: bool, tval: &Value, keep_ret: bool) -> bool {
    if !ok {
        return false;
    }
    if keep_ret {
        clone_fast(out, tval)
    } else {
        write_val(out, Value::Nil)
    }
}

#[inline]
fn write_val_ref<O: OutSlot>(out: &mut O, vr: ValueRef<'_>) -> bool {
    match vr {
        ValueRef::Int(n) => write_val(out, Value::Int(n)),
        ValueRef::Double(d) => write_val(out, Value::Double(d)),
        ValueRef::Char(c) => write_val(out, Value::Char(c)),
        ValueRef::Str(_) => false,
        ValueRef::Ref(v) => clone_fast(out, v),
    }
}

#[derive(Clone, Copy)]
enum PairScalar {
    Int(i64),
    Double(f64),
    Char(char),
}

#[inline]
fn pair_scalar(vr: ValueRef<'_>) -> Option<PairScalar> {
    // Only generic storage reaches here: flat rows return first, and
    // `flat_val_ref` never yields chars.
    match vr {
        ValueRef::Ref(Value::Int(n)) => Some(PairScalar::Int(*n)),
        ValueRef::Ref(Value::Double(d)) => Some(PairScalar::Double(*d)),
        ValueRef::Ref(Value::Char(c)) => Some(PairScalar::Char(*c)),
        _ => None,
    }
}

#[inline]
fn subvec_val_ref(
    backing: &clj_value::Vector,
    start: usize,
    end: usize,
    i: usize,
) -> Option<ValueRef<'_>> {
    if i < end.saturating_sub(start) {
        start
            .checked_add(i)
            .and_then(|idx| backing.get_val_ref(idx))
    } else {
        None
    }
}

#[cold]
#[inline(never)]
fn count_subvec(e: &dyn clj_value::ExtensionValue) -> Option<usize> {
    e.as_subvector_parts()
        .map(|(_, start, end)| end.saturating_sub(start))
}

#[inline]
fn coll_count(v: &Value, str_ascii: Option<StrAsciiFn>) -> Option<usize> {
    match v {
        Value::Nil => Some(0),
        Value::Vector(v) => Some(v.len()),
        Value::List(l) => Some(l.len()),
        Value::Map(m) => m.len_opt(),
        Value::Set(s) => Some(s.size()),
        Value::Str(s) if is_ascii_cached(v, s, str_ascii) => Some(s.len()),
        Value::Transient(t) => transient_vec_len(t),
        Value::Extension(e) => count_subvec(e.as_ref()),
        _ => None,
    }
}

#[inline(always)]
pub(crate) fn apply1<O: OutSlot>(
    out: &mut O,
    op: BcOp1,
    a: &Value,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    match op {
        BcOp1::Inc | BcOp1::Dec | BcOp1::Neg => apply1_arith(out, op, a),
        BcOp1::ZeroP | BcOp1::PosP | BcOp1::NegP | BcOp1::EvenP | BcOp1::OddP => {
            apply1_num_pred(out, op, a)
        }
        BcOp1::IntCast | BcOp1::LongCast | BcOp1::DoubleCast => apply1_cast(out, op, a),
        BcOp1::BitNot => match a {
            Value::Int(x) => write_val(out, Value::Int(!x)),
            _ => false,
        },
        BcOp1::Not => write_val(
            out,
            Value::Bool(matches!(a, Value::Nil | Value::Bool(false))),
        ),
        BcOp1::NilP => write_val(out, Value::Bool(matches!(a, Value::Nil))),
        BcOp1::SomeP => write_val(out, Value::Bool(!matches!(a, Value::Nil))),
        BcOp1::StringP => write_val(out, Value::Bool(matches!(a, Value::Str(_)))),
        BcOp1::Count | BcOp1::EmptyP | BcOp1::Peek | BcOp1::First | BcOp1::PopBang => {
            apply1_coll(out, op, a, str_ascii)
        }
    }
}

#[inline(always)]
fn apply1_coll<O: OutSlot>(
    out: &mut O,
    op: BcOp1,
    a: &Value,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    match op {
        BcOp1::Count => coll_count(a, str_ascii)
            .and_then(|n| i64::try_from(n).ok())
            .is_some_and(|n| write_val(out, Value::Int(n))),
        BcOp1::EmptyP => match a {
            Value::Str(s) => write_val(out, Value::Bool(s.is_empty())),
            _ => coll_count(a, str_ascii).is_some_and(|n| write_val(out, Value::Bool(n == 0))),
        },
        BcOp1::Peek => apply1_peek(out, a),
        BcOp1::First => apply1_first(out, a),
        _ => pop_bang_fast(out, a, true),
    }
}

#[inline]
fn apply1_arith<O: OutSlot>(out: &mut O, op: BcOp1, a: &Value) -> bool {
    match (op, a) {
        (BcOp1::Inc, Value::Int(x)) => x
            .checked_add(1)
            .is_some_and(|r| write_val(out, Value::Int(r))),
        (BcOp1::Inc, Value::Double(x)) => write_val(out, Value::Double(x + 1.0)),
        (BcOp1::Dec, Value::Int(x)) => x
            .checked_sub(1)
            .is_some_and(|r| write_val(out, Value::Int(r))),
        (BcOp1::Dec, Value::Double(x)) => write_val(out, Value::Double(x - 1.0)),
        (BcOp1::Neg, Value::Int(x)) => x
            .checked_neg()
            .is_some_and(|r| write_val(out, Value::Int(r))),
        (BcOp1::Neg, Value::Double(x)) => write_val(out, Value::Double(-x)),
        _ => false,
    }
}

#[inline]
fn apply1_num_pred<O: OutSlot>(out: &mut O, op: BcOp1, a: &Value) -> bool {
    let ans = match (op, a) {
        (BcOp1::ZeroP, Value::Int(x)) => *x == 0,
        (BcOp1::ZeroP, Value::Double(x)) => *x == 0.0,
        (BcOp1::PosP, Value::Int(x)) => *x > 0,
        (BcOp1::PosP, Value::Double(x)) => *x > 0.0,
        (BcOp1::NegP, Value::Int(x)) => *x < 0,
        (BcOp1::NegP, Value::Double(x)) => *x < 0.0,
        (BcOp1::EvenP, Value::Int(x)) => (*x & 1) == 0,
        (BcOp1::OddP, Value::Int(x)) => (*x & 1) != 0,
        _ => return false,
    };
    write_val(out, Value::Bool(ans))
}

#[inline]
fn apply1_cast<O: OutSlot>(out: &mut O, op: BcOp1, a: &Value) -> bool {
    match (op, a) {
        (BcOp1::IntCast, Value::Int(x)) if i32::try_from(*x).is_ok() => {
            write_val(out, Value::Int(*x))
        }
        (BcOp1::IntCast, Value::Char(c)) => write_val(out, Value::Int(i64::from(u32::from(*c)))),
        (BcOp1::LongCast, Value::Int(x)) => write_val(out, Value::Int(*x)),
        (BcOp1::LongCast, Value::Char(c)) => write_val(out, Value::Int(i64::from(u32::from(*c)))),
        (BcOp1::DoubleCast, Value::Int(x)) => write_val(out, Value::Double(*x as f64)),
        (BcOp1::DoubleCast, Value::Double(x)) => write_val(out, Value::Double(*x)),
        _ => false,
    }
}

#[inline]
fn apply1_peek<O: OutSlot>(out: &mut O, a: &Value) -> bool {
    match a {
        Value::Nil => write_val(out, Value::Nil),
        Value::List(l) => match l.iter().next() {
            Some(v) => clone_fast(out, v),
            None => write_val(out, Value::Nil),
        },
        // Queues ride on metadata-marked vectors (FIFO peek in clj-eval); bail to fallback.
        Value::Vector(v) if v.meta().is_none() => {
            match v.len().checked_sub(1).and_then(|last| v.get_val_ref(last)) {
                Some(vr) => write_val_ref(out, vr),
                None => write_val(out, Value::Nil),
            }
        }
        Value::Extension(e) => peek_subvec(out, e.as_ref()),
        _ => false,
    }
}

#[cold]
#[inline(never)]
fn peek_subvec<O: OutSlot>(out: &mut O, e: &dyn clj_value::ExtensionValue) -> bool {
    let Some((v, start, end)) = e.as_subvector_parts() else {
        return false;
    };
    match end
        .checked_sub(1)
        .filter(|&last| last >= start)
        .and_then(|last| v.get_val_ref(last))
    {
        Some(vr) => write_val_ref(out, vr),
        None => write_val(out, Value::Nil),
    }
}

#[inline]
fn apply1_first<O: OutSlot>(out: &mut O, a: &Value) -> bool {
    match a {
        Value::Nil => write_val(out, Value::Nil),
        Value::List(l) => match l.iter().next() {
            Some(v) => clone_fast(out, v),
            None => write_val(out, Value::Nil),
        },
        Value::Vector(v) => match v.get_val_ref(0) {
            Some(vr) => write_val_ref(out, vr),
            None => write_val(out, Value::Nil),
        },
        Value::Str(s) => match s.chars().next() {
            Some(c) if (c as u32) < 0x1_0000 => write_val(out, Value::Char(c)),
            None => write_val(out, Value::Nil),
            _ => false,
        },
        Value::Extension(e) => first_subvec(out, e.as_ref()),
        _ => false,
    }
}

#[cold]
#[inline(never)]
fn first_subvec<O: OutSlot>(out: &mut O, e: &dyn clj_value::ExtensionValue) -> bool {
    let Some((v, start, end)) = e.as_subvector_parts() else {
        return false;
    };
    match subvec_val_ref(v, start, end, 0) {
        Some(vr) => write_val_ref(out, vr),
        None => write_val(out, Value::Nil),
    }
}

#[inline]
pub(crate) fn pop_bang_fast<O: OutSlot>(out: &mut O, a: &Value, keep_ret: bool) -> bool {
    let Some(t) = is_transient_vec(a) else {
        return false;
    };
    let ok = {
        let mut guard = t.lock();
        if let TransientKind::Vector(tv) = &mut *guard {
            tv.pop_scalar_opt()
        } else {
            false
        }
    };
    finish_bang(out, ok, a, keep_ret)
}

#[inline]
pub(crate) fn conj_bang_fast<O: OutSlot>(
    out: &mut O,
    a: &Value,
    b: &Value,
    keep_ret: bool,
) -> bool {
    let Some(t) = is_transient_vec(a) else {
        return false;
    };
    let ok = {
        let mut guard = t.lock();
        if let TransientKind::Vector(tv) = &mut *guard {
            match b {
                Value::Int(n) => tv.conj_int_no_grow(*n),
                Value::Double(d) => tv.conj_double_no_grow(*d),
                _ => false,
            }
        } else {
            false
        }
    };
    finish_bang(out, ok, a, keep_ret)
}

#[inline(always)]
pub(crate) fn apply2<O: OutSlot>(
    out: &mut O,
    op: BcOp2,
    a: &Value,
    b: &Value,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    match op {
        BcOp2::Add | BcOp2::Sub | BcOp2::Mul | BcOp2::Min | BcOp2::Max => {
            apply2_arith(out, op, a, b)
        }
        BcOp2::Lt | BcOp2::Lte | BcOp2::Gt | BcOp2::Gte | BcOp2::NumEq => apply2_cmp(out, op, a, b),
        BcOp2::Eq | BcOp2::NotEq => apply2_eq(out, op == BcOp2::NotEq, a, b),
        BcOp2::Quot
        | BcOp2::Rem
        | BcOp2::Mod
        | BcOp2::BitAnd
        | BcOp2::BitOr
        | BcOp2::BitXor
        | BcOp2::Shl
        | BcOp2::Shr
        | BcOp2::Ushr => apply2_int_ops(out, op, a, b),
        BcOp2::Nth => nth_fast(out, a, b, None, str_ascii),
        BcOp2::Get => get_fast(out, a, b, None, str_ascii),
        BcOp2::Contains => contains_fast(out, a, b),
        BcOp2::StrStartsWith | BcOp2::StrEndsWith | BcOp2::StrIncludes => {
            apply2_str_pred(out, op, a, b)
        }
        BcOp2::ConjBang => conj_bang_fast(out, a, b, true),
        BcOp2::Aget => index_i32(b)
            .and_then(|i| array_item(a, i))
            .is_some_and(|x| write_val_ref(out, x)),
    }
}

#[inline]
fn bytes_contains(haystack: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let Some(limit) = haystack.len().checked_sub(needle.len()) else {
        return false;
    };
    (0..=limit).any(|i| {
        haystack.get(i).copied() == Some(first)
            && haystack.get(i + 1..i + needle.len()) == Some(rest)
    })
}

#[inline(always)]
fn apply2_str_pred<O: OutSlot>(out: &mut O, op: BcOp2, a: &Value, b: &Value) -> bool {
    let (Value::Str(s), Value::Str(p)) = (a, b) else {
        return false;
    };
    let hit = match op {
        BcOp2::StrStartsWith => s.as_bytes().starts_with(p.as_bytes()),
        BcOp2::StrEndsWith => s.as_bytes().ends_with(p.as_bytes()),
        _ => bytes_contains(s.as_bytes(), p.as_bytes()),
    };
    out.write_value(Value::Bool(hit));
    true
}

#[inline(always)]
fn apply2_arith<O: OutSlot>(out: &mut O, op: BcOp2, a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => {
            let res = match op {
                BcOp2::Add => x.checked_add(*y),
                BcOp2::Sub => x.checked_sub(*y),
                BcOp2::Mul => x.checked_mul(*y),
                BcOp2::Min => Some((*x).min(*y)),
                _ => Some((*x).max(*y)),
            };
            res.is_some_and(|r| write_val(out, Value::Int(r)))
        }
        (Value::Double(x), Value::Double(y)) => {
            float_arith(op, *x, *y).is_some_and(|v| write_val(out, Value::Double(v)))
        }
        (Value::Int(x), Value::Double(y)) => {
            float_arith(op, *x as f64, *y).is_some_and(|v| write_val(out, Value::Double(v)))
        }
        (Value::Double(x), Value::Int(y)) => {
            float_arith(op, *x, *y as f64).is_some_and(|v| write_val(out, Value::Double(v)))
        }
        _ => false,
    }
}

#[inline]
fn float_arith(op: BcOp2, x: f64, y: f64) -> Option<f64> {
    match op {
        BcOp2::Add => Some(x + y),
        BcOp2::Sub => Some(x - y),
        BcOp2::Mul => Some(x * y),
        // NaN semantics match Java `Math.min` / `Math.max` via fallback.
        BcOp2::Min if !x.is_nan() && !y.is_nan() => Some(if x <= y { x } else { y }),
        BcOp2::Max if !x.is_nan() && !y.is_nan() => Some(if x >= y { x } else { y }),
        _ => None,
    }
}

#[inline]
fn apply2_cmp<O: OutSlot>(out: &mut O, op: BcOp2, a: &Value, b: &Value) -> bool {
    let ans = match (a, b) {
        (Value::Int(x), Value::Int(y)) => cmp_ord(op, x, y),
        (Value::Double(x), Value::Double(y)) => cmp_f64(op, *x, *y),
        (Value::Int(x), Value::Double(y)) => cmp_f64(op, *x as f64, *y),
        (Value::Double(x), Value::Int(y)) => cmp_f64(op, *x, *y as f64),
        _ => return false,
    };
    write_val(out, Value::Bool(ans))
}

#[inline]
fn cmp_ord(op: BcOp2, x: &i64, y: &i64) -> bool {
    match op {
        BcOp2::Lt => x < y,
        BcOp2::Lte => x <= y,
        BcOp2::Gt => x > y,
        BcOp2::Gte => x >= y,
        _ => x == y,
    }
}

#[inline]
fn cmp_f64(op: BcOp2, x: f64, y: f64) -> bool {
    match op {
        BcOp2::Lt => x < y,
        BcOp2::Lte => x <= y,
        BcOp2::Gt => x > y,
        BcOp2::Gte => x >= y,
        _ => x == y,
    }
}

#[inline]
fn apply2_eq<O: OutSlot>(out: &mut O, invert: bool, a: &Value, b: &Value) -> bool {
    let eq = match (a, b) {
        (Value::Int(x), Value::Int(y)) => x == y,
        (Value::Char(x), Value::Char(y)) => x == y,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Nil, Value::Nil) => true,
        (Value::Double(x), Value::Double(y)) if !x.is_nan() && !y.is_nan() => x == y,
        (Value::Keyword(x), Value::Keyword(y)) => x == y,
        (Value::Str(x), Value::Str(y)) => x == y,
        // Two flat long vectors compare their longs (#271 Slice 6m).
        (Value::Vector(x), Value::Vector(y)) => match (x.as_flat_ints(), y.as_flat_ints()) {
            (Some(xs), Some(ys)) => xs == ys,
            _ => return false,
        },
        (
            Value::Int(_) | Value::Char(_) | Value::Bool(_) | Value::Nil,
            Value::Nil | Value::Bool(_),
        )
        | (Value::Nil | Value::Bool(_), Value::Int(_) | Value::Char(_)) => false,
        _ => return false,
    };
    write_val(out, Value::Bool(eq ^ invert))
}

#[inline]
fn apply2_int_ops<O: OutSlot>(out: &mut O, op: BcOp2, a: &Value, b: &Value) -> bool {
    let (Value::Int(x), Value::Int(y)) = (a, b) else {
        return false;
    };
    let shift = (*y as u64) as u32 & 63;
    let res = match op {
        BcOp2::Quot => x.checked_div(*y),
        BcOp2::Rem => x.checked_rem(*y),
        BcOp2::Mod => java_mod(*x, *y),
        BcOp2::BitAnd => Some(x & y),
        BcOp2::BitOr => Some(x | y),
        BcOp2::BitXor => Some(x ^ y),
        BcOp2::Shl => Some(x.wrapping_shl(shift)),
        BcOp2::Shr => Some(x.wrapping_shr(shift)),
        _ => Some(((*x as u64).wrapping_shr(shift)) as i64),
    };
    res.is_some_and(|r| write_val(out, Value::Int(r)))
}

#[inline]
fn java_mod(x: i64, y: i64) -> Option<i64> {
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

#[inline]
fn index_i32(v: &Value) -> Option<usize> {
    match v {
        Value::Int(n) => i32::try_from(*n).ok().and_then(|i| usize::try_from(i).ok()),
        _ => None,
    }
}

#[inline]
fn nth_str_fast(
    v: &Value,
    s: &Arc<str>,
    idx: usize,
    str_ascii: Option<StrAsciiFn>,
) -> Option<Option<char>> {
    if is_ascii_cached(v, s, str_ascii) {
        return Some(s.as_bytes().get(idx).copied().map(char::from));
    }
    None
}

#[inline]
fn nth_fast<O: OutSlot>(
    out: &mut O,
    coll: &Value,
    idx: &Value,
    nf: Option<&Value>,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    let Value::Int(n) = idx else {
        return false;
    };
    let Ok(i32_n) = i32::try_from(*n) else {
        return false;
    };
    let ok = usize::try_from(i32_n).ok();
    match coll {
        Value::Vector(v) => match ok.and_then(|i| v.get_val_ref(i)) {
            Some(vr) => write_val_ref(out, vr),
            None => nf.is_some_and(|d| clone_fast(out, d)),
        },
        Value::Str(s) => nth_str_slot(out, coll, s, ok, nf, str_ascii),
        Value::Transient(t) => nth_transient(out, t, ok, nf),
        Value::Extension(e) => nth_subvec(out, e.as_ref(), ok, nf),
        Value::MapEntry { key, val, .. } => nth_entry(out, key, val, ok, nf),
        _ => false,
    }
}

/// A map entry's key (0) or value (1), as `[k v]` destructuring reads
/// it; other indices take `nf` (or the general read's error).
fn nth_entry<O: OutSlot>(
    out: &mut O,
    key: &Value,
    val: &Value,
    ok: Option<usize>,
    nf: Option<&Value>,
) -> bool {
    match ok {
        Some(0) => clone_fast(out, key),
        Some(1) => clone_fast(out, val),
        _ => nf.is_some_and(|d| clone_fast(out, d)),
    }
}

/// `(nth v i)` over flat vector storage, the front compiled code calls
/// before the general read (#271): longs and doubles are written in
/// place, generic items cloned; `false` (tries, strings, transients,
/// indices out of range, non-long indices) leaves `out` untouched.
#[inline(always)]
pub(crate) fn nth_flat<O: OutSlot>(out: &mut O, coll: &Value, idx: &Value) -> bool {
    let (Value::Vector(v), Value::Int(i)) = (coll, idx) else {
        return false;
    };
    match usize::try_from(*i).ok().and_then(|i| v.flat_val_ref(i)) {
        Some(ValueRef::Int(n)) => write_val(out, Value::Int(n)),
        Some(ValueRef::Double(d)) => write_val(out, Value::Double(d)),
        Some(ValueRef::Ref(item)) => clone_item(out, item),
        _ => false,
    }
}

/// [`clone_fast`] out of line: its variant switch would give the front a
/// stack frame on every path.
#[inline(never)]
fn clone_item<O: OutSlot>(out: &mut O, item: &Value) -> bool {
    clone_fast(out, item)
}

/// A row and its column offset. Check the largest column against
/// the window, not just its backing storage, before adding the offset.
#[inline]
fn flat_row(
    outer: &clj_value::Vector,
    i: usize,
    last: usize,
) -> Option<(&clj_value::Vector, usize)> {
    match outer.as_flat_values()?.get(i)? {
        Value::Vector(row) => Some((row, 0)),
        Value::Extension(e) => {
            let (row, start, end) = e.as_subvector_parts()?;
            (last < end.saturating_sub(start)).then_some((row, start))
        }
        _ => None,
    }
}

/// `(get-in m [i j])` over flat vectors or row windows, the front compiled
/// code calls before the general read (#277): longs and doubles are
/// written in place, generic items cloned; `false` (non-vector levels,
/// non-long keys, indices out of range) leaves `out` untouched. The
/// 1-tuple keeps the inlined read's construction attributed to the
/// match header (llvm-cov DA:0 otherwise).
#[inline(always)]
pub(crate) fn get_in2_flat<O: OutSlot>(out: &mut O, m: &Value, k1: &Value, k2: &Value) -> bool {
    let (Value::Vector(outer), Value::Int(i), Value::Int(j)) = (m, k1, k2) else {
        return false;
    };
    let (Ok(i), Ok(j)) = (usize::try_from(*i), usize::try_from(*j)) else {
        return false;
    };
    let Some((row, offset)) = flat_row(outer, i, j) else {
        return false;
    };
    match (row.flat_val_ref(offset + j),) {
        (Some(ValueRef::Int(n)),) => write_val(out, Value::Int(n)),
        (Some(ValueRef::Double(d)),) => write_val(out, Value::Double(d)),
        (Some(ValueRef::Ref(item)),) => clone_item(out, item),
        _ => false,
    }
}

/// Two scalar `(get-in m [row column])` reads from the same flat matrix
/// row. `false` leaves both outputs untouched so compiled code can run
/// the original reads in order.
#[inline(always)]
pub(crate) fn get_in2_pair_flat<O: OutSlot>(
    out1: &mut O,
    out2: &mut O,
    m: &Value,
    row_idx: &Value,
    col1: &Value,
    col2: &Value,
) -> bool {
    let (Value::Vector(outer), Value::Int(i), Value::Int(j), Value::Int(k)) =
        (m, row_idx, col1, col2)
    else {
        return false;
    };
    let (Ok(i), Ok(j), Ok(k)) = (
        usize::try_from(*i),
        usize::try_from(*j),
        usize::try_from(*k),
    ) else {
        return false;
    };
    let Some((row, offset)) = flat_row(outer, i, j.max(k)) else {
        return false;
    };
    let (j, k) = (offset + j, offset + k);
    if let Some(values) = row.as_flat_doubles() {
        let (Some(first), Some(second)) = (values.get(j), values.get(k)) else {
            return false;
        };
        out1.write_value(Value::Double(*first));
        out2.write_value(Value::Double(*second));
        return true;
    }
    if let Some(values) = row.as_flat_ints() {
        let (Some(first), Some(second)) = (values.get(j), values.get(k)) else {
            return false;
        };
        out1.write_value(Value::Int(*first));
        out2.write_value(Value::Int(*second));
        return true;
    }
    let (Some(first), Some(second)) = (row.flat_val_ref(j), row.flat_val_ref(k)) else {
        return false;
    };
    let (Some(first), Some(second)) = (pair_scalar(first), pair_scalar(second)) else {
        return false;
    };
    match first {
        PairScalar::Int(n) => out1.write_value(Value::Int(n)),
        PairScalar::Double(d) => out1.write_value(Value::Double(d)),
        PairScalar::Char(c) => out1.write_value(Value::Char(c)),
    }
    match second {
        PairScalar::Int(n) => out2.write_value(Value::Int(n)),
        PairScalar::Double(d) => out2.write_value(Value::Double(d)),
        PairScalar::Char(c) => out2.write_value(Value::Char(c)),
    }
    true
}

#[cold]
#[inline(never)]
fn nth_subvec<O: OutSlot>(
    out: &mut O,
    e: &dyn clj_value::ExtensionValue,
    ok: Option<usize>,
    nf: Option<&Value>,
) -> bool {
    let Some((v, start, end)) = e.as_subvector_parts() else {
        return false;
    };
    match ok.and_then(|i| subvec_val_ref(v, start, end, i)) {
        Some(vr) => write_val_ref(out, vr),
        None => nf.is_some_and(|d| clone_fast(out, d)),
    }
}

#[inline]
fn nth_str_slot<O: OutSlot>(
    out: &mut O,
    coll: &Value,
    s: &Arc<str>,
    ok: Option<usize>,
    nf: Option<&Value>,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    match ok {
        Some(i) => match nth_str_fast(coll, s, i, str_ascii) {
            Some(Some(c)) => write_val(out, Value::Char(c)),
            Some(None) => nf.is_some_and(|d| clone_fast(out, d)),
            None => false,
        },
        None => nf.is_some_and(|d| clone_fast(out, d)),
    }
}

#[inline]
fn nth_transient<O: OutSlot>(
    out: &mut O,
    t: &clj_value::Transient,
    ok: Option<usize>,
    nf: Option<&Value>,
) -> bool {
    let guard = t.lock();
    let TransientKind::Vector(tv) = &*guard else {
        return false;
    };
    match ok {
        Some(i) => match tv.get_val_ref(i) {
            Some(vr) => write_val_ref(out, vr),
            None if tv.len().is_ok() => nf.is_some_and(|d| clone_fast(out, d)),
            None => false,
        },
        None => tv.len().is_ok() && nf.is_some_and(|d| clone_fast(out, d)),
    }
}

#[inline]
fn write_not_found<O: OutSlot>(out: &mut O, nf: Option<&Value>) -> bool {
    match nf {
        Some(d) => clone_fast(out, d),
        None => write_val(out, Value::Nil),
    }
}

#[inline]
fn get_str_fast<O: OutSlot>(
    out: &mut O,
    coll: &Value,
    s: &Arc<str>,
    key: &Value,
    nf: Option<&Value>,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    let Value::Int(n) = key else {
        return false;
    };
    match usize::try_from(*n).ok() {
        Some(i) => match nth_str_fast(coll, s, i, str_ascii) {
            Some(Some(c)) => write_val(out, Value::Char(c)),
            Some(None) => write_not_found(out, nf),
            None => false,
        },
        None => write_not_found(out, nf),
    }
}

#[inline]
fn get_fast<O: OutSlot>(
    out: &mut O,
    coll: &Value,
    key: &Value,
    nf: Option<&Value>,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    match coll {
        Value::Nil => write_not_found(out, nf),
        Value::Vector(v) => match index_i32(key) {
            Some(i) => match v.get_val_ref(i) {
                Some(vr) => write_val_ref(out, vr),
                None => write_not_found(out, nf),
            },
            None => false,
        },
        Value::Str(s) => get_str_fast(out, coll, s, key, nf, str_ascii),
        Value::Extension(e) => get_subvec(out, e.as_ref(), key, nf),
        _ => match small_lookup(coll, key) {
            Some(Some(val)) => clone_fast(out, val),
            Some(None) => write_not_found(out, nf),
            None => false,
        },
    }
}

#[cold]
#[inline(never)]
fn get_subvec<O: OutSlot>(
    out: &mut O,
    e: &dyn clj_value::ExtensionValue,
    key: &Value,
    nf: Option<&Value>,
) -> bool {
    let Some((v, start, end)) = e.as_subvector_parts() else {
        return false;
    };
    match index_i32(key) {
        Some(i) => match subvec_val_ref(v, start, end, i) {
            Some(vr) => write_val_ref(out, vr),
            None => write_not_found(out, nf),
        },
        None => false,
    }
}

/// A small map's value or a small set's member by a scalar key
/// (`Some(None)`: absent; `None`: any other collection or key, which
/// takes the runtime), shared by `get`, `contains?` and read chains
/// (#271).
#[inline(always)]
fn small_lookup<'a>(coll: &'a Value, key: &Value) -> Option<Option<&'a Value>> {
    match coll {
        Value::Map(m) => m.get_small_scalar(key),
        Value::Set(s) => s.get_small_scalar(key),
        _ => None,
    }
}

#[cold]
#[inline(never)]
fn contains_subvec(e: &dyn clj_value::ExtensionValue, key: &Value) -> Option<bool> {
    match (e.as_subvector_parts(), key) {
        (Some((_, start, end)), Value::Int(n)) => {
            Some(usize::try_from(*n).is_ok_and(|idx| idx < end.saturating_sub(start)))
        }
        _ => None,
    }
}

#[inline]
fn contains_fast<O: OutSlot>(out: &mut O, coll: &Value, key: &Value) -> bool {
    let ans = match coll {
        Value::Nil => false,
        Value::Vector(v) => match key {
            Value::Int(n) => usize::try_from(*n).is_ok_and(|idx| idx < v.len()),
            _ => return false,
        },
        Value::Extension(e) => match contains_subvec(e.as_ref(), key) {
            Some(hit) => hit,
            None => return false,
        },
        _ => match small_lookup(coll, key) {
            Some(found) => found.is_some(),
            None => return false,
        },
    };
    write_val(out, Value::Bool(ans))
}

#[inline(always)]
pub(crate) fn apply3<O: OutSlot>(
    out: &mut O,
    op: BcOp3,
    a: &Value,
    b: &Value,
    c: &Value,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    match op {
        BcOp3::Nth3 => nth_fast(out, a, b, Some(c), str_ascii),
        BcOp3::Get3 => get_fast(out, a, b, Some(c), str_ascii),
        BcOp3::AssocBang => assoc_bang_fast(out, a, b, c, true),
        BcOp3::Aset => aset(out, a, b, c),
    }
}

/// Read a primitive slot. Invalid indices, non-arrays and reference
/// stores take the ordinary runtime operation, including its errors.
#[inline]
fn array_item(a: &Value, i: usize) -> Option<ValueRef<'static>> {
    let Value::Array(a) = a else {
        return None;
    };
    match &*a.lock() {
        ArrayStore::Doubles(xs) => Some(ValueRef::Double(*xs.get(i)?)),
        ArrayStore::Longs(xs) => Some(ValueRef::Int(*xs.get(i)?)),
        ArrayStore::Ints(xs) => Some(ValueRef::Int(i64::from(*xs.get(i)?))),
        _ => None,
    }
}

#[inline]
pub(crate) fn scalar_array_item(
    a: &Value,
    idx: i64,
    kind: &mut u8,
    bits: &mut i64,
    allow_fp: bool,
) -> bool {
    let Ok(i) = i32::try_from(idx).and_then(usize::try_from) else {
        return false;
    };
    let Some((k, v)) = array_item(a, i).and_then(|r| scalar_val_ref(r, allow_fp)) else {
        return false;
    };
    *kind = k;
    *bits = v;
    true
}

/// Store only an exact, in-bounds match, returning the original value.
/// A miss must leave both the array and the output untouched.
#[inline]
fn aset<O: OutSlot>(out: &mut O, a: &Value, b: &Value, c: &Value) -> bool {
    let (Value::Array(a), Some(i)) = (a, index_i32(b)) else {
        return false;
    };
    match (&mut *a.lock(), c) {
        (ArrayStore::Doubles(xs), Value::Double(x)) if i < xs.len() => xs[i] = *x,
        (ArrayStore::Longs(xs), Value::Int(x)) if i < xs.len() => xs[i] = *x,
        (ArrayStore::Ints(xs), Value::Int(x)) if i < xs.len() => {
            let Ok(n) = i32::try_from(*x) else {
                return false;
            };
            xs[i] = n;
        }
        _ => return false,
    }
    clone_fast(out, c)
}

#[inline]
pub(crate) fn assoc_bang_fast<O: OutSlot>(
    out: &mut O,
    tval: &Value,
    key: &Value,
    val: &Value,
    keep_ret: bool,
) -> bool {
    let Some(t) = is_transient_vec(tval) else {
        return false;
    };
    let Some(idx) = index_i32(key) else {
        return false;
    };
    let ok = {
        let mut guard = t.lock();
        if let TransientKind::Vector(tv) = &mut *guard {
            match val {
                Value::Int(n) => tv.assoc_int_in_bounds(idx, *n),
                Value::Double(d) => tv.assoc_double_in_bounds(idx, *d),
                Value::Bool(b) => tv.assoc_bool_in_bounds(idx, *b),
                _ => false,
            }
        } else {
            false
        }
    };
    finish_bang(out, ok, tval, keep_ret)
}

/// A borrowed element for a read chain (#271): `(nth coll i)` /
/// `(get coll k)` as a pointer into `coll`'s own storage when the
/// element is stored as a `Value` (generic vector storage, a small
/// map's value), else null (the caller computes the read the general
/// way). `get` also reads small maps; `nth` vectors only.
#[inline]
pub(crate) fn read_ref(coll: &Value, key: &Value, get: bool) -> *const Value {
    let found = match coll {
        Value::Vector(v) => index_i32(key).and_then(|i| v.get_ref(i)),
        _ if get => small_lookup(coll, key).flatten(),
        _ => None,
    };
    found.map_or(std::ptr::null(), std::ptr::from_ref)
}

/// Owned `(assoc v i x)` on a uniquely held flat vector (#271 lean
/// owned path): updates `args[0]` in place and returns `true` (the
/// caller moves it to the result); `false` leaves `args` untouched for
/// the general owned `assoc` (see `Vector::assoc_unique`).
#[inline]
pub(crate) fn assoc_own3(args: &mut [Value; 3]) -> bool {
    let [coll, key, val] = args;
    match (coll, index_i32(key)) {
        (Value::Vector(v), Some(i)) => v.assoc_unique(i, val),
        _ => false,
    }
}

/// Owned `(conj v x)` on a uniquely held flat vector (#271), like
/// [`assoc_own3`] (see `Vector::conj_unique`).
#[inline(always)]
pub(crate) fn conj_own2(args: &mut [Value; 2]) -> bool {
    let [coll, x] = args;
    match coll {
        Value::Vector(v) => v.conj_unique(x),
        _ => false,
    }
}

#[inline]
fn scalar_val_ref(vr: ValueRef<'_>, allow_fp: bool) -> Option<(u8, i64)> {
    match vr {
        ValueRef::Int(n) => Some((0, n)),
        ValueRef::Double(d) if allow_fp => Some((3, d.to_bits() as i64)),
        ValueRef::Char(c) => Some((1, i64::from(u32::from(c)))),
        ValueRef::Ref(Value::Int(n)) => Some((0, *n)),
        ValueRef::Ref(Value::Char(c)) => Some((1, i64::from(u32::from(*c)))),
        ValueRef::Ref(Value::Bool(b)) => Some((2, i64::from(*b))),
        ValueRef::Ref(Value::Double(d)) if allow_fp => Some((3, d.to_bits() as i64)),
        ValueRef::Double(_) | ValueRef::Str(_) | ValueRef::Ref(_) => None,
    }
}

/// Probe `v` as an ASCII string, writing its byte pointer and byte length.
#[inline]
pub(crate) fn scalar_str_probe(
    v: &Value,
    ptr_out: &mut *const u8,
    len_out: &mut i64,
    str_ascii: Option<StrAsciiFn>,
) -> bool {
    let Value::Str(s) = v else {
        return false;
    };
    if !is_ascii_cached(v, s, str_ascii) {
        return false;
    }
    *ptr_out = s.as_ptr();
    *len_out = s.len() as i64;
    true
}

/// Unboxed `count` fast path writing `len_out`.
#[inline]
pub(crate) fn scalar_count(v: &Value, len_out: &mut i64, str_ascii: Option<StrAsciiFn>) -> bool {
    let Some(n) = coll_count(v, str_ascii).and_then(|n| i64::try_from(n).ok()) else {
        return false;
    };
    *len_out = n;
    true
}

#[cold]
#[inline(never)]
fn scalar_nth_subvec(
    e: &dyn clj_value::ExtensionValue,
    i: usize,
    allow_fp: bool,
) -> Option<(u8, i64)> {
    e.as_subvector_parts()
        .and_then(|(v, start, end)| subvec_val_ref(v, start, end, i))
        .and_then(|vr| scalar_val_ref(vr, allow_fp))
}

/// Unboxed `nth` fast path writing `(k_out, v_out)` (`0 = Int, 1 = Char, 2 = Bool`,
/// plus `3 = Double` when `allow_fp`).
#[inline]
pub(crate) fn scalar_nth(
    coll: &Value,
    idx: i64,
    k_out: &mut u8,
    v_out: &mut i64,
    str_ascii: Option<StrAsciiFn>,
    allow_fp: bool,
) -> bool {
    let Ok(i) = i32::try_from(idx).and_then(usize::try_from) else {
        return false;
    };
    let pair = match coll {
        Value::Vector(v) => v.get_val_ref(i).and_then(|vr| scalar_val_ref(vr, allow_fp)),
        Value::Str(s) => nth_str_fast(coll, s, i, str_ascii)
            .flatten()
            .map(|c| (1, i64::from(u32::from(c)))),
        Value::Transient(t) => scalar_nth_transient(t, i, allow_fp),
        Value::Extension(e) => scalar_nth_subvec(e.as_ref(), i, allow_fp),
        _ => None,
    };
    let Some((k, val)) = pair else {
        return false;
    };
    *k_out = k;
    *v_out = val;
    true
}

#[inline]
fn scalar_nth_transient(t: &clj_value::Transient, i: usize, allow_fp: bool) -> Option<(u8, i64)> {
    let guard = t.lock();
    let TransientKind::Vector(tv) = &*guard else {
        return None;
    };
    tv.get_val_ref(i)
        .and_then(|vr| scalar_val_ref(vr, allow_fp))
}

#[cold]
#[inline(never)]
fn ext_subvec_ref(e: &dyn clj_value::ExtensionValue, idx: usize) -> Option<ValueRef<'_>> {
    e.as_subvector_parts()
        .and_then(|(v, start, end)| subvec_val_ref(v, start, end, idx))
}

#[inline]
fn vec_or_subvec_ref(coll: &Value, idx: usize) -> Option<ValueRef<'_>> {
    match coll {
        Value::Vector(v) => v.get_val_ref(idx),
        Value::Extension(e) => ext_subvec_ref(e.as_ref(), idx),
        _ => None,
    }
}

/// Flat packed numeric row lookup for nested vectors. The general
/// [`scalar_nth2`] path also covers tries, subvectors and generic rows;
/// this avoids its `ValueRef` dispatch for the common flat matrix case.
#[inline]
fn scalar_flat_nth2(coll: &Value, row: usize, column: usize, allow_fp: bool) -> Option<(u8, i64)> {
    let Value::Vector(rows) = coll else {
        return None;
    };
    let values = match rows.get_val_ref(row) {
        Some(ValueRef::Ref(Value::Vector(values))) => values,
        _ => return None,
    };
    if let Some(value) = values.as_flat_ints().and_then(|values| values.get(column)) {
        return Some((0, *value));
    }
    if !allow_fp {
        return None;
    }
    let value = values.as_flat_doubles()?.get(column)?;
    Some((3, value.to_bits() as i64))
}

#[inline]
fn scalar_flat_nth2_pair(
    coll: &Value,
    row: usize,
    column1: usize,
    column2: usize,
    allow_fp: bool,
) -> Option<((u8, i64), (u8, i64))> {
    let Value::Vector(rows) = coll else {
        return None;
    };
    let values = match rows.get_val_ref(row) {
        Some(ValueRef::Ref(Value::Vector(values))) => values,
        _ => return None,
    };
    if let Some(values) = values.as_flat_ints() {
        let (Some(&first), Some(&second)) = (values.get(column1), values.get(column2)) else {
            return None;
        };
        return Some(((0, first), (0, second)));
    }
    if !allow_fp {
        return None;
    }
    let values = values.as_flat_doubles()?;
    let (Some(&first), Some(&second)) = (values.get(column1), values.get(column2)) else {
        return None;
    };
    Some(((3, first.to_bits() as i64), (3, second.to_bits() as i64)))
}

/// Unboxed two-level vector lookup at indexes shared by `nth` and `get-in`.
#[inline]
pub(crate) fn scalar_nth2(
    coll: &Value,
    idx: i64,
    item: i64,
    k_out: &mut u8,
    v_out: &mut i64,
    allow_fp: bool,
) -> bool {
    let Ok(i) = i32::try_from(idx).and_then(usize::try_from) else {
        return false;
    };
    let Ok(j) = i32::try_from(item).and_then(usize::try_from) else {
        return false;
    };
    if let Some((k, val)) = scalar_flat_nth2(coll, i, j, allow_fp) {
        *k_out = k;
        *v_out = val;
        return true;
    }
    let Some(ValueRef::Ref(inner)) = vec_or_subvec_ref(coll, i) else {
        return false;
    };
    let Some((k, val)) = vec_or_subvec_ref(inner, j).and_then(|vr| scalar_val_ref(vr, allow_fp))
    else {
        return false;
    };
    *k_out = k;
    *v_out = val;
    true
}

/// Run a scalar `reduce` of `acc + matrix[row][column1] *
/// matrix[row][column2]` over a range, when every accessed cell is a
/// packed double. A miss leaves `out` unchanged so the caller can retry
/// with the general scalar or boxed path.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn scalar_nth2_dot_reduce(
    coll: &Value,
    n: i64,
    start: i64,
    step: i64,
    column1: i64,
    column2: i64,
    init_bits: i64,
    out: &mut i64,
) -> bool {
    let (Ok(column1), Ok(column2)) = (
        i32::try_from(column1).and_then(usize::try_from),
        i32::try_from(column2).and_then(usize::try_from),
    ) else {
        return false;
    };
    if n < 0 {
        return false;
    }

    let init = f64::from_bits(init_bits as u64);
    if n == 0 {
        *out = init.to_bits() as i64;
        return true;
    }

    let Some(last_row) = n
        .checked_sub(1)
        .and_then(|last| last.checked_mul(step))
        .and_then(|offset| start.checked_add(offset))
    else {
        return false;
    };
    let (Ok(_start_row), Ok(_last_row)) = (
        i32::try_from(start).and_then(usize::try_from),
        i32::try_from(last_row).and_then(usize::try_from),
    ) else {
        return false;
    };

    let Value::Vector(rows) = coll else {
        return false;
    };
    let mut acc = init;
    let mut row = start;
    for i in 0..n {
        let row_index = row as usize;
        let pair = if column1 == column2 {
            scalar_flat_double_nth2(rows, row_index, column1).map(|a| (a, a))
        } else {
            scalar_flat_double_nth2_pair(rows, row_index, column1, column2)
        };
        let Some((a, b)) = pair else {
            return false;
        };
        acc += a * b;
        if i + 1 < n {
            // Both range endpoints were checked above, so every intermediate
            // row is representable and the step cannot overflow here.
            row += step;
        }
    }
    *out = acc.to_bits() as i64;
    true
}

/// Columns for [`scalar_nth2_dot3_reduce`], each a valid index.
fn dot3_columns(columns: &[i64; 6]) -> Option<[usize; 6]> {
    let mut cols = [0_usize; 6];
    for (dst, &column) in cols.iter_mut().zip(columns) {
        *dst = i32::try_from(column).and_then(usize::try_from).ok()?;
    }
    Some(cols)
}

/// Whether a row index is one the flat matrix paths accept.
fn dot3_index_fits(row: i64) -> bool {
    i32::try_from(row).and_then(usize::try_from).is_ok()
}

/// The flat `Double` cells of a vector row or a window into one.
fn row_doubles(value: &Value) -> Option<&[f64]> {
    flat_window(value, clj_value::Vector::as_flat_doubles)
}

/// Add one row's three products: `c0 * c1`, `c2 * c3` and `c4 * c5`.
fn dot3_add_row(cells: &[f64], cols: &[usize; 6], acc: &mut [f64; 3]) -> Option<()> {
    let (Some(&a1), Some(&a2), Some(&b1), Some(&b2), Some(&c1), Some(&c2)) = (
        cells.get(cols[0]),
        cells.get(cols[1]),
        cells.get(cols[2]),
        cells.get(cols[3]),
        cells.get(cols[4]),
        cells.get(cols[5]),
    ) else {
        return None;
    };
    acc[0] += a1 * a2;
    acc[1] += b1 * b2;
    acc[2] += c1 * c2;
    Some(())
}

/// The square case, where the six columns repeat two indexes `a_col` and
/// `b_col`: adds `a * a`, `b * b` and `a * b` for each row with two lookups.
fn dot3_add_square_rows(
    rows: &[Value],
    a_col: usize,
    b_col: usize,
    acc: &mut [f64; 3],
) -> Option<()> {
    for value in rows {
        let cells = row_doubles(value)?;
        let (a, b) = match (cells.get(a_col), cells.get(b_col)) {
            (Some(&a), Some(&b)) => (a, b),
            _ => return None,
        };
        acc[0] += a * a;
        acc[1] += b * b;
        acc[2] += a * b;
    }
    Some(())
}

/// Every row of a flat matrix, in order (the `start` 0, `step` 1 case).
fn dot3_add_adjacent_rows(rows: &[Value], cols: &[usize; 6], acc: &mut [f64; 3]) -> Option<()> {
    if cols[0] == cols[1] && cols[2] == cols[3] && cols[4] == cols[0] && cols[5] == cols[2] {
        return dot3_add_square_rows(rows, cols[0], cols[2], acc);
    }
    for value in rows {
        dot3_add_row(row_doubles(value)?, cols, acc)?;
    }
    Some(())
}

/// The `n` rows `start`, `start + step`, ... of a flat matrix.
fn dot3_add_strided_rows(
    rows: &[Value],
    start: i64,
    step: i64,
    n: i64,
    cols: &[usize; 6],
    acc: &mut [f64; 3],
) -> Option<()> {
    let mut row = start;
    for i in 0..n {
        dot3_add_row(row_doubles(rows.get(row as usize)?)?, cols, acc)?;
        if i + 1 < n {
            row += step;
        }
    }
    Some(())
}

/// Run three scalar dot reductions over the same flat matrix/range in one row
/// traversal. This is used only when AOT proves the reductions are adjacent
/// and pure; a miss leaves all outputs unchanged for sequential fallback.
#[inline]
pub(crate) fn scalar_nth2_dot3_reduce(
    coll: &Value,
    n: i64,
    start: i64,
    step: i64,
    columns: &[i64; 6],
    init_bits: &[i64; 3],
    out: &mut [i64; 3],
) -> bool {
    let Some(cols) = dot3_columns(columns) else {
        return false;
    };
    if n < 0 {
        return false;
    }

    let mut acc = init_bits.map(|bits| f64::from_bits(bits as u64));
    if n == 0 {
        *out = acc.map(|value| value.to_bits() as i64);
        return true;
    }

    let Some(last_row) = n
        .checked_sub(1)
        .and_then(|last| last.checked_mul(step))
        .and_then(|offset| start.checked_add(offset))
    else {
        return false;
    };
    if !dot3_index_fits(start) || !dot3_index_fits(last_row) {
        return false;
    }

    let Value::Vector(rows) = coll else {
        return false;
    };
    let Some(rows) = rows.as_flat_values() else {
        return false;
    };
    let swept = if start == 0 && step == 1 && usize::try_from(n).ok() == Some(rows.len()) {
        dot3_add_adjacent_rows(rows, &cols, &mut acc)
    } else {
        dot3_add_strided_rows(rows, start, step, n, &cols, &mut acc)
    };
    if swept.is_none() {
        return false;
    }
    *out = acc.map(|value| value.to_bits() as i64);
    true
}

#[inline(always)]
fn scalar_flat_double_nth2(rows: &clj_value::Vector, row: usize, column: usize) -> Option<f64> {
    row_doubles(rows.get_ref(row)?)?.get(column).copied()
}

#[inline(always)]
fn scalar_flat_double_nth2_pair(
    rows: &clj_value::Vector,
    row: usize,
    column1: usize,
    column2: usize,
) -> Option<(f64, f64)> {
    let doubles = row_doubles(rows.get_ref(row)?)?;
    Some((*doubles.get(column1)?, *doubles.get(column2)?))
}

/// Read two scalar columns from the same matrix row. Flat numeric rows
/// share one lookup; other supported layouts use ordered scalar reads.
/// On a miss, outputs remain unchanged for scalar-loop deopt.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn scalar_nth2_pair(
    coll: &Value,
    row: i64,
    column1: i64,
    column2: i64,
    k1_out: &mut u8,
    v1_out: &mut i64,
    k2_out: &mut u8,
    v2_out: &mut i64,
    allow_fp: bool,
) -> bool {
    let (Ok(row), Ok(column1), Ok(column2)) = (
        i32::try_from(row).and_then(usize::try_from),
        i32::try_from(column1).and_then(usize::try_from),
        i32::try_from(column2).and_then(usize::try_from),
    ) else {
        return false;
    };
    let (k1, v1, k2, v2) = if let Some(((k1, v1), (k2, v2))) =
        scalar_flat_nth2_pair(coll, row, column1, column2, allow_fp)
    {
        (k1, v1, k2, v2)
    } else {
        let (mut k1, mut v1, mut k2, mut v2) = (0, 0, 0, 0);
        if !scalar_nth2(coll, row as i64, column1 as i64, &mut k1, &mut v1, allow_fp)
            || !scalar_nth2(coll, row as i64, column2 as i64, &mut k2, &mut v2, allow_fp)
        {
            return false;
        }
        (k1, v1, k2, v2)
    };
    *k1_out = k1;
    *v1_out = v1;
    *k2_out = k2;
    *v2_out = v2;
    true
}

/// Unboxed effect-position `assoc!` on a transient integer vector.
#[inline]
pub(crate) fn scalar_assoc(tval: &Value, idx: i64, val: i64) -> bool {
    let Some(t) = is_transient_vec(tval) else {
        return false;
    };
    let Ok(i) = i32::try_from(idx).and_then(usize::try_from) else {
        return false;
    };
    let mut guard = t.lock();
    if let TransientKind::Vector(tv) = &mut *guard {
        tv.assoc_int_in_bounds(i, val)
    } else {
        false
    }
}

/// Unboxed effect-position `assoc!` on a transient `Double` vector.
#[inline]
pub(crate) fn scalar_assoc_d(tval: &Value, idx: i64, bits: i64) -> bool {
    let Some(t) = is_transient_vec(tval) else {
        return false;
    };
    let Ok(i) = i32::try_from(idx).and_then(usize::try_from) else {
        return false;
    };
    let mut guard = t.lock();
    if let TransientKind::Vector(tv) = &mut *guard {
        tv.assoc_double_in_bounds(i, f64::from_bits(bits as u64))
    } else {
        false
    }
}

/// Unboxed effect-position `conj!` on a transient integer vector.
#[inline]
pub(crate) fn scalar_conj(tval: &Value, val: i64) -> bool {
    let Some(t) = is_transient_vec(tval) else {
        return false;
    };
    let mut guard = t.lock();
    if let TransientKind::Vector(tv) = &mut *guard {
        tv.conj_int_no_grow(val)
    } else {
        false
    }
}

/// Unboxed effect-position `conj!` on a transient `Double` vector.
#[inline]
pub(crate) fn scalar_conj_d(tval: &Value, bits: i64) -> bool {
    let Some(t) = is_transient_vec(tval) else {
        return false;
    };
    let mut guard = t.lock();
    if let TransientKind::Vector(tv) = &mut *guard {
        tv.conj_double_no_grow(f64::from_bits(bits as u64))
    } else {
        false
    }
}

#[inline]
fn flat_window<'a, T>(
    v: &'a Value,
    as_flat: impl FnOnce(&'a clj_value::Vector) -> Option<&'a [T]>,
) -> Option<&'a [T]> {
    match v {
        Value::Vector(vec) => as_flat(vec),
        Value::Extension(e) => {
            let (vec, start, end) = e.as_subvector_parts()?;
            as_flat(vec)?.get(start..end)
        }
        _ => None,
    }
}

/// Probe `v` as a flat packed integer vector (or subvector), writing its element
/// pointer and length.
#[inline]
pub(crate) fn scalar_ivec_probe(v: &Value, ptr_out: &mut *const i64, len_out: &mut i64) -> bool {
    let Some(slice) = flat_window(v, clj_value::Vector::as_flat_ints) else {
        return false;
    };
    *ptr_out = slice.as_ptr();
    *len_out = slice.len() as i64;
    true
}

/// Probe `v` as a flat packed `f64` vector (or subvector), writing its element
/// pointer and length.
#[inline]
pub(crate) fn scalar_dvec_probe(v: &Value, ptr_out: &mut *const f64, len_out: &mut i64) -> bool {
    let Some(slice) = flat_window(v, clj_value::Vector::as_flat_doubles) else {
        return false;
    };
    *ptr_out = slice.as_ptr();
    *len_out = slice.len() as i64;
    true
}

/// Probe `v` as a flat generic [`Value`] vector (or subvector), writing its
/// element pointer and length.
#[inline]
pub(crate) fn scalar_gvec_probe(v: &Value, ptr_out: &mut *const Value, len_out: &mut i64) -> bool {
    let Some(slice) = flat_window(v, clj_value::Vector::as_flat_values) else {
        return false;
    };
    *ptr_out = slice.as_ptr();
    *len_out = slice.len() as i64;
    true
}

/// Whether `a` and `b` alias the same transient cell.
#[inline]
pub(crate) fn scalar_same_transient(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Transient(ta), Value::Transient(tb)) => ta.same_cell(tb),
        _ => false,
    }
}

/// Operate on a scalar-loop vector. Mode 0 locks an existing packed-`Int`
/// transient; mode 1 may convert a unique bounded persistent vector and returns
/// 2 when the result has no packed-`Int` pointer; mode 2 freezes an owned
/// transient back to a persistent vector (0 on success).
#[inline]
pub(crate) fn scalar_tvec_lock(
    v: &mut Value,
    ptr_out: &mut *mut i64,
    len_out: &mut i64,
    mode: i8,
    max_len: i64,
) -> i8 {
    if mode == 2 {
        return i8::from(!scalar_tvec_persist(v));
    }
    if mode == 1 {
        let Ok(max_len) = usize::try_from(max_len) else {
            return 0;
        };
        let Value::Vector(vec) = &*v else {
            return 0;
        };
        if !vec.is_unique() || vec.len() > max_len {
            return 0;
        }
        let Value::Vector(vec) = std::mem::replace(v, Value::Nil) else {
            unreachable!("checked owned vector")
        };
        let meta = vec.meta().cloned();
        *v = Value::Transient(clj_value::Transient::with_meta(
            TransientKind::Vector(clj_value::TransientVector::from_vector_owned(vec)),
            meta,
        ));
        let Some(t) = is_transient_vec(v) else {
            return 0;
        };
        return if let Some((ptr, len)) = t.lock_ints_ptr() {
            *ptr_out = ptr;
            *len_out = len as i64;
            1
        } else {
            2
        };
    }
    let Some(t) = is_transient_vec(v) else {
        return 0;
    };
    let Some((ptr, len)) = t.lock_ints_ptr() else {
        return 0;
    };
    *ptr_out = ptr;
    *len_out = len as i64;
    1
}

/// Freeze a vector transient produced by an owned scalar loop, preserving its
/// source metadata. Returns false for any other or invalid transient.
pub(crate) fn scalar_tvec_persist(v: &mut Value) -> bool {
    let Value::Transient(transient) = v else {
        return false;
    };
    let transient = transient.clone();
    let meta = transient.source_meta().cloned();
    let vector = {
        let mut guard = transient.lock();
        let TransientKind::Vector(vector) = &mut *guard else {
            return false;
        };
        let Ok(vector) = vector.persistent() else {
            return false;
        };
        vector
    };
    *v = Value::Vector(vector.with_meta(meta));
    true
}

/// Acquire a packed-`Double` transient vector lock for a scalar loop, writing its
/// mutable element pointer and length (`false` on any other value).
#[inline]
pub(crate) fn scalar_dtvec_lock(v: &Value, ptr_out: &mut *mut f64, len_out: &mut i64) -> bool {
    let Some(t) = is_transient_vec(v) else {
        return false;
    };
    let Some((ptr, len)) = t.lock_doubles_ptr() else {
        return false;
    };
    *ptr_out = ptr;
    *len_out = len as i64;
    true
}

/// Release a transient lock previously acquired via [`scalar_tvec_lock`] or
/// [`scalar_dtvec_lock`].
#[inline]
pub(crate) fn scalar_tvec_unlock(v: &Value) {
    if let Some(t) = is_transient_vec(v) {
        t.unlock_raw();
    }
}

/// Unboxed effect-position `pop!` on a transient scalar vector.
#[inline]
pub(crate) fn scalar_pop(tval: &Value) -> bool {
    let Some(t) = is_transient_vec(tval) else {
        return false;
    };
    let mut guard = t.lock();
    if let TransientKind::Vector(tv) = &mut *guard {
        tv.pop_scalar_opt()
    } else {
        false
    }
}

#[cfg(test)]
mod get_in2_tests {
    use super::get_in2_pair_flat;
    use clj_value::{Value, Vector};

    fn int(n: i64) -> Value {
        Value::Int(n)
    }

    /// Both reads of `(get-in m [row c1])` and `(get-in m [row c2])`, when the
    /// flat path takes them.
    fn read(m: &Value, row: &Value, col1: &Value, col2: &Value) -> Option<(Value, Value)> {
        let (mut first, mut second) = (None, None);
        if !get_in2_pair_flat(&mut first, &mut second, m, row, col1, col2) {
            return None;
        }
        Some((first?, second?))
    }

    #[test]
    fn reads_each_row_layout() {
        let flat_ints = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_ints(
            vec![3, 4],
        ))]));
        assert_eq!(
            read(&flat_ints, &int(0), &int(0), &int(1)),
            Some((int(3), int(4)))
        );
        let flat_doubles = Value::Vector(Vector::from_vec(vec![
            Value::Vector(Vector::from_doubles(vec![0.0, 1.0])),
            Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
        ]));
        assert_eq!(
            read(&flat_doubles, &int(1), &int(0), &int(1)),
            Some((Value::Double(1.0), Value::Double(2.0)))
        );
        // Generic storage with int, double and char cells, read in each order.
        let mixed = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_vec(
            vec![int(7), Value::Double(0.5), Value::Char('c')],
        ))]));
        assert_eq!(
            read(&mixed, &int(0), &int(0), &int(1)),
            Some((int(7), Value::Double(0.5)))
        );
        assert_eq!(
            read(&mixed, &int(0), &int(1), &int(2)),
            Some((Value::Double(0.5), Value::Char('c')))
        );
        assert_eq!(
            read(&mixed, &int(0), &int(2), &int(0)),
            Some((Value::Char('c'), int(7)))
        );
    }

    #[test]
    fn refuses_what_the_flat_path_cannot_read() {
        let flat_ints = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_ints(
            vec![3, 4],
        ))]));
        assert_eq!(
            read(&flat_ints, &Value::Double(0.0), &int(0), &int(1)),
            None
        );
        assert_eq!(read(&flat_ints, &int(-1), &int(0), &int(1)), None);
        assert_eq!(read(&flat_ints, &int(3), &int(0), &int(1)), None);
        assert_eq!(read(&flat_ints, &int(0), &int(0), &int(-1)), None);
        assert_eq!(read(&flat_ints, &int(0), &int(0), &int(5)), None);
        assert_eq!(read(&int(1), &int(0), &int(0), &int(1)), None);
        let flat_doubles = Value::Vector(Vector::from_vec(vec![Value::Vector(
            Vector::from_doubles(vec![0.0, 1.0]),
        )]));
        assert_eq!(read(&flat_doubles, &int(0), &int(0), &int(5)), None);
        let scalar_rows = Value::Vector(Vector::from_vec(vec![int(1), int(2)]));
        assert_eq!(read(&scalar_rows, &int(0), &int(0), &int(1)), None);
        let nil_row = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_vec(
            vec![int(1), Value::Nil],
        ))]));
        assert_eq!(read(&nil_row, &int(0), &int(0), &int(1)), None);
        let chars = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_vec(
            vec![Value::Char('a'), Value::Char('b')],
        ))]));
        assert_eq!(read(&chars, &int(0), &int(0), &int(1)), None);
        // A row past the flat run is a trie, which this read refuses.
        let mut long_ints = Vector::from_ints((0..1024).collect());
        long_ints = long_ints.push_back(int(1024));
        let long = Value::Vector(Vector::from_vec(vec![Value::Vector(long_ints)]));
        assert_eq!(read(&long, &int(0), &int(1000), &int(1024)), None);
    }
}
