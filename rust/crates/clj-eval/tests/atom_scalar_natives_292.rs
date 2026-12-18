// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! #292: atom-boxed scalars (integers outside -128..127, Double, Float,
//! non-ASCII chars) must behave as the bare value wherever a value is
//! read: value-based natives, static members, scalar receivers, `case`,
//! `format`, and collection or array indexes. Expectations are the
//! JVM's (Clojure 1.13.0-alpha11) unless a case says it pins our
//! plain-path behavior. Also the `.` special form and the `..`
//! expansion it backs, and the identity that boxing exists to keep.

use clj_eval::{Evaluator, boot};
use clj_value::{PrintOpts, pr_to_string};

/// The display text of the last form's value.
fn printed(eval: &mut Evaluator, src: &str) -> String {
    let vs = eval
        .eval_source(src)
        .unwrap_or_else(|e| panic!("{src}: {e}"));
    pr_to_string(vs.last().unwrap(), &PrintOpts::print())
}

/// Each `(form, pr-string)` pair: the form's value, read back with `pr-str`.
fn check(eval: &mut Evaluator, cases: &[(&str, &str)]) {
    for (form, expected) in cases {
        let got = printed(eval, &format!("(pr-str {form})"));
        assert_eq!(got, *expected, "form: {form}");
    }
}

#[test]
fn atom_boxed_integers_reach_numeric_natives() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(let [a (atom 1000)] (odd? @a))"#, "false"),
            (r#"(let [a (atom -129)] (odd? @a))"#, "true"),
            (r#"(let [a (atom 128)] (even? @a))"#, "true"),
            (r#"(let [a (atom 1000)] (+' @a))"#, "1000"),
            (r#"(let [a (atom 128)] (*' @a))"#, "128"),
            (r#"(let [a (atom 1000)] (unchecked-add-int @a 2))"#, "1002"),
            (r#"(let [a (atom 1000)] (unchecked-inc-int @a))"#, "1001"),
            (r#"(let [a (atom 128)] (unchecked-negate-int @a))"#, "-128"),
            (
                r#"(let [a (atom 2147483647)] (unchecked-inc-int @a))"#,
                "-2147483648",
            ),
        ],
    );
}

#[test]
fn atom_boxed_doubles_and_floats_reach_nan_and_infinity_predicates() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(let [a (atom 1.5)] (NaN? @a))"#, "false"),
            (r#"(let [a (atom ##NaN)] (NaN? @a))"#, "true"),
            (r#"(let [a (atom ##Inf)] (infinite? @a))"#, "true"),
            (r#"(let [a (atom (float 2.5))] (infinite? @a))"#, "false"),
            (r#"(let [a (atom (float ##NaN))] (NaN? @a))"#, "true"),
            (r#"(let [a (atom 1000)] (infinite? @a))"#, "false"),
            (r#"(let [a (atom 1000)] (NaN? @a))"#, "false"),
            (r#"(let [a (atom ##NaN)] (Double/isNaN @a))"#, "true"),
            (
                r#"(let [a (atom 1000)] (Math/sqrt @a))"#,
                "31.622776601683793",
            ),
        ],
    );
}

#[test]
fn atom_boxed_indexes_reach_collections_strings_and_arrays() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (
                r#"(let [a (atom 1000)] (first (nthrest (range 2000) @a)))"#,
                "1000",
            ),
            (
                r#"(let [a (atom 1000)] (get (vec (range 2000)) @a))"#,
                "1000",
            ),
            (
                r#"(let [s (apply str (repeat 1001 "a")) a (atom 1000)] (count (.substring s @a)))"#,
                "1",
            ),
            (
                r#"(let [s (apply str (repeat 1001 "a")) a (atom 1000)] (.charAt s @a))"#,
                r"\a",
            ),
            (
                r#"(let [arr (int-array 2000) a (atom 1000)] (aset arr 1000 7) (aget arr @a))"#,
                "7",
            ),
        ],
    );
}

#[test]
fn atom_boxed_values_reach_static_members() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (
                r#"(let [a (atom 128)] (Integer/toBinaryString @a))"#,
                r#""10000000""#,
            ),
            (r#"(let [a (atom \é)] (Character/isLetter @a))"#, "true"),
            (r#"(let [a (atom 1000)] (= 1000 (Math/abs @a)))"#, "true"),
            // Pins the plain path: the boxed MIN_VALUE abs matches the bare one.
            (
                r#"(let [a (atom Long/MIN_VALUE)] (= (Math/abs Long/MIN_VALUE) (Math/abs @a)))"#,
                "true",
            ),
            (r#"(let [a (atom 1000)] (Long/valueOf @a))"#, "1000"),
            (
                r#"(let [a (atom 1000)] (class (Long/valueOf @a)))"#,
                "java.lang.Long",
            ),
        ],
    );
}

#[test]
fn atom_boxed_values_dispatch_case() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(let [a (atom 1000)] (case @a 1000 :hit :miss))"#, ":hit"),
            (
                r#"(let [a (atom 1000)] (case @a 127 :c1 -128 :c2 1000 :hit :miss))"#,
                ":hit",
            ),
            (r#"(let [a (atom 1000)] (case @a 999 :x :miss))"#, ":miss"),
            (r#"(let [a (atom \é)] (case @a \é :c :miss))"#, ":c"),
            (r#"(let [a (atom 1.5)] (case @a 1.5 :d :miss))"#, ":d"),
        ],
    );
}

#[test]
fn atom_boxed_values_format() {
    let mut eval = boot();
    // `%.2f` pins the `.` decimal point; the JVM oracle follows the host locale.
    check(
        &mut eval,
        &[
            (r#"(let [a (atom 1000)] (format "%d" @a))"#, r#""1000""#),
            (r#"(let [a (atom 1.5)] (format "%.2f" @a))"#, r#""1.50""#),
            (r#"(let [a (atom \é)] (format "%c" @a))"#, r#""é""#),
        ],
    );
}

#[test]
fn long_value_of_overloads() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(Long/valueOf "77")"#, "77"),
            (r#"(Long/valueOf "ff" 16)"#, "255"),
            (r#"(Long/valueOf 3)"#, "3"),
            (r#"(class (Long/valueOf 3))"#, "java.lang.Long"),
        ],
    );
    // No `valueOf(double)`: the reflector's miss, with the JVM's text.
    let miss = printed(
        &mut eval,
        r#"(try (Long/valueOf 3.0) (catch Throwable t (str (.getName (class t)) ": " (ex-message t))))"#,
    );
    assert_eq!(
        miss,
        "java.lang.IllegalArgumentException: No matching method valueOf found taking 1 args"
    );
}

#[test]
fn dot_special_form_evaluates_members() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(. "abc" length)"#, "3"),
            (r#"(. "abc" (substring 1))"#, r#""bc""#),
            (r#"(. Math abs -5)"#, "5"),
            (r#"(. java.lang.Math abs -7)"#, "7"),
            (r#"(. Integer MAX_VALUE)"#, "2147483647"),
            (r#"(. Long valueOf "77")"#, "77"),
            (r#"(let [s "abc"] (. s length))"#, "3"),
            // A local shadows the class of the same name.
            (r#"(let [Math "shadow"] (. Math length))"#, "6"),
        ],
    );
}

#[test]
fn dotdot_expands_to_the_jvm_nested_dot_shape() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(macroexpand '(.. a b c))"#, "(. (. a b) c)"),
            (r#"(macroexpand '(.. a (b 1 2) c))"#, "(. (. a (b 1 2)) c)"),
            (r#"(macroexpand '(.. a b))"#, "(. a b)"),
            (r#"(macroexpand '(. a b))"#, "(. a b)"),
            (r#"(macroexpand '(. a (b 1 2)))"#, "(. a (b 1 2))"),
            (r#"(.. "abc" (substring 1) toUpperCase)"#, r#""BC""#),
            (r#"(.. Math (abs -5))"#, "5"),
            (r#"(.. System (getProperty "no.such.prop"))"#, "nil"),
        ],
    );
}

#[test]
fn dot_rejects_a_malformed_member() {
    let mut eval = boot();
    for form in [r#"(. "abc")"#, r#"(. "abc" 1)"#, r#"(. "abc" (1 2))"#] {
        match eval.eval_source(form) {
            Ok(_) => panic!("{form} must not compile"),
            Err(e) => assert!(
                e.to_string()
                    .contains("Malformed member expression, expecting (. target member ...)"),
                "{form}: {e}"
            ),
        }
    }
}

#[test]
fn dot_resolves_a_namespaced_value_target_and_checks_static_arity() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(do (def dot-v "xy") (. user/dot-v length))"#, "2"),
            // One argument is `Math/abs`'s arity; two fall to the class object,
            // which has no `abs` member.
            (
                r#"(try (. Math abs 1 2) (catch Throwable t (ex-message t)))"#,
                r#""No matching method abs found taking 2 args for class java.lang.Class""#,
            ),
        ],
    );
}

#[test]
fn boxed_scalars_keep_map_keys_by_value_and_identity_by_box() {
    let mut eval = boot();
    check(
        &mut eval,
        &[
            (r#"(let [a (atom 1000)] (get {1000 :x} @a))"#, ":x"),
            (r#"(let [a (atom 1000)] (contains? #{1000} @a))"#, "true"),
            (r#"(let [a (atom 1000)] (= #{@a} #{1000}))"#, "true"),
            // The box carries identity (#289): a value read twice is one object.
            (r#"(let [a (atom 1000)] (identical? @a @a))"#, "true"),
            (
                r#"(let [a (atom 1000) v @a] (compare-and-set! a v 2000))"#,
                "true",
            ),
        ],
    );
}
