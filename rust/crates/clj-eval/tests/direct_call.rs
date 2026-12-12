// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! #226 direct-threaded native calls: analysis snapshots
//! `Global`-headed native calls (skipping the callee clone, the
//! downcasts, and the `Arc` bumps), with inline integer ops for
//! the genuine arith/compare natives. Pins results, error
//! parity, and invalidation: redefs, `binding`, `with-redefs`,
//! `alter-var-root`, and `ns-unmap` all take the slow road with
//! behavior identical to the ordinary `Invoke` road.

use clj_eval::{Evaluator, Expr, SourceError, boot};
use clj_value::{PrintOpts, Value, pr_to_string};

fn pr(v: &Value) -> String {
    pr_to_string(v, &PrintOpts::pr())
}

fn run_last(eval: &mut Evaluator, src: &str) -> String {
    let vs = eval.eval_source(src).unwrap();
    let v = vs.last().unwrap();
    let r = eval.realize_deep(v).unwrap();
    pr(&r)
}

fn uncaught(eval: &mut Evaluator, src: &str) -> String {
    match eval.eval_source(src) {
        Err(SourceError::Uncaught(t)) => format!(
            "{} | {}",
            t.class.jvm_name(),
            t.message.as_deref().unwrap_or("")
        ),
        Err(other) => panic!("expected an uncaught throw, got {other}"),
        Ok(vs) => panic!("expected an uncaught throw for {src}, got {vs:?}"),
    }
}

fn analyze_one(eval: &mut Evaluator, src: &str) -> Expr {
    let forms = eval.read_forms(src, &mut clj_reader::NoHooks).unwrap();
    assert_eq!(forms.len(), 1, "{src}");
    eval.analyze(&forms[0]).unwrap()
}

#[test]
fn fast_arith_int_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(- 5 3)"), "2");
    assert_eq!(run_last(&mut eval, "(* 4 -3)"), "-12");
    assert_eq!(run_last(&mut eval, "(+ -5 -7)"), "-12");
    assert_eq!(run_last(&mut eval, "(- 0 0)"), "0");
    assert_eq!(run_last(&mut eval, "(< 1 2)"), "true");
    assert_eq!(run_last(&mut eval, "(< 2 2)"), "false");
    assert_eq!(run_last(&mut eval, "(<= 2 2)"), "true");
    assert_eq!(run_last(&mut eval, "(> 3 2)"), "true");
    assert_eq!(run_last(&mut eval, "(> 2 2)"), "false");
    assert_eq!(run_last(&mut eval, "(>= 1 2)"), "false");
    assert_eq!(run_last(&mut eval, "(>= 2 2)"), "true");
    assert_eq!(run_last(&mut eval, "(inc 1)"), "2");
    assert_eq!(run_last(&mut eval, "(inc -1)"), "0");
    assert_eq!(run_last(&mut eval, "(dec 1)"), "0");
    assert_eq!(run_last(&mut eval, "(dec 0)"), "-1");
    // The loop core stays on the fast road across iterations.
    assert_eq!(
        run_last(
            &mut eval,
            "(loop [i 0 s 0] (if (< i 100) (recur (inc i) (+ s i)) s))"
        ),
        "4950"
    );
}

#[test]
fn fast_arith_overflow_falls_back() {
    let mut eval = boot();
    let overflow = "java.lang.ArithmeticException | long overflow";
    // Each op primes validated first (two steady calls), so the
    // overflow lands on the fast road and delegates to the native.
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(uncaught(&mut eval, "(+ 9223372036854775807 1)"), overflow);
    assert_eq!(run_last(&mut eval, "(- 5 3)"), "2");
    assert_eq!(run_last(&mut eval, "(- 5 3)"), "2");
    assert_eq!(uncaught(&mut eval, "(- -9223372036854775808 1)"), overflow);
    assert_eq!(run_last(&mut eval, "(* 2 3)"), "6");
    assert_eq!(run_last(&mut eval, "(* 2 3)"), "6");
    assert_eq!(uncaught(&mut eval, "(* 9223372036854775807 2)"), overflow);
    assert_eq!(run_last(&mut eval, "(inc 0)"), "1");
    assert_eq!(run_last(&mut eval, "(inc 0)"), "1");
    assert_eq!(uncaught(&mut eval, "(inc 9223372036854775807)"), overflow);
    assert_eq!(run_last(&mut eval, "(dec 0)"), "-1");
    assert_eq!(run_last(&mut eval, "(dec 0)"), "-1");
    assert_eq!(uncaught(&mut eval, "(dec -9223372036854775808)"), overflow);
}

#[test]
fn fast_arith_tower_and_arity_fall_back() {
    let mut eval = boot();
    // `+` primes validated first; the tower and arities then
    // fall back off the fast road.
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(+ 1.5 2)"), "3.5");
    assert_eq!(run_last(&mut eval, "(+ 1 2 3)"), "6");
    assert_eq!(run_last(&mut eval, "(+ 1)"), "1");
    assert_eq!(run_last(&mut eval, "(< 1 2)"), "true");
    assert_eq!(run_last(&mut eval, "(< 1 2)"), "true");
    assert_eq!(run_last(&mut eval, "(< \"s\")"), "true");
    assert_eq!(run_last(&mut eval, "(< 1 2 3)"), "true");
    assert_eq!(run_last(&mut eval, "(inc 0)"), "1");
    assert_eq!(run_last(&mut eval, "(inc 0)"), "1");
    assert_eq!(run_last(&mut eval, "(inc 1.5)"), "2.5");
    assert_eq!(
        uncaught(&mut eval, "(+ \"a\" 1)"),
        "java.lang.ClassCastException | class java.lang.String cannot be cast to class java.lang.Number (java.lang.String and java.lang.Number are in module java.base of loader 'bootstrap')"
    );
    assert_eq!(
        uncaught(&mut eval, "(inc 1 2)"),
        "clojure.lang.ArityException | Wrong number of args (2) passed to: clojure.core/inc"
    );
    assert_eq!(run_last(&mut eval, "(dec 0)"), "-1");
    assert_eq!(run_last(&mut eval, "(dec 0)"), "-1");
    assert_eq!(
        uncaught(&mut eval, "(dec 1 2 3)"),
        "clojure.lang.ArityException | Wrong number of args (3) passed to: clojure.core/dec"
    );
}

#[test]
fn direct_general_and_owned() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(str :a \"b\" 1)"), "\":ab1\"");
    assert_eq!(run_last(&mut eval, "(str)"), "\"\"");
    assert_eq!(run_last(&mut eval, "(conj)"), "[]");
    assert_eq!(run_last(&mut eval, "(conj [1] 2)"), "[1 2]");
    assert_eq!(run_last(&mut eval, "(nth [1 2] 1)"), "2");
    // Owned-args loopers run their snapshot entry on the fast road.
    assert_eq!(run_last(&mut eval, "(reduce + 0 [1 2 3])"), "6");
    assert_eq!(run_last(&mut eval, "(mapv inc [1 2])"), "[2 3]");
}

#[test]
fn direct_general_native_errors() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(nth [] 5)"),
        "java.lang.IndexOutOfBoundsException | "
    );
    assert_eq!(
        uncaught(&mut eval, "(inc)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/inc"
    );
    assert_eq!(
        uncaught(&mut eval, "(dec)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/dec"
    );
}

#[test]
fn zero_arg_shapes() {
    let mut eval = boot();
    // Each op primes validated first, so the 0-arity shape runs
    // the general road off the fast path.
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(+)"), "0");
    assert_eq!(run_last(&mut eval, "(- 5 3)"), "2");
    assert_eq!(run_last(&mut eval, "(- 5 3)"), "2");
    assert_eq!(
        uncaught(&mut eval, "(-)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/-"
    );
    assert_eq!(run_last(&mut eval, "(< 1 2)"), "true");
    assert_eq!(run_last(&mut eval, "(< 1 2)"), "true");
    assert_eq!(
        uncaught(&mut eval, "(<)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/<"
    );
}

#[test]
fn slow_road_stale_closure_after_redef() {
    let mut eval = boot();
    // The closure snapshots the genuine `+` at analysis; the
    // redef bumps the epoch, so both the stale site and fresh
    // sites take the slow road and see `-`.
    run_last(
        &mut eval,
        "(def adder (eval (list 'fn '[x] (list '+ 'x 1))))",
    );
    assert_eq!(run_last(&mut eval, "(adder 10)"), "11");
    run_last(&mut eval, "(intern 'clojure.core '+ -)");
    assert_eq!(run_last(&mut eval, "(adder 10)"), "9");
    assert_eq!(run_last(&mut eval, "(+ 10 3)"), "7");
}

#[test]
fn slow_road_with_redefs_ptr_mismatch() {
    let mut eval = boot();
    // The bare `+` deref caches the swapped root under the live
    // epoch, so the direct site validates epoch-but-not-identity
    // and runs `-`.
    assert_eq!(
        run_last(&mut eval, "(with-redefs [+ -] (do + (+ 10 3)))"),
        "7"
    );
    assert_eq!(run_last(&mut eval, "(+ 10 3)"), "13");
}

#[test]
fn with_redefs_core_call_sites_remain_dynamic_288() {
    let mut eval = boot();
    // The evaluator honors the active root at a core-var call site.
    // Unlike a JVM-compiled direct-linked call, this intentionally sees
    // the temporary `inc` -> `dec` replacement.
    assert_eq!(run_last(&mut eval, "(with-redefs [inc dec] (inc 5))"), "4");
    // User vars use the same root-swap semantics, and the original core
    // root is restored after the scope exits.
    assert_eq!(
        run_last(
            &mut eval,
            "(do (defn user-step [x] (inc x)) \
                 (with-redefs [user-step dec] (user-step 5)))"
        ),
        "4"
    );
    assert_eq!(run_last(&mut eval, "(inc 5)"), "6");
}

#[test]
fn slow_road_with_redefs_non_fn() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(with-redefs [+ 5] (do + (+ 1 2)))"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.IFn"
    );
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
}

#[test]
fn slow_road_binding() {
    let mut eval = boot();
    // A dynamic alias over the genuine native: steady calls run
    // the fast road, the `binding` shadows it down the slow road.
    run_last(&mut eval, "(def ^:dynamic f +)");
    assert_eq!(run_last(&mut eval, "(f 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(binding [f -] (f 10 3))"), "7");
    assert_eq!(run_last(&mut eval, "(f 1 2)"), "3");
}

#[test]
fn slow_road_cache_miss_then_fast() {
    let mut eval = boot();
    // Two dynamic aliases over the genuine native: the first
    // call slow-roads on the epoch the defs bumped, the second
    // alias slow-roads on a cache miss under the live epoch, and
    // both then run validated.
    run_last(&mut eval, "(def ^:dynamic g +)");
    run_last(&mut eval, "(def ^:dynamic h +)");
    assert_eq!(run_last(&mut eval, "(g 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(h 3 4)"), "7");
    assert_eq!(run_last(&mut eval, "(h 3 4)"), "7");
    assert_eq!(run_last(&mut eval, "(g 1 2)"), "3");
}

#[test]
fn slow_road_throwing_arg() {
    let mut eval = boot();
    assert_eq!(
        uncaught(
            &mut eval,
            "(with-redefs [+ -] (+ (throw (ex-info \"boom\" {})) 1))"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
}

#[test]
fn fast_road_throwing_args() {
    let mut eval = boot();
    // Each road primes validated first (two steady calls), so the
    // throwing arg propagates off the fast road it names.
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "(+ 1 2)"), "3");
    assert_eq!(
        uncaught(&mut eval, "(+ (throw (ex-info \"kaboom\" {})) 1)"),
        "clojure.lang.ExceptionInfo | kaboom"
    );
    assert_eq!(run_last(&mut eval, "(inc 0)"), "1");
    assert_eq!(run_last(&mut eval, "(inc 0)"), "1");
    assert_eq!(
        uncaught(&mut eval, "(inc (throw (ex-info \"k2\" {})))"),
        "clojure.lang.ExceptionInfo | k2"
    );
    assert_eq!(run_last(&mut eval, "(str \"a\")"), "\"a\"");
    assert_eq!(run_last(&mut eval, "(str \"a\")"), "\"a\"");
    assert_eq!(
        uncaught(&mut eval, "(str (throw (ex-info \"k3\" {})))"),
        "clojure.lang.ExceptionInfo | k3"
    );
}

#[test]
fn alter_var_root_pins() {
    let mut eval = boot();
    // Nested `do` analyzes upfront (root `+`), so the swap lands
    // down the slow road.
    assert_eq!(
        run_last(
            &mut eval,
            "(let [x 3] (do (alter-var-root #'+ (fn [_] *)) (+ x 4)))"
        ),
        "12"
    );
    assert_eq!(run_last(&mut eval, "(+ 3 4)"), "12");
}

#[test]
fn unmap_frozen_mapping() {
    let mut eval = boot();
    // Same for `ns-unmap`: the direct site was analyzed before
    // the unmap, and the frozen mapping answers the root.
    assert_eq!(
        run_last(
            &mut eval,
            "(let [x 1] (do (ns-unmap 'clojure.core '+) (+ x 3)))"
        ),
        "4"
    );
}

#[test]
fn unchecked_math_parity() {
    let mut eval = boot();
    // The port reports `long overflow` under bound
    // `*unchecked-math*` (no wrapping); the fast road delegates
    // the overflow, so it reports exactly that.
    assert_eq!(
        uncaught(
            &mut eval,
            "(binding [*unchecked-math* true] (+ 9223372036854775807 1))"
        ),
        "java.lang.ArithmeticException | long overflow"
    );
}

#[test]
fn analyze_shapes() {
    let mut eval = boot();
    assert!(matches!(
        analyze_one(&mut eval, "(+ 1 2)"),
        Expr::DirectNative(_)
    ));
    let debug = format!("{:?}", analyze_one(&mut eval, "(+ 1 2)"));
    assert!(debug.contains("DirectCall"), "{debug}");
    // Non-global heads stay ordinary invokes.
    assert!(matches!(
        analyze_one(&mut eval, "((fn [x] x) 1)"),
        Expr::Invoke { .. }
    ));
    // So do globals whose roots are not natives.
    run_last(&mut eval, "(def x 5)");
    assert!(matches!(analyze_one(&mut eval, "(x)"), Expr::Invoke { .. }));
    // A tiny closure inlines, while one outside the inline shape
    // (rest args here) stays an ordinary invoke.
    run_last(&mut eval, "(defn f [a] a)");
    assert!(matches!(
        analyze_one(&mut eval, "(f 1)"),
        Expr::InlineCall(_)
    ));
    let debug = format!("{:?}", analyze_one(&mut eval, "(f 1)"));
    assert!(debug.contains("InlineCall"), "{debug}");
    run_last(&mut eval, "(defn g [a & r] a)");
    assert!(matches!(
        analyze_one(&mut eval, "(g 1)"),
        Expr::Invoke { .. }
    ));
}

// #277 analyzer-inlined closure calls: a global-headed call to a
// small single-arity VM closure runs its body over the args with
// no callee frame, guarded like a direct call (redefs,
// `with-redefs`, and arity errors take the ordinary road).

#[test]
fn inline_call_shapes() {
    let mut eval = boot();
    // Inlineable: lets, branches, data, and guarded calls.
    run_last(
        &mut eval,
        "(defn dh [a m] (let [r (rem a m)] (if (neg? r) (+ r m) r)))",
    );
    assert!(matches!(
        analyze_one(&mut eval, "(dh 10 3)"),
        Expr::InlineCall(_)
    ));
    run_last(&mut eval, "(defn ef [x])");
    assert!(matches!(
        analyze_one(&mut eval, "(ef 1)"),
        Expr::InlineCall(_)
    ));
    run_last(&mut eval, "(defn zf [] 42)");
    assert!(matches!(
        analyze_one(&mut eval, "(zf)"),
        Expr::InlineCall(_)
    ));
    // Empty literals never inline: each is one cached value per
    // form, and copying the form would fork `identical?`.
    for (def, call) in [
        ("(defn ev [] [])", "(ev)"),
        ("(defn em [] {})", "(em)"),
        ("(defn es [] #{})", "(es)"),
        ("(defn et [] ^:tag [])", "(et)"),
        ("(defn en [x] [[]])", "(en 1)"),
    ] {
        run_last(&mut eval, def);
        assert!(matches!(analyze_one(&mut eval, call), Expr::Invoke { .. }));
    }
    // Not inlineable: the slow road stays an ordinary invoke.
    run_last(&mut eval, "(defn m1 ([a] a) ([a b] b))");
    assert!(matches!(
        analyze_one(&mut eval, "(m1 1)"),
        Expr::Invoke { .. }
    ));
    run_last(&mut eval, "(defn dp [[a b]] a)");
    assert!(matches!(
        analyze_one(&mut eval, "(dp [1 2])"),
        Expr::Invoke { .. }
    ));
    run_last(&mut eval, "(defn dl [x] (let [[a b] x] a))");
    assert!(matches!(
        analyze_one(&mut eval, "(dl [1 2])"),
        Expr::Invoke { .. }
    ));
    run_last(&mut eval, "(let [k 1] (defn cf [x] (+ x k)))");
    assert!(matches!(
        analyze_one(&mut eval, "(cf 1)"),
        Expr::Invoke { .. }
    ));
    run_last(&mut eval, "(defn rf [x] (if (zero? x) 0 (rf (dec x))))");
    assert!(matches!(
        analyze_one(&mut eval, "(rf 3)"),
        Expr::Invoke { .. }
    ));
    run_last(
        &mut eval,
        "(defn lf [x] (loop [i x] (if (zero? i) 0 (recur (dec i)))))",
    );
    assert!(matches!(
        analyze_one(&mut eval, "(lf 3)"),
        Expr::Invoke { .. }
    ));
    run_last(&mut eval, "(defn tf [x] (try x (catch Exception _ 0)))");
    assert!(matches!(
        analyze_one(&mut eval, "(tf 1)"),
        Expr::Invoke { .. }
    ));
    // Over the ops budget (nested calls): stays a call.
    run_last(&mut eval, "(defn of [x] (+ (+ (+ (+ x 1) 2) 3) 4))");
    assert!(matches!(
        analyze_one(&mut eval, "(of 1)"),
        Expr::Invoke { .. }
    ));
    // Over the node budget but no ops (nested data): stays a call.
    let mut deep = String::from("x");
    for _ in 0..70 {
        deep = format!("[{deep}]");
    }
    run_last(&mut eval, &format!("(defn bf [x] {deep})"));
    assert!(matches!(
        analyze_one(&mut eval, "(bf 1)"),
        Expr::Invoke { .. }
    ));
    // Arity mismatch never inlines (the invoke reports it).
    assert!(matches!(
        analyze_one(&mut eval, "(dh 1)"),
        Expr::Invoke { .. }
    ));
}

#[test]
fn inlined_calls_match_plain_calls() {
    let mut eval = boot();
    run_last(
        &mut eval,
        "(defn dh [a m] (let [r (rem a m)] (if (neg? r) (+ r m) r)))",
    );
    assert_eq!(run_last(&mut eval, "(dh 10 3)"), "1");
    assert_eq!(run_last(&mut eval, "(dh -10 3)"), "2");
    assert_eq!(run_last(&mut eval, "(let [a 7 m 4] (dh a m))"), "3");
    run_last(&mut eval, "(def gv 10)");
    run_last(&mut eval, "(defn gf [x] (+ x gv))");
    assert_eq!(run_last(&mut eval, "(gf 5)"), "15");
    run_last(&mut eval, "(defn vf [x] [x 1])");
    assert_eq!(run_last(&mut eval, "(vf 7)"), "[7 1]");
    run_last(&mut eval, "(defn sf [x] #{x})");
    assert_eq!(run_last(&mut eval, "(sf 7)"), "#{7}");
    run_last(&mut eval, "(defn mf [x] {:a x :b (inc x)})");
    assert_eq!(run_last(&mut eval, "(mf 7)"), "{:a 7, :b 8}");
    run_last(&mut eval, "(defn qf [x] (quote (a b)))");
    assert_eq!(run_last(&mut eval, "(qf 7)"), "(a b)");
    run_last(&mut eval, "(defn df [x] (do (inc x) (dec x)))");
    assert_eq!(run_last(&mut eval, "(df 7)"), "6");
    run_last(&mut eval, "(defn ef [x])");
    assert_eq!(run_last(&mut eval, "(ef 7)"), "nil");
    run_last(&mut eval, "(defn zf [] 42)");
    assert_eq!(run_last(&mut eval, "(zf)"), "42");
    // Empty literals keep one identity per form across calls.
    run_last(&mut eval, "(defn ev [] [])");
    assert_eq!(run_last(&mut eval, "(identical? (ev) (ev))"), "true");
    assert_eq!(run_last(&mut eval, "(identical? [] [])"), "false");
    // Quoted values share their analyzed identity across sites.
    run_last(&mut eval, "(defn qq [x] (quote (a b)))");
    assert_eq!(run_last(&mut eval, "(identical? (qq 1) (qq 2))"), "true");
    // A chained call inlines through the already-inlined body.
    run_last(&mut eval, "(defn n1 [x] (inc x))");
    run_last(&mut eval, "(defn n2 [x] (+ (n1 x) 1))");
    assert_eq!(run_last(&mut eval, "(n2 7)"), "9");
    // Throws and asserts behave exactly as on the call road.
    run_last(
        &mut eval,
        "(defn tf [x] (if (nil? x) (throw (ex-info \"boom\" {})) 1))",
    );
    assert_eq!(run_last(&mut eval, "(tf :k)"), "1");
    assert_eq!(
        uncaught(&mut eval, "(tf nil)"),
        "clojure.lang.ExceptionInfo | boom"
    );
    run_last(&mut eval, "(defn af [x] (assert (pos? x)) x)");
    assert_eq!(run_last(&mut eval, "(af 3)"), "3");
    assert_eq!(
        uncaught(&mut eval, "(af -3)"),
        "java.lang.AssertionError | Assert failed: (pos? x)"
    );
    run_last(&mut eval, "(defn ag [x] (assert (pos? x) \"neg!\") x)");
    assert_eq!(run_last(&mut eval, "(ag 3)"), "3");
    assert_eq!(
        uncaught(&mut eval, "(ag -3)"),
        "java.lang.AssertionError | Assert failed: neg!\n(pos? x)"
    );
}

#[test]
fn inlined_sibling_sites_keep_disjoint_frames() {
    let mut eval = boot();
    run_last(&mut eval, "(defn ad2 [a b] (unchecked-add a b))");
    // Sequential sibling sites must not share arg registers (#277:
    // the second site clobbered the first site's bound values).
    assert_eq!(
        run_last(&mut eval, "(let [x 10 a (ad2 x 1) b (ad2 x 2)] (ad2 a b))"),
        "23"
    );
    // Nested sites bind inside out.
    assert_eq!(
        run_last(&mut eval, "((fn [x] (ad2 (ad2 x 1) (ad2 x 2))) 10)"),
        "23"
    );
    // A loop argument evaluates fully before any arg binds (it
    // reuses freed registers while running).
    run_last(
        &mut eval,
        "(defn st4 [a i j v] (aset ^doubles (nth a i) j (double v)))",
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [m (vec [(double-array [0.0])])] (st4 m 0 0 (loop [j 0 s 0.0] (if (>= j 2) s (recur (inc j) (+ s 1.0))))) (aget ^doubles (nth m 0) 0))",
        ),
        "2.0"
    );
}

#[test]
fn inlined_params_share_or_skip_caller_locals() {
    let mut eval = boot();
    run_last(
        &mut eval,
        "(defn g2 [x i] (nth x i)) (defn tk [v x] (conj v x)) (defn h2 [a b] (into a b)) \
         (defn kk [a b] a) (defn n1 [a] (count a)) (defn n2 [a b] (+ (n1 a) b)) \
         (defn f3 [a b c] (+ b c)) (def hits (atom 0))",
    );
    // A local the caller keeps is read in place, even where the
    // body's own last use would move a bound param out.
    assert_eq!(
        run_last(&mut eval, "(let [v [1 2 3]] [(g2 v 0) v])"),
        "[1 [1 2 3]]"
    );
    assert_eq!(
        run_last(&mut eval, "(let [u [1]] [(tk u 2) u])"),
        "[[1 2] [1]]"
    );
    assert_eq!(
        run_last(&mut eval, "(let [v [1 2]] [(n2 v 1) v])"),
        "[3 [1 2]]"
    );
    // Binds: the arg's last use, a later arg reading the same local,
    // and a captured local.
    assert_eq!(run_last(&mut eval, "(let [w [1 2]] (tk w 3))"), "[1 2 3]");
    assert_eq!(
        run_last(&mut eval, "(let [v [1]] [(h2 v (conj v 2)) v])"),
        "[[1 1 2] [1]]"
    );
    assert_eq!(
        run_last(&mut eval, "(let [v [1]] [(h2 v v) v])"),
        "[[1 1] [1]]"
    );
    assert_eq!(
        run_last(&mut eval, "(let [v [4 5]] ((fn [] [(g2 v 1) v])))"),
        "[5 [4 5]]"
    );
    // Unread params: a local or a constant is not evaluated, an
    // effect still runs.
    assert_eq!(run_last(&mut eval, "(let [v [1]] [(kk 7 v) v])"), "[7 [1]]");
    assert_eq!(run_last(&mut eval, "(kk 7 8)"), "7");
    assert_eq!(
        run_last(&mut eval, "[(kk 7 (swap! hits inc)) @hits]"),
        "[7 1]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [v [1 2 3]] (loop [i 0 acc 0] (if (< i 100) (recur (inc i) (bit-and (f3 v i acc) 1023)) acc)))",
        ),
        "854"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(loop [i 0 acc []] (if (< i 3) (recur (inc i) (tk acc i)) acc))"
        ),
        "[0 1 2]"
    );
}

#[test]
fn inlined_calls_observe_redefinition() {
    let mut eval = boot();
    run_last(
        &mut eval,
        "(defn dh [a m] (let [r (rem a m)] (if (neg? r) (+ r m) r)))",
    );
    run_last(&mut eval, "(defn use-dh [x] (dh x 3))");
    assert_eq!(run_last(&mut eval, "(use-dh 10)"), "1");
    // Already-compiled callers take the slow road after a redef.
    run_last(&mut eval, "(defn dh [a m] 42)");
    assert_eq!(run_last(&mut eval, "(use-dh 10)"), "42");
    // A rebind takes the slow road too, then the guard revalidates.
    assert_eq!(
        run_last(&mut eval, "(with-redefs [dh (fn [a m] 7)] (use-dh 10))"),
        "7"
    );
    assert_eq!(run_last(&mut eval, "(use-dh 10)"), "42");
    // Arity errors match the ordinary road exactly.
    run_last(&mut eval, "(defn ar [a] a)");
    assert_eq!(
        uncaught(&mut eval, "(ar 1 2)"),
        "clojure.lang.ArityException | Wrong number of args (2) passed to: user/ar"
    );
}

#[test]
fn inlined_calls_in_or_defaults_run_on_tree_eval() {
    let mut eval = boot();
    run_last(&mut eval, "(defn op [x] (inc x))");
    run_last(
        &mut eval,
        "(defn use-or [m] (let [{:keys [a] :or {a (op 1)}} m] a))",
    );
    // The default evaluates on the tree evaluator (fast road).
    assert_eq!(run_last(&mut eval, "(use-or {})"), "2");
    assert_eq!(run_last(&mut eval, "(use-or {:a 9})"), "9");
    // A redef between runs takes the tree slow road.
    run_last(&mut eval, "(defn op [x] 42)");
    assert_eq!(run_last(&mut eval, "(use-or {})"), "42");
}

// #277 fused string-dispatch conds: a chain of `(= local "lit")`
// tests over one local compiles to one guarded read plus ordered
// literal compares, with the sequential semantics (order,
// fallthrough, redefinition) pinned row by row.

#[test]
fn cond_dispatch_fuses_string_conds() {
    let mut eval = boot();
    run_last(
        &mut eval,
        "(defn pick [s] (cond (= s \"a\") 1 (= s \"b\") 2 (= s \"c\") 3 :else 9))",
    );
    assert_eq!(
        run_last(&mut eval, "(mapv pick [\"a\" \"b\" \"c\" \"z\" \"\"])"),
        "[1 2 3 9 9]"
    );
    // Reversed operand order and non-string locals (match nothing).
    assert_eq!(
        run_last(
            &mut eval,
            "(let [s \"b\"] (cond (= \"a\" s) 1 (= \"b\" s) 2 :else 9))"
        ),
        "2"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [x 1] (cond (= x \"a\") 1 (= x \"b\") 2 :else 9))"
        ),
        "9"
    );
    // A single arm and a non-matching tail stay correct.
    assert_eq!(
        run_last(&mut eval, "(let [s \"a\"] (if (= s \"a\") 1 0))"),
        "1"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [s \"b\" t 1] (cond (= s \"a\") 1 (= t 1) 2 :else 9))"
        ),
        "2"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [s \"a\" t \"b\"] (cond (= s \"a\") 1 (= t \"b\") 2 :else 9))"
        ),
        "1"
    );
    // A rebound `=` takes the slow road.
    assert_eq!(
        run_last(
            &mut eval,
            "(with-redefs [= (fn [& _] false)] (let [s \"a\"] (cond (= s \"a\") 1 :else 9)))"
        ),
        "9"
    );
}
