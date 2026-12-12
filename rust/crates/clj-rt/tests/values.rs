// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Value-box helpers, called through the real FFI boundary (no
//! LLVM): every pin renders through `print` (the specified
//! observable — never derived `Debug` on collections).

mod support;

use clj_value::{Value, Vector};
use cljrt::nabi;
use cljrt::{
    rt_argv, rt_bool, rt_clone, rt_double, rt_drop, rt_int, rt_is_truthy, rt_keyword, rt_nil,
    rt_str, rt_vec_new, rt_vec_push,
};
use support::{inbox, render};

#[test]
fn deque_member_probe_preserves_the_fallback_result_slot() {
    use clj_eval::native_abi::deque_member_id;

    let mut eval = clj_eval::boot();
    let mut values = eval.eval_source("(java.util.ArrayDeque.)").unwrap();
    let deque = values.pop().unwrap();
    let add = deque_member_id("addLast", 1).unwrap();
    let pop = deque_member_id("pollFirst", 0).unwrap();
    let mut out = Value::Bool(false);

    assert_eq!(nabi::rt_n_try_deque(&mut out, add, &deque, &Value::Nil), 0);
    assert_eq!(
        nabi::rt_n_try_deque(&mut out, pop, &Value::Nil, &Value::Nil),
        0
    );
    assert_eq!(
        nabi::rt_n_try_deque(&mut out, u8::MAX, &deque, &Value::Nil),
        0
    );
    assert_eq!(out, Value::Bool(false));
    assert_eq!(
        nabi::rt_n_try_deque(&mut out, add, &deque, &Value::Int(7)),
        1
    );
    assert_eq!(out, Value::Bool(true));
    assert_eq!(nabi::rt_n_try_deque(&mut out, pop, &deque, &Value::Nil), 1);
    assert_eq!(out, Value::Int(7));
}

#[test]
fn cached_sort_by_is_mapped_for_the_native_jit_277() {
    assert!(
        nabi::native_symbols()
            .iter()
            .any(|(name, _)| *name == "rt_n_cached_sort_by")
    );
}

#[test]
fn reversed_scale_add_preserves_order_and_accepts_only_packed_doubles() {
    let coefficients = Value::Vector(clj_value::Vector::from_flat_doubles(vec![1.0, 2.0, 3.0]));
    let integers = Value::Vector(clj_value::Vector::from_ints(vec![1, 2, 3]));
    let mut out = Value::Nil;
    assert_eq!(
        nabi::rt_n_reverse_scale_add(&mut out, 0.0, &Value::Nil, &coefficients),
        0
    );
    assert_eq!(
        nabi::rt_n_reverse_scale_add(&mut out, 0.0, &Value::Int(2), &Value::Nil),
        0
    );
    assert_eq!(
        nabi::rt_n_reverse_scale_add(&mut out, 0.0, &Value::Int(2), &integers),
        0
    );
    assert_eq!(out, Value::Nil);
    assert_eq!(
        nabi::rt_n_reverse_scale_add(&mut out, 0.0, &Value::Int(2), &coefficients),
        1
    );
    assert_eq!(out, Value::Double(17.0));
    assert_eq!(
        nabi::rt_n_reverse_scale_add(&mut out, 0.0, &Value::Double(-2.0), &coefficients),
        1
    );
    assert_eq!(out, Value::Double(9.0));
}

#[test]
fn scalar_boxes_render() {
    assert_eq!(render(rt_nil()), "nil");
    assert_eq!(render(rt_bool(0)), "false");
    assert_eq!(render(rt_bool(1)), "true");
    assert_eq!(render(rt_bool(7)), "true");
    assert_eq!(render(rt_int(0)), "0");
    assert_eq!(render(rt_int(i64::MIN)), "-9223372036854775808");
    assert_eq!(render(rt_int(i64::MAX)), "9223372036854775807");
    assert_eq!(render(rt_double(1.5)), "1.5");
    assert_eq!(render(rt_double(f64::NAN)), "##NaN");
}

#[test]
fn string_boxes_decode_bytes() {
    let hello = "héllo";
    assert_eq!(
        render(unsafe { rt_str(hello.as_ptr(), hello.len()) }),
        "héllo"
    );
    assert_eq!(render(unsafe { rt_str("".as_ptr(), 0) }), "");
    let bad = b"a\xffb";
    assert_eq!(render(unsafe { rt_str(bad.as_ptr(), bad.len()) }), "a�b");
}

#[test]
fn keyword_boxes_decode_parts() {
    // T73 item 8: plain, namespaced, and non-ASCII keywords; any
    // nonzero flag reads the ns slice, zero ignores it.
    let miss = "miss";
    let empty = "";
    assert_eq!(
        render(unsafe { rt_keyword(miss.as_ptr(), miss.len(), empty.as_ptr(), 0, 0) }),
        ":miss"
    );
    let ns = "user";
    let id = "id";
    assert_eq!(
        render(unsafe { rt_keyword(id.as_ptr(), id.len(), ns.as_ptr(), ns.len(), 7) }),
        ":user/id"
    );
    let uni = "λ";
    assert_eq!(
        render(unsafe { rt_keyword(uni.as_ptr(), uni.len(), empty.as_ptr(), 0, 0) }),
        ":λ"
    );
}

#[test]
fn vectors_build_in_order() {
    let vec = rt_vec_new();
    assert_eq!(render(unsafe { rt_clone(vec) }), "[]");
    let vec = unsafe { rt_vec_push(vec, inbox(Value::Int(1))) };
    let vec = unsafe { rt_vec_push(vec, inbox(Value::Str("s".into()))) };
    assert_eq!(render(vec), "[1 s]");
}

#[test]
fn argv_skips_program_name_and_nils_when_empty() {
    use std::ffi::CString;
    let prog = CString::new("prog").unwrap();
    // `argv[0]`-only (and the degenerate `argc = 0`) is nil.
    let argv = [prog.as_ptr()];
    assert_eq!(render(unsafe { rt_argv(argv.as_ptr(), 1) }), "nil");
    let empty: [*const std::ffi::c_char; 0] = [];
    assert_eq!(render(unsafe { rt_argv(empty.as_ptr(), 0) }), "nil");
    // Args arrive as a list of strings (the JVM shape, T1192
    // FX1 fx1-argv probe); bytes decode lossy.
    let a = CString::new("a").unwrap();
    let b = CString::new("b").unwrap();
    let argv = [prog.as_ptr(), a.as_ptr(), b.as_ptr()];
    assert_eq!(render(unsafe { rt_argv(argv.as_ptr(), 3) }), "(a b)");
    let bad = CString::new(b"a\xffb".to_vec()).unwrap();
    let argv = [prog.as_ptr(), bad.as_ptr()];
    assert_eq!(render(unsafe { rt_argv(argv.as_ptr(), 2) }), "(a�b)");
    // Null argv entries become nil instead of hitting UB in CStr::from_ptr.
    let argv = [prog.as_ptr(), std::ptr::null(), a.as_ptr()];
    assert_eq!(render(unsafe { rt_argv(argv.as_ptr(), 3) }), "(nil a)");
}

#[test]
fn vec_push_onto_non_vector_degrades_to_fresh() {
    let not_vec = inbox(Value::Int(9));
    let vec = unsafe { rt_vec_push(not_vec, inbox(Value::Int(1))) };
    assert_eq!(render(vec), "[1]");
}

#[test]
fn truthiness_consumes() {
    let cases = [
        (Value::Nil, 0),
        (Value::Bool(false), 0),
        (Value::Bool(true), 1),
        (Value::Int(0), 1),
        (Value::Str("".into()), 1),
    ];
    for (value, want) in cases {
        assert_eq!(unsafe { rt_is_truthy(inbox(value)) }, want);
    }
}

#[test]
fn clone_borrows_and_drop_frees() {
    let original = inbox(Value::Str("v".into()));
    let copy = unsafe { rt_clone(original) };
    assert_eq!(render(copy), "v");
    assert_eq!(render(original), "v");
    unsafe { rt_drop(inbox(Value::Int(1))) };
}

#[test]
fn nabi_assoc_conj_fallbacks() {
    let mut x = Value::Int(1);
    assert_eq!(
        cljrt::nabi::rt_n_assoc_conj(&Value::Nil, &Value::Nil, &Value::Int(0), &mut x, 0),
        0
    );
    assert_eq!(
        cljrt::nabi::rt_n_assoc_conj(&Value::Nil, &Value::Nil, &Value::Int(0), &mut x, 1),
        0
    );
    assert_eq!(
        cljrt::nabi::rt_n_conj_bang_fx(&Value::Nil, &Value::Int(1)),
        0
    );
    let ascii = Value::Str("a".repeat(200).into());
    let non_ascii = Value::Str("é".repeat(200).into());
    assert_eq!(cljrt::nabi::rt_n_str_ascii(&ascii), 1);
    assert_eq!(cljrt::nabi::rt_n_str_ascii(&ascii), 1);
    assert_eq!(cljrt::nabi::rt_n_str_ascii(&non_ascii), 0);
    assert_eq!(cljrt::nabi::rt_n_str_ascii(&Value::Nil), 0);
    assert!(
        cljrt::nabi::native_symbols()
            .iter()
            .any(|(name, _)| *name == "rt_n_str_ascii")
    );
    // A fused loop's long-bounds range plan (#271 Slice 5l): hit, empty,
    // and the repeat/overflow shapes that stay general.
    let mut plan = [0i64; 3];
    assert_eq!(cljrt::nabi::rt_n_range_plan(1, 5, 0, 0, &mut plan), 2);
    assert_eq!(plan, [5, 0, 1]);
    assert_eq!(cljrt::nabi::rt_n_range_plan(3, 9, 3, -2, &mut plan), 2);
    assert_eq!(plan, [3, 9, -2]);
    assert_eq!(cljrt::nabi::rt_n_range_plan(2, 5, 0, 0, &mut plan), 2);
    assert_eq!(plan[0], 0);
    assert_eq!(cljrt::nabi::rt_n_range_plan(3, 4, 5, 0, &mut plan), 0);
    assert_eq!(
        cljrt::nabi::rt_n_range_plan(2, 0, i64::MAX, 0, &mut plan),
        0
    );
    assert!(
        cljrt::nabi::native_symbols()
            .iter()
            .any(|(name, _)| *name == "rt_n_range_plan")
    );
    let mut cell_out = Value::Int(99);
    cljrt::nabi::rt_n_cell_set(&Value::Nil, &Value::Int(1));
    cljrt::nabi::rt_n_cell_get(&mut cell_out, &Value::Nil);
    assert_eq!(cell_out, Value::Int(99));
}

#[test]
fn nabi_owned_assoc_in2_uses_the_specialized_path() {
    let mut out = Value::Nil;
    let mut args = [
        Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
            vec![1.0, 2.0],
        ))])),
        Value::Int(0),
        Value::Int(1),
        Value::Double(9.0),
    ];
    let op = clj_eval::native_abi::own_op("assoc-in2", 4).expect("assoc-in2 owned op");
    assert_eq!(nabi::rt_n_assoc_in2_own4(&mut out, op, 0, &mut args), 0);
    assert_eq!(
        out,
        Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
            vec![1.0, 9.0]
        ))]))
    );
    assert!(matches!(args[0], Value::Nil));
    assert_eq!(args[3], Value::Double(9.0));
    assert!(
        nabi::native_symbols()
            .iter()
            .any(|(name, _)| *name == "rt_n_assoc_in2_own4")
    );
}

#[test]
fn nabi_owned_assoc_in2_pair_uses_the_specialized_path() {
    let candidate = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
        vec![1.0, 2.0, 3.0],
    ))]));
    assert_eq!(nabi::rt_n_assoc_in2_pair_eligible(&candidate, 0, 0, 2), 1);
    assert_eq!(nabi::rt_n_assoc_in2_pair_eligible(&candidate, 0, 0, 3), 0);
    assert_eq!(nabi::rt_n_assoc_in2_pair_eligible(&candidate, -1, 0, 2), 0);
    assert_eq!(
        nabi::rt_n_assoc_in2_pair_eligible(&candidate, i64::MAX, 0, 2),
        0
    );
    let shared = candidate.clone();
    assert_eq!(nabi::rt_n_assoc_in2_pair_eligible(&candidate, 0, 0, 2), 0);
    drop(shared);

    let mut out = Value::Nil;
    let mut args = [
        Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
            vec![1.0, 2.0, 3.0],
        ))])),
        Value::Int(0),
        Value::Int(0),
        Value::Double(8.0),
        Value::Int(2),
        Value::Double(9.0),
    ];
    assert_eq!(nabi::rt_n_assoc_in2_pair_own6(&mut out, 0, &mut args), 0);
    assert_eq!(
        out,
        Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
            vec![8.0, 2.0, 9.0]
        ))]))
    );
    assert_eq!(args[0], Value::Nil);
    assert_eq!((args[3].clone(), args[5].clone()), (Value::Nil, Value::Nil));
    assert!(
        nabi::native_symbols()
            .iter()
            .any(|(name, _)| *name == "rt_n_assoc_in2_pair_own6")
    );
    assert!(
        nabi::native_symbols()
            .iter()
            .any(|(name, _)| *name == "rt_n_assoc_in2_pair_eligible")
    );
}

#[test]
fn nabi_assoc_in2_pair_doubles_updates_only_flat_double_rows() {
    let mut out = Value::Nil;
    let mut coll = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
        vec![1.0, 2.0, 3.0],
    ))]));
    assert_eq!(
        nabi::rt_n_assoc_in2_pair_doubles(&mut out, &mut coll, 0, 0, 8.0, 2, 9.0),
        1
    );
    assert_eq!(
        out,
        Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
            vec![8.0, 2.0, 9.0]
        ))]))
    );
    assert_eq!(coll, Value::Nil);

    let mut coll = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_vec(
        vec![Value::Int(1), Value::Int(2), Value::Int(3)],
    ))]));
    let before = coll.clone();
    let mut out = Value::Int(77);
    assert_eq!(
        nabi::rt_n_assoc_in2_pair_doubles(&mut out, &mut coll, 0, 0, 8.0, 2, 9.0),
        0
    );
    assert_eq!(coll, before);
    assert_eq!(out, Value::Int(77));

    let mut coll = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
        vec![1.0, 2.0, 3.0],
    ))]));
    let before = coll.clone();
    assert_eq!(
        nabi::rt_n_assoc_in2_pair_doubles(&mut out, &mut coll, -1, 0, 8.0, 2, 9.0),
        0
    );
    assert_eq!(coll, before);
    assert_eq!(
        nabi::rt_n_assoc_in2_pair_doubles(&mut out, &mut coll, 0, 0, 8.0, 99, 9.0),
        0
    );
    assert_eq!(coll, before);
    assert_eq!(out, Value::Int(77));

    let mut coll = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
        vec![1.0, 2.0, 3.0],
    ))]));
    let before = coll.clone();
    assert_eq!(
        nabi::rt_n_assoc_in2_pair_doubles(&mut out, &mut coll, 0, 0, 8.0, 2, 9.0),
        0
    );
    assert_eq!(coll, before);
    assert_eq!(out, Value::Int(77));
    assert!(
        nabi::native_symbols()
            .iter()
            .any(|(name, _)| *name == "rt_n_assoc_in2_pair_doubles")
    );
}

#[test]
fn lite_kernel_capability_shims_register() {
    // These shims are linked through the rlib, not the libtest build.
    nabi::rt_n_cap_kernel_conjdisj();
    nabi::rt_n_cap_kernel_vconcat();
    nabi::rt_n_cap_kernel_mapvstr();
    nabi::rt_n_cap_kernel_somekv();
    nabi::rt_n_cap_kernel_kd();
    nabi::rt_n_cap_kernel_redgw();
}

#[test]
fn parse_and_math_shims_cover_hits_and_misses() {
    // `nabi` compiles only outside the lib's own test build, so its
    // shims are pinned here, through the linked rlib.
    let mut out = Value::Nil;
    let s42 = Value::Str("42".into());
    let big = Value::Str("5000000000".into());
    let bad = Value::Str("nope".into());
    let dbl = Value::Str("1.5".into());

    assert_eq!(nabi::rt_n_parse_long(&mut out, &s42), 1);
    assert_eq!(out, Value::Int(42));
    assert_eq!(nabi::rt_n_parse_long(&mut out, &bad), 0);
    assert_eq!(nabi::rt_n_parse_long(&mut out, &Value::Nil), 0);

    assert_eq!(nabi::rt_n_parse_int(&mut out, &s42), 1);
    assert_eq!(out, Value::Int(42));
    assert_eq!(nabi::rt_n_parse_int(&mut out, &big), 0);
    assert_eq!(nabi::rt_n_parse_int(&mut out, &Value::Nil), 0);

    assert_eq!(nabi::rt_n_parse_double(&mut out, &dbl), 1);
    assert_eq!(out, Value::Double(1.5));
    assert_eq!(nabi::rt_n_parse_double(&mut out, &bad), 0);
    assert_eq!(nabi::rt_n_parse_double(&mut out, &Value::Nil), 0);

    assert!((nabi::rt_n_math_exp(0.0) - 1.0).abs() < 1e-12);
    assert!((nabi::rt_n_math_log(1.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_log10(10.0) - 1.0).abs() < 1e-12);
    assert_eq!(nabi::rt_n_math_ceil(1.2), 2.0);
    assert_eq!(nabi::rt_n_math_floor(1.8), 1.0);
    assert!((nabi::rt_n_math_sin(0.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_cos(0.0) - 1.0).abs() < 1e-12);
    assert!((nabi::rt_n_math_tan(0.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_asin(0.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_acos(1.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_atan(0.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_sinh(0.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_cosh(0.0) - 1.0).abs() < 1e-12);
    assert!((nabi::rt_n_math_tanh(0.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_cbrt(8.0) - 2.0).abs() < 1e-12);
    assert!((nabi::rt_n_math_pow(2.0, 3.0) - 8.0).abs() < 1e-12);
    assert!((nabi::rt_n_math_atan2(0.0, 1.0)).abs() < 1e-12);
    assert!((nabi::rt_n_math_hypot(3.0, 4.0) - 5.0).abs() < 1e-12);
}
