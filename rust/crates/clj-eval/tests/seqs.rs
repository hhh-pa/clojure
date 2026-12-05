// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! S5D seq spot pins: `mapcat` splices (found via the `not`-fix
//! ripple — the old shape never concatenated), plus the
//! take/drop-while backlog rows.

use clj_eval::{Evaluator, SourceError, boot};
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

/// Compile-time failure chain (private-var and unresolvable refs
/// fail in the analyzer, like `analyzer_contract.rs` `check`).
fn compile_chain(eval: &mut Evaluator, src: &str) -> Vec<String> {
    match eval.eval_source(src) {
        Err(SourceError::Compile(e)) => e.chain(),
        Err(other) => panic!("expected a compile error for {src}, got {other:?}"),
        Ok(vs) => panic!("expected a compile error for {src}, got {vs:?}"),
    }
}

#[test]
fn some_and_every_respect_truthiness_and_lookup_semantics() {
    let mut eval = boot();
    let cases = [
        ("(every? {:a 0 :b false} [:a :a])", "true"),
        ("(every? #{[1]} [[1] [2]])", "false"),
        ("(every? #{1 false} [1 false])", "false"),
        ("(every? [1 2] [0 1])", "true"),
        ("(every? :ok [{:ok 0} (sorted-map :ok true)])", "true"),
        ("(every? :ok [{:ok true} nil])", "false"),
        ("(some {:a false :b 0} [:a :b])", "0"),
        ("(some #{false [1]} [false [1]])", "[1]"),
        ("(some {[1] :yes} [(subvec [0 1] 1)])", ":yes"),
        ("(some #{[1]} [(subvec [0 2] 1)])", "nil"),
        ("(some :ok [{:ok false} {:ok 1}])", "1"),
        ("(some nil? [1 2])", "nil"),
        ("(some nil? (subvec [1 2 3] 1))", "nil"),
        ("(some nil? \"text\")", "nil"),
        ("(some nil? [false nil true])", "true"),
        ("(some nil? '(false nil true))", "true"),
    ];
    for (source, expected) in cases {
        assert_eq!(run_last(&mut eval, source), expected, "{source}");
    }
}

#[test]
fn vec_concat_preserves_order_and_mixed_numeric_types() {
    let mut eval = boot();
    let cases = [
        (
            "(vec (concat nil (subvec [0 1 2] 1) (repeat 2 5)))",
            "[1 2 5 5]",
        ),
        (
            "(vec (concat [] [1.0] (repeat 2 2.5) (repeat 0 :a)))",
            "[1.0 2.5 2.5]",
        ),
        ("(vec (concat [1 2] [3.0] [4]))", "[1 2 3.0 4]"),
        ("(vec (concat [1] (repeat 1 :x)))", "[1 :x]"),
        ("(vec (concat [1 2] [3] [4]))", "[1 2 3 4]"),
        ("(vec (concat [1.0 2.0] [3.0]))", "[1.0 2.0 3.0]"),
        ("(vec (concat [\\a \\b] [\\c]))", "[\\a \\b \\c]"),
        ("(vec (concat [\\a] [\\b]))", "[\\a \\b]"),
        // The same shapes through a local (no vec-concat fusion),
        // exercising the lazy concat collector's packed paths.
        (
            "(let [c (concat [] [1.0 2.0] [3.0])] (vec c))",
            "[1.0 2.0 3.0]",
        ),
        ("(let [c (concat (repeat 2 5) [6])] (vec c))", "[5 5 6]"),
        ("(let [c (concat (repeat 2 :a) [1])] (vec c))", "[:a :a 1]"),
        ("(let [c (concat [\\a \\b] nil [])] (vec c))", "[\\a \\b]"),
        ("(let [c (concat [\\a] [\\b])] (vec c))", "[\\a \\b]"),
        (
            "(let [x (concat [1 2] [3] [nil] [4 5])]
               [(first x) (vec (rest (rest x))) (vec x)])",
            "[1 [3 nil 4 5] [1 2 3 nil 4 5]]",
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(run_last(&mut eval, source), expected, "{source}");
    }
}

#[test]
fn vec_sort_by_sorts_straight_into_vectors() {
    let mut eval = boot();
    let cases = [
        ("(vec (sort-by (fn [x] x) [3 1 2]))", "[1 2 3]"),
        ("(vec (sort-by first [[2 :a] [1 :b]]))", "[[1 :b] [2 :a]]"),
        (
            "(vec (sort-by (fn [x] (rem x 3)) (range 10 0 -1)))",
            "[9 6 3 10 7 4 1 8 5 2]",
        ),
        ("(vec (sort-by str [\"b\" \"a\"]))", "[\"a\" \"b\"]"),
        ("(vec (sort-by (fn [x] x) []))", "[]"),
        ("(vec (sort-by (fn [x] x) [1]))", "[1]"),
        (
            "(vec (sort-by (fn [x] x) (fn [a b] (compare b a)) [1 2 3]))",
            "[3 2 1]",
        ),
        (
            "(with-redefs [sort-by (fn [f c] (map identity c))] (vec (sort-by (fn [x] x) [2 1])))",
            "[2 1]",
        ),
        (
            "(with-redefs [vec (fn [c] :vec)] (vec (sort-by (fn [x] x) [2 1])))",
            ":vec",
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(run_last(&mut eval, source), expected, "{source}");
    }
}

#[test]
fn sort_by_caches_integer_keys_read_from_vectors() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            r#"(let [rows (mapv (fn [i] [(- (rem i 5)) i]) (range 96))
                     project (fn [row] (nth row 0))
                     ordered (sort-by project rows)]
                 [(= ordered (sort-by project (fn [a b] (compare a b)) rows))
                  (mapv second (take 4 ordered))
                  (with-redefs [nth (fn [row _] (second row))]
                    (= (sort-by project rows) rows))])"#
        ),
        "[true [4 9 14 19] true]"
    );
}

#[test]
fn sort_by_can_cache_pure_integer_vector_keys() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(let [xs (vec (range 100 0 -1))
                   values (vec (map (fn [i] [(rem i 7) (quot i 11)]) (range 101)))
                   keyfn (fn [i] [(nth (nth values i) 0) (nth (nth values i) 1)])
                   calls (atom 0)
                   effectful (fn [i] [(do (swap! calls inc) (rem i 7)) (quot i 11)])
                   indirect (fn [i] (swap! calls inc) (keyfn i))
                   fast (vec (sort-by keyfn xs))
                   boxed (vec (sort-by effectful xs))
                   doubles (vec (sort-by (fn [i] [(double (rem i 7)) (quot i 11)]) xs))
                   mixed (assoc xs 40 60.0)
                   desc (fn [a b] (compare b a))
                   redefined (with-redefs [nth (fn [_ _] 0)] (vec (sort-by keyfn xs)))]
               [(= fast boxed) (> @calls 100)
                (= fast (vec (sort-by indirect xs)))
                (= redefined xs) (not= fast redefined)
                (= fast doubles)
                (= (mapv long (sort-by (fn [i] [(rem i 7) (quot i 11)]) mixed)) boxed)
                (= (vec (sort-by (fn [i] [i]) xs)) (vec (range 1 101)))
                (= (vec (sort-by keyfn desc xs))
                   (vec (sort-by effectful desc xs)))])",
        ),
        "[true true true true true true true true true]",
    );
}

#[test]
fn sort_by_caches_small_pure_keyfns_277() {
    // Small sorts take the cached path for pure keyfns (one
    // call per item); effectful keyfns stay per-comparison, and
    // subvector inputs bulk-collect.
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(let [xs (vec (range 32 0 -1))
                   keyfn (fn [i] [(rem i 7) (quot i 11)])
                   calls (atom 0)
                   effectful (fn [i] (do (swap! calls inc) [(rem i 7) (quot i 11)]))
                   fast (vec (sort-by keyfn xs))
                   boxed (vec (sort-by effectful xs))
                   tiny (vec (sort-by keyfn [3 1 2]))
                   pair (vec (sort-by keyfn [2 1]))
                   one (vec (sort-by keyfn [1]))
                   sub (vec (sort-by keyfn (subvec (vec (range 32 0 -1)) 4 28)))]
               [(= fast boxed) (> @calls 32)
                (= tiny [1 2 3]) (= pair [1 2]) (= one [1])
                (= sub (vec (sort-by keyfn (vec (range 28 4 -1)))))])",
        ),
        "[true true true true true true]",
    );
}

#[test]
fn sort_by_caches_pure_keys_without_scalar_shape_277() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            r#"(let [xs (vec (range 100 0 -1))
                   values (vec (map (fn [i] [(rem i 7) (quot i 11)]) (range 101)))
                   labels (vec (map (fn [i] (str "k" (rem i 7))) (range 101)))
                   keyfn (fn [i] [(nth (nth values i) 0) (nth (nth values i) 1) i i i])
                   slow (fn [f c] (sort-by f (fn [a b] (compare a b)) c))
                   fast (vec (sort-by keyfn xs))
                   calls (atom 0)
                   effectful (fn [i] [(do (swap! calls inc) (rem i 7)) (quot i 11) i i i])
                   boxed (vec (sort-by effectful xs))
                   strs (vec (sort-by (fn [i] [(nth labels i) i]) xs))
                   redefd (with-redefs [compare (fn [a b] 0)] (vec (sort-by keyfn xs)))
                   redefnth (with-redefs [nth (fn [_ _] 0)] (vec (sort-by keyfn xs)))
                   boom (fn [i] [(nth (nth values i) (quot 1 0)) i])
                   err_cached (try (sort-by boom xs) (catch ArithmeticException _ :div0))
                   err_slow (try (slow boom xs) (catch ArithmeticException _ :div0))
                   maps (vec (map (fn [i] {:i i}) (range 100 0 -1)))
                   calls2 (atom 0)
                   destr (fn [{x :x :or {x (do (swap! calls2 inc) -1)}}] [x])
                   dboxed (vec (sort-by destr maps))
                   calls3 (atom 0)
                   multi (fn [i] (swap! calls3 inc) [i])
                   mboxed (vec (sort-by multi xs))
                   km (vec (map (fn [i] {:k (rem i 7) :i i}) (range 100 0 -1)))
                   ksorted (vec (sort-by :k km))
                   kslow (vec (slow :k km))
                   lazyboom (map (fn [i] (if (= i 50) (/ 1 0) i)) (range 100))
                   err_lazy (try (sort-by keyfn lazyboom) (catch ArithmeticException _ :div0))
                   err_lazy_slow (try (slow keyfn lazyboom) (catch ArithmeticException _ :div0))
                   mixed (vec (mapcat (fn [i] [i (str "k" i)]) (range 50)))
                   err_mixed (try (sort-by (fn [x] x) mixed) (catch ClassCastException _ :cce))
                   err_mixed_slow (try (slow (fn [x] x) mixed) (catch ClassCastException _ :cce))
                   mm {:base 3}
                   mega (fn [i] [(+ (* (quot i 3) (rem i 5)) (mod i 7) (- 0 i))
                                 (min (max (inc i) (dec 100)) 1000)
                                 (long (int (double i)))
                                 (/ (+ i 2) 2)
                                 (nth values (rem i 100))
                                 (get mm :base)])
                   mega_sorted (vec (sort-by mega xs))
                   mega_slow (vec (slow mega xs))]
               [(= fast (vec (slow keyfn xs)))
                (= strs (vec (slow (fn [i] [(nth labels i) i]) xs)))
                (> @calls 100)
                (= fast boxed)
                (= (vec (sort-by keyfn (take 10 xs))) (vec (slow keyfn (take 10 xs))))
                (= redefd xs)
                (= redefnth (vec (range 1 101)))
                (= err_cached err_slow :div0)
                (> @calls2 100)
                (= dboxed maps)
                (> @calls3 100)
                (= mboxed (vec (slow multi xs)))
                (= ksorted kslow)
                (= err_lazy err_lazy_slow :div0)
                (= err_mixed err_mixed_slow :cce)
                (= mega_sorted mega_slow)])"#,
        ),
        "[true true true true true true true true true true true true true true true true]"
    );
}

#[test]
fn cached_sort_by_skips_short_runs_277() {
    let mut eval = boot();
    let keyfn = eval.eval_source("(fn [i] [i])").unwrap().pop().unwrap();
    let coll = eval
        .eval_source("(vec (range 3 0 -1))")
        .unwrap()
        .pop()
        .unwrap();
    let skipped = clj_eval::seqs::cached_sort_by_owned(&mut eval, keyfn, coll);
    assert!(skipped.is_none());
}

#[test]
fn cached_sort_by_refuses_a_rebound_compare_277() {
    let mut eval = boot();
    eval.eval_source("(alter-var-root #'clojure.core/compare (fn [_] (fn [a b] 0)))")
        .unwrap();
    let keyfn = eval.eval_source("(fn [i] [i])").unwrap().pop().unwrap();
    let coll = eval
        .eval_source("(vec (range 100 0 -1))")
        .unwrap()
        .pop()
        .unwrap();
    let refused = clj_eval::seqs::cached_sort_by_owned(&mut eval, keyfn, coll);
    assert!(refused.is_none());
}

#[test]
fn apply_extrema_stream_realized_numeric_inputs() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(let [seen (atom [])
                   keyfn (fn [x] (swap! seen conj x) (rem x 2))]
               [(apply max [2 5 -4])
                (apply min [2 5 -4])
                (apply max-key keyfn (range 5 0 -1))
                @seen
                (apply min-key identity (range 5 0 -1))
                (with-redefs [>= (constantly false)] (apply max-key identity (range 4)))
                (with-redefs [max vector] (apply max [1 2]))
                (apply max [1 2.0])
                (apply max-key identity '(2 4 1))
                (apply min-key identity 9 (range 1 3))
                (apply (constantly :vector) [1 2])
                (apply (constantly :range) identity (range 2))])",
        ),
        "[5 -4 1 [5 4 3 2 1] 1 0 [1 2] 2.0 4 1 :vector :range]",
    );
}

#[test]
fn key_extrema_call_prepared_keys_and_comparators() {
    let mut eval = boot();
    // Closure, keyword, map and native key fns; numeric keys of either
    // kind; ties keep the later item; a non-numeric key still throws.
    assert_eq!(
        run_last(
            &mut eval,
            "[(max-key count [1] [1 2] [3 4] [5])
              (min-key count [1 2] [1] [3] [5 6])
              (apply max-key :a [{:a 1 :i 0} {:a 3 :i 1} {:a 3 :i 2} {:a 2 :i 3}])
              (apply min-key {:x 2 :y 1 :z 1} [:x :y :z])
              (apply max-key #(nth [5 9 9 1] %) (range 4))
              (apply min-key #(nth [5 9 1 1] %) (range 4))
              (apply max-key (fn [x] (if (even? x) 1.5 1)) (range 5))
              (max-key identity 1 2.0 2)
              (max-key - 3)
              (try (max-key str 1 2) (catch ClassCastException _ :cce))]",
        ),
        "[[3 4] [3] {:a 3, :i 2} :z 2 3 4 2 3 :cce]",
    );
}

#[test]
fn two_key_assoc_preserves_persistent_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(let [m [[1.0 2.0] [3.0 4.0]]
                   change (fn [x] (assoc-in x [0 1] (inc (get-in x [0 1]))))]
               [(change [[1.0 2.0]]) (change m) m
                (assoc-in [[1]] [0 1] 2)
                (assoc-in [[1 2]] [0 4294967297] 3)
                (with-redefs [assoc-in (fn [x _ _] x)] (change m))])",
        ),
        "[[[1.0 3.0]] [[1.0 3.0] [3.0 4.0]] [[1.0 2.0] [3.0 4.0]] [[1 2]] [[1 3]] [[1.0 2.0] [3.0 4.0]]]",
    );
}

#[test]
fn suffix_trim_keeps_reverse_predicate_order_and_native_fallbacks() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(defn trim-tail [pred xs] (vec (reverse (drop-while pred (reverse xs)))))
             (let [seen (atom []) xs (with-meta [1 2 0 0] {:source true})
                   pred (fn [item] (swap! seen conj item) (zero? item))
                   trimmed (trim-tail pred xs)]
               [trimmed @seen (meta trimmed)
                (trim-tail zero? '(1 2 0))
                (trim-tail 0 [])
                (with-redefs [drop-while (fn [_ xs] xs)] (trim-tail zero? xs))])",
        ),
        "[[1 2] [0 0 2] nil [1 2] [] [1 2 0 0]]",
    );
    assert!(uncaught(&mut eval, "(trim-tail 0 [1])").starts_with("java.lang.ClassCastException"));
}

#[test]
fn reversed_vector_fold_keeps_order_and_guarded_fallbacks() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(defn poly [xs factor init]
               (reduce (fn [s c] (+ (* s factor) c)) init (reverse xs)))
             (let [xs [2.0 3.0 4.0] seen (atom [])
                   mark (fn [s c] (swap! seen conj c) (if (= c 3.0) (reduced s) (+ s c)))]
               (dotimes [_ 100] (poly xs 2.0 0.0))
               [(poly xs 2.0 0.0) (poly xs 2 0.0) (poly xs 2 0)
                (poly '() 2.0 0.0) (poly '(2.0 3.0 4.0) 2.0 0.0)
                (poly [] 2.0 1.0) (poly [2 3 4] 2.0 0.0)
                (reduce + 0.0 (reverse xs))
                (reduce mark 0.0 (reverse xs)) @seen
                (with-redefs [reverse identity] (poly xs 2.0 0.0))
                (with-redefs [* (fn [s _] s)] (poly xs 2.0 0.0))])",
        ),
        "[24.0 24.0 24.0 0.0 24.0 1.0 24.0 9.0 4.0 [4.0 3.0] 18.0 9.0]",
    );
}

#[test]
fn scalar_range_reduction_preserves_order_and_fallbacks() {
    let mut eval = boot();
    let cases = [
        (
            "(let [m (vec (repeat 12 [1.5 2.0]))
                    f (fn [s i] (+ s (* (get-in m [i 0]) (get-in m [i 1]))))]
                [(reduce f 0.0 (range 12))
                 (reduce f 2.0 (range 11 0 -1))
                 (with-redefs [get-in (constantly 0.5)] (reduce f 0.0 (range 12)))])",
            "[36.0 35.0 3.0]",
        ),
        (
            "(let [m (vec (repeat 10 [1 2]))
                    f (fn [s i] (+ s (* (get-in m [i 0]) (get-in m [i 1]))))]
                (reduce f 0.0 (range 10)))",
            "20.0",
        ),
        (
            "(let [xs (vec (repeat 12 2.0))
                    ys (vec (repeat 12 3.0))
                    ks (vec (repeat 12 1))]
                [(reduce (fn [s i] (+ s (* (nth xs i) (nth ys i))))
                         0.0 (range 12))
                 (reduce (fn [s i] (let [k (nth ks i)] (+ s (* k (nth xs k)))))
                         0.0 (range 12))])",
            "[72.0 24.0]",
        ),
        (
            "(let [a (double-array [2.0 3.0])
                    f (fn [s i] (+ s (aget a (bit-and i 1))))]
                (reduce f 0.0 (range 10)))",
            "25.0",
        ),
        (
            "(let [xs (vec (repeat 12 0.5))]
                [(reduce (fn [s i] (+ s (* i 0.25))) 0.0 (range 3))
                 (reduce (fn [s i] (+ s (* i 0.25))) 0.0 (range 12))
                 (reduce (fn [s i] (+ s (* (count xs) (nth xs i))))
                         0.0 (range 12))])",
            "[0.75 16.5 72.0]",
        ),
        (
            "(letfn [(helper [] :present)
                     (fold [s i] (if helper (+ s i) s))]
                (reduce fold 0 (range 12)))",
            "66",
        ),
        (
            "(let [s \"abcdefghijkl\"
                    m (vec (repeat 12 \"a\"))
                    xs (vec (repeat 12 1.0))]
                [(try (reduce (fn [s0 i] (+ s0 (* (nth s i) (nth xs i))))
                              0.0 (range 12)) (catch ClassCastException _ :char))
                 (try (reduce (fn [s0 i] (+ s0 (* (get-in m [i 0]) (nth xs i))))
                              0.0 (range 12)) (catch ClassCastException _ :char))])",
            "[:char :char]",
        ),
        (
            "(try (reduce (fn [a i] (+ a i)) Long/MAX_VALUE (range 12))
                  (catch ArithmeticException _ :overflow))",
            ":overflow",
        ),
        (
            "(let [seen (atom [])]
                (reduce (fn [a i] (swap! seen conj i)
                          (if (= i 3) (reduced a) (+ a i)))
                        0 (range 12))
                @seen)",
            "[0 1 2 3]",
        ),
    ];
    for (source, expected) in cases {
        assert_eq!(run_last(&mut eval, source), expected, "{source}");
    }
}

#[test]
fn reduced_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(reduced? (reduced 1))"), "true");
    assert_eq!(run_last(&mut eval, "(reduced? 1)"), "false");
    assert_eq!(run_last(&mut eval, "(reduced? nil)"), "false");
    assert_eq!(
        run_last(
            &mut eval,
            "(reduce (fn [a b] (if (> a 1) (reduced :stop) (+ a b))) [1 2 3])"
        ),
        ":stop"
    );
}

#[test]
fn mapcat_rows() {
    let mut eval = boot();
    // Each outer item is seq'd and spliced (≡ `(apply concat
    // (map f xs))`); nil/empty items vanish.
    assert_eq!(run_last(&mut eval, "(mapcat list [1 2 3])"), "(1 2 3)");
    assert_eq!(
        run_last(
            &mut eval,
            "(mapcat (fn [x] (if (odd? x) (list x))) [1 2 3])"
        ),
        "(1 3)"
    );
    assert_eq!(run_last(&mut eval, "(mapcat list nil)"), "()");
    assert_eq!(run_last(&mut eval, "(mapcat (fn [x] nil) [1 2])"), "()");
    assert_eq!(
        run_last(&mut eval, "(mapcat vector [1 2] \"ab\")"),
        "(1 \\a 2 \\b)"
    );
    // Non-seqable items fail like `concat` would.
    assert_eq!(
        uncaught(&mut eval, "(doall (mapcat (fn [x] x) [1]))"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.lang.Long"
    );
    // One arg is the transducer arity (T1200 D1).
    assert_eq!(run_last(&mut eval, "(((mapcat list) conj) [] 1)"), "[1]");
}

#[test]
fn while_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(take-while odd? [1 3 4 5])"), "(1 3)");
    assert_eq!(run_last(&mut eval, "(drop-while odd? [1 3 4 5])"), "(4 5)");
    assert_eq!(
        run_last(&mut eval, "(split-with odd? [1 3 4 5])"),
        "[(1 3) (4 5)]"
    );
}

#[test]
fn xform_divergence_rows() {
    let mut eval = boot();
    // T1200 D1: the transducer arities now return stepping-fn
    // builders instead of raising (D13 retired). Each builder takes
    // `rf` and answers the init call.
    for (src, want) in [
        ("((map list) conj)", "[]"),
        ("((filter list?) conj)", "[]"),
        ("((remove list?) conj)", "[]"),
        ("((keep list) conj)", "[]"),
        ("((keep-indexed list) conj)", "[]"),
        ("((distinct) conj)", "[]"),
        ("((dedupe) conj)", "[]"),
    ] {
        assert_eq!(run_last(&mut eval, &format!("({src})")), want, "{src}");
    }
}

#[test]
fn remove_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(remove odd? [1 2 3 4])"), "(2 4)");
    assert_eq!(run_last(&mut eval, "(remove odd? [1 3])"), "()");
}

#[test]
fn interleave_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(interleave)"), "()");
    assert_eq!(run_last(&mut eval, "(interleave [1 2] [3 4])"), "(1 3 2 4)");
}

#[test]
fn interpose_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(interpose :x [1 2 3])"),
        "(1 :x 2 :x 3)"
    );
}

#[test]
fn repeatedly_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(take 3 (repeatedly (fn [] 7)))"),
        "(7 7 7)"
    );
    assert_eq!(run_last(&mut eval, "(repeatedly 3 (fn [] 8))"), "(8 8 8)");
}

#[test]
fn iterate_nil_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(take 3 (iterate inc 0))"), "(0 1 2)");
    // A nil `f` passes construction (failing only on first advance).
    assert_eq!(run_last(&mut eval, "(take 0 (iterate nil 1))"), "()");
}

#[test]
fn range_arity_rows() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(range 1 2 3 4)"),
        "clojure.lang.ArityException | Wrong number of args (4) passed to: clojure.core/range"
    );
}

#[test]
fn keep_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(keep (fn [x] (if (odd? x) (* x 10))) [1 2 3])"),
        "(10 30)"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(keep-indexed (fn [i x] (if (odd? i) x)) [:a :b :c :d])"
        ),
        "(:b :d)"
    );
    assert_eq!(
        run_last(&mut eval, "(map-indexed vector [10 20])"),
        "([0 10] [1 20])"
    );
}

#[test]
fn keep_walk_streams_without_cells_277() {
    let mut eval = boot();
    // Vector, range, and lazy inputs, counted and realized.
    assert_eq!(
        run_last(&mut eval, "(count (keep #(when (odd? %) %) (range 100)))"),
        "50"
    );
    assert_eq!(
        run_last(&mut eval, "(vec (keep #(when (odd? %) %) [1 2 3 4]))"),
        "[1 3]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(count (keep #(when (odd? %) %) (map inc (range 100))))"
        ),
        "50"
    );
    // `for` keeps nil bodies (the skip sentinel is pointer identity).
    assert_eq!(
        run_last(
            &mut eval,
            "(vec (for [x [1 2 3] :when true] (when (odd? x) x)))"
        ),
        "[1 nil 3]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(count (mapcat (fn [i] (keep #(when (odd? %) %) (range i))) (range 10)))"
        ),
        "20"
    );
    // Early stop and empty inputs.
    assert_eq!(
        run_last(&mut eval, "(take 2 (keep #(when (odd? %) %) (range 100)))"),
        "(1 3)"
    );
    assert_eq!(
        run_last(&mut eval, "(first (keep #(when (odd? %) %) (range 100)))"),
        "1"
    );
    assert_eq!(run_last(&mut eval, "(count (keep odd? []))"), "0");
    // Early stops inside a walking consumer (`reduced`), over each
    // input kind.
    assert_eq!(
        run_last(
            &mut eval,
            "(reduce (fn [a x] (if (> x 2) (reduced a) (conj a x))) [] (keep #(when (odd? %) %) [1 2 3 4 5]))"
        ),
        "[1]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(reduce (fn [a x] (if (> x 2) (reduced a) (conj a x))) [] (keep #(when (odd? %) %) (range 100)))"
        ),
        "[1]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(reduce (fn [a x] (if (> x 2) (reduced a) (conj a x))) [] (keep #(when (odd? %) %) (map inc (range 100))))"
        ),
        "[1]"
    );
    // An empty range, a list input (one-unit steps), and a keyword
    // fn (a general call, not a prepared one).
    assert_eq!(run_last(&mut eval, "(count (keep odd? (range 0)))"), "0");
    assert_eq!(
        run_last(&mut eval, "(count (keep #(when (odd? %) %) '(1 2 3 4)))"),
        "2"
    );
    assert_eq!(
        run_last(&mut eval, "(vec (keep :a [{:a 1} {:b 2} {:a 3}]))"),
        "[1 3]"
    );
    // A non-function fails when forced, like the stepping path.
    assert_eq!(
        uncaught(&mut eval, "(count (keep nil [1]))"),
        "java.lang.NullPointerException | Cannot invoke nil as a function"
    );
    // Calls and visits interleave chunk by chunk, as when forced.
    assert_eq!(
        run_last(
            &mut eval,
            "(let [log (atom [])] (reduce (fn [a x] (swap! log conj [:v x]) (conj a x)) [] (keep (fn [x] (swap! log conj [:c x]) (when (odd? x) x)) (range 6))) @log)"
        ),
        "[[:c 0] [:c 1] [:c 2] [:c 3] [:c 4] [:c 5] [:v 1] [:v 3] [:v 5]]"
    );
}

#[test]
fn distinct_dedupe_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(distinct [1 1 2 1 3])"), "(1 2 3)");
    assert_eq!(run_last(&mut eval, "(dedupe [1 1 2 2 1])"), "(1 2 1)");
}

#[test]
fn partition_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(partition 2 [1 2 3])"), "((1 2))");
    assert_eq!(
        run_last(&mut eval, "(partition 2 1 [1 2 3])"),
        "((1 2) (2 3))"
    );
    assert_eq!(
        run_last(&mut eval, "(partition 2 2 [0 0] [1 2 3])"),
        "((1 2) (3 0))"
    );
}

#[test]
fn partition_all_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(partition-all 2 [1 2 3])"),
        "((1 2) (3))"
    );
    assert_eq!(
        run_last(&mut eval, "(partition-all 2 1 [1 2 3])"),
        "((1 2) (2 3) (3))"
    );
}

#[test]
fn partition_by_take_nth_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(partition-by odd? [1 3 2 4 5])"),
        "((1 3) (2 4) (5))"
    );
    assert_eq!(run_last(&mut eval, "(take-nth 2 [1 2 3 4 5])"), "(1 3 5)");
}

#[test]
fn reductions_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(reductions + [1 2 3])"), "(1 3 6)");
    assert_eq!(run_last(&mut eval, "(reductions + 10 [1 2])"), "(10 11 13)");
    assert_eq!(
        run_last(&mut eval, "(reductions + (reduced 9) [1 2])"),
        "(9)"
    );
}

#[test]
fn reduce_empty_rows() {
    let mut eval = boot();
    // No init over an empty coll calls `(f)`.
    assert_eq!(run_last(&mut eval, "(reduce + [])"), "0");
    assert_eq!(run_last(&mut eval, "(reduce + nil)"), "0");
}

#[test]
fn take_last_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(take-last 2 [1 2 3 4])"), "(3 4)");
    assert_eq!(run_last(&mut eval, "(take-last 5 [1 2])"), "(1 2)");
}

#[test]
fn drop_last_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(drop-last [1 2 3])"), "(1 2)");
    assert_eq!(run_last(&mut eval, "(drop-last 2 [1 2 3 4])"), "(1 2)");
}

#[test]
fn butlast_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(butlast [1 2 3])"), "(1 2)");
    assert_eq!(run_last(&mut eval, "(butlast [1])"), "nil");
    assert_eq!(run_last(&mut eval, "(butlast nil)"), "nil");
}

#[test]
fn sort_bool_rows() {
    let mut eval = boot();
    // Reversed inputs force both comparator argument orders, so the
    // direct-`true` and reversed-call arms each run at least once.
    assert_eq!(run_last(&mut eval, "(sort < [1 2])"), "(1 2)");
    assert_eq!(run_last(&mut eval, "(sort < [2 1])"), "(1 2)");
    assert_eq!(run_last(&mut eval, "(sort < [1 1])"), "(1 1)");
    assert_eq!(run_last(&mut eval, "(sort > [1 3 2])"), "(3 2 1)");
}

#[test]
fn sort_num_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(sort (fn [a b] (- a b)) [3 1 2])"),
        "(1 2 3)"
    );
    assert_eq!(
        run_last(&mut eval, "(sort (fn [a b] (- a b)) [2.5 1.5])"),
        "(1.5 2.5)"
    );
    assert_eq!(
        run_last(&mut eval, "(sort (fn [a b] (- a b)) [1.5 2.5])"),
        "(1.5 2.5)"
    );
    assert_eq!(
        run_last(&mut eval, "(sort (fn [a b] (- a b)) [1.5 1.5])"),
        "(1.5 1.5)"
    );
}

#[test]
fn sort_bad_comp_rows() {
    let mut eval = boot();
    let want = concat!(
        "java.lang.ClassCastException | ",
        "class clojure.lang.Keyword cannot be cast to class java.lang.Number ",
        "(clojure.lang.Keyword is in unnamed module of loader 'app'; ",
        "java.lang.Number is in module java.base of loader 'bootstrap')"
    );
    assert_eq!(uncaught(&mut eval, "(sort (fn [a b] :x) [2 1])"), want);
    // Three elements force a second comparison after the failure.
    assert_eq!(uncaught(&mut eval, "(sort (fn [a b] :x) [3 1 2])"), want);
}

#[test]
fn sort_by_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(sort-by count [[1 2] [1]])"),
        "([1] [1 2])"
    );
    assert_eq!(
        run_last(&mut eval, "(sort-by count > [[1] [1 2 3] [1 2]])"),
        "([1 2 3] [1 2] [1])"
    );
    assert_eq!(run_last(&mut eval, "(sort-by count [])"), "()");
}

#[test]
fn sort_default_fast_path_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(sort [3 1 2 1])"), "(1 1 2 3)");
    assert_eq!(
        run_last(&mut eval, "(sort [\"pear\" \"apple\" \"fig\"])"),
        "(\"apple\" \"fig\" \"pear\")"
    );
    assert_eq!(
        run_last(&mut eval, "(sort [[1 2] [1 1] [0 9] [1]])"),
        "([1] [0 9] [1 1] [1 2])"
    );
    assert_eq!(
        run_last(&mut eval, "(sort [[\"b\" 1] [\"a\" 2] [\"b\" 0]])"),
        "([\"a\" 2] [\"b\" 0] [\"b\" 1])"
    );
    assert_eq!(
        run_last(&mut eval, "(sort [\"b\" \"é\" \"a\"])"),
        "(\"a\" \"b\" \"é\")"
    );
    assert_eq!(run_last(&mut eval, "(sort [])"), "()");
}

#[test]
fn dorun_doall_n_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(dorun 2 [1 2 3])"), "nil");
    assert_eq!(run_last(&mut eval, "(dorun 3 [1 2])"), "nil");
    assert_eq!(run_last(&mut eval, "(dorun 0 [1 2])"), "nil");
    assert_eq!(run_last(&mut eval, "(doall 2 [1 2 3])"), "[1 2 3]");
    assert_eq!(run_last(&mut eval, "(doall 3 [1])"), "[1]");
}

#[test]
fn mapv_filterv_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(mapv inc [1 2 3])"), "[2 3 4]");
    assert_eq!(
        run_last(&mut eval, "(mapv parse-long [\"1\" \"x\" \"-3\"])"),
        "[1 nil -3]"
    );
    assert_eq!(run_last(&mut eval, "(mapv parse-long [])"), "[]");
    // Long digit strings take the checked path: a trailing
    // non-digit answers nil, and non-ASCII decimal digits restart
    // on the char-wise path.
    assert_eq!(
        run_last(&mut eval, "(parse-long \"1234567890123456789x\")"),
        "nil"
    );
    assert_eq!(
        run_last(&mut eval, "(parse-long \"٠٠٠٠٠٠٠٠٠٠٠٠٠٠٠٠٠٠١٢٣\")"),
        "123"
    );
    assert_eq!(
        uncaught(&mut eval, "(mapv parse-long [\"1\" 2])"),
        "java.lang.IllegalArgumentException | Expected string, got java.lang.Long"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(mapv parse-long (subvec [\"a\" \"1\" \"2\" \"b\"] 1 3))"
        ),
        "[1 2]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(mapv parse-long (subvec [\"a\" \"1\" \"x\" \"b\"] 1 3))"
        ),
        "[1 nil]"
    );
    assert_eq!(
        uncaught(&mut eval, "(mapv parse-long (subvec [\"a\" 1] 1 2))"),
        "java.lang.IllegalArgumentException | Expected string, got java.lang.Long"
    );
    assert_eq!(
        run_last(&mut eval, "(mapv parse-long (list \"1\" \"2\"))"),
        "[1 2]"
    );
    assert_eq!(run_last(&mut eval, "(mapv + [1 2] [10 20 30])"), "[11 22]");
    assert_eq!(run_last(&mut eval, "(filterv odd? [1 2 3 4])"), "[1 3]");
    assert_eq!(run_last(&mut eval, "(filterv pos? [])"), "[]");
    assert_eq!(run_last(&mut eval, "(filterv pos? [1 2 3])"), "[1 2 3]");
    assert_eq!(run_last(&mut eval, "(filterv #{1 2} [1 2 3])"), "[1 2]");
    assert_eq!(
        run_last(&mut eval, "(filterv seq [\"\" \"a\" nil [] [1]])"),
        "[\"a\" [1]]"
    );
    assert_eq!(
        run_last(&mut eval, "(filterv seq [(first {:a 1})])"),
        "[[:a 1]]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(doall (filter seq [\"\" \"hello\" nil [] [42]]))"
        ),
        "(\"hello\" [42])"
    );
    assert_eq!(
        run_last(&mut eval, "(doall (filter seq [(first {:a 1})]))"),
        "([:a 1])"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(doall (remove seq [\"\" \"hello\" nil [] [42]]))"
        ),
        "(\"\" nil [])"
    );
}

#[test]
fn group_by_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(get (group-by odd? [1 2 3 4]) true)"),
        "[1 3]"
    );
    assert_eq!(
        run_last(&mut eval, "(get (group-by odd? [1 2 3 4]) false)"),
        "[2 4]"
    );
    assert_eq!(run_last(&mut eval, "(group-by odd? [])"), "{}");
}

#[test]
fn frequencies_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(get (frequencies [:a :b :a]) :a)"),
        "2"
    );
    assert_eq!(
        run_last(&mut eval, "(get (frequencies [:a :b :a]) :b)"),
        "1"
    );
    assert_eq!(run_last(&mut eval, "(frequencies [])"), "{}");
}

#[test]
fn every_pred_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((every-pred odd?))"), "true");
    assert_eq!(
        run_last(&mut eval, "((every-pred odd? (fn [x] true)) 1 3)"),
        "true"
    );
    assert_eq!(
        run_last(&mut eval, "((every-pred odd? (fn [x] false)) 1)"),
        "false"
    );
    assert_eq!(run_last(&mut eval, "((every-pred odd?) 1 3 5 7)"), "true");
    assert_eq!(run_last(&mut eval, "((every-pred odd?) 1 3 5 8)"), "false");
    assert_eq!(
        run_last(
            &mut eval,
            "((every-pred odd? (fn [x] true) (fn [x] (odd? x)) (fn [x] true)) 1 3 5 7)"
        ),
        "true"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "((every-pred odd? (fn [x] true) (fn [x] (odd? x)) (fn [x] true)) 1 3 5 8)"
        ),
        "false"
    );
}

#[test]
fn some_fn_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((some-fn odd?))"), "nil");
    assert_eq!(run_last(&mut eval, "((some-fn odd?) 2 4)"), "nil");
    assert_eq!(run_last(&mut eval, "((some-fn odd?) 2 3)"), "true");
    assert_eq!(run_last(&mut eval, "((some-fn odd?) 2 4 6 7)"), "true");
    assert_eq!(run_last(&mut eval, "((some-fn odd?) 2 4 6 8)"), "nil");
    assert_eq!(
        run_last(
            &mut eval,
            "((some-fn (fn [x] false) (fn [x] false) (fn [x] false) odd?) 2 4 6 7)"
        ),
        "true"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "((some-fn (fn [x] false) (fn [x] false) (fn [x] false) odd?) 2 4 6 8)"
        ),
        "nil"
    );
}

#[test]
fn max_min_key_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(max-key count [1] [1 2] [1 2 3])"),
        "[1 2 3]"
    );
    assert_eq!(
        run_last(&mut eval, "(max-key count [1 2 3] [1] [1 2])"),
        "[1 2 3]"
    );
    assert_eq!(run_last(&mut eval, "(min-key count [1 2 3] [1])"), "[1]");
    assert_eq!(run_last(&mut eval, "(min-key count [1] [1 2])"), "[1]");
}

#[test]
fn comp_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((comp) 5)"), "5");
    assert_eq!(run_last(&mut eval, "((comp inc) 5)"), "6");
    assert_eq!(run_last(&mut eval, "((comp inc inc) 5)"), "7");
    assert_eq!(run_last(&mut eval, "((comp str +) 1 2)"), "\"3\"");
}

#[test]
fn partial_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((partial +) 1 2)"), "3");
    assert_eq!(run_last(&mut eval, "((partial + 10) 1 2)"), "13");
    assert_eq!(
        run_last(&mut eval, "((partial str \"a\" \"b\") \"c\")"),
        "\"abc\""
    );
}

#[test]
fn complement_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((complement odd?) 2)"), "true");
    assert_eq!(run_last(&mut eval, "((complement odd?) 1)"), "false");
}

#[test]
fn juxt_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((juxt inc dec) 5)"), "[6 4]");
    assert_eq!(run_last(&mut eval, "((juxt + *) 2 3)"), "[5 6]");
}

#[test]
fn constantly_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((constantly 42) 1 2 3)"), "42");
    assert_eq!(run_last(&mut eval, "((constantly nil))"), "nil");
}

#[test]
fn fnil_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((fnil vector :a :b) nil 2)"), "[:a 2]");
    assert_eq!(run_last(&mut eval, "((fnil vector :a :b) 1 2)"), "[1 2]");
    assert_eq!(
        uncaught(&mut eval, "((fnil vector :a :b))"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/fnil"
    );
}

#[test]
fn some_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(some odd? [2 4 5 6])"), "true");
    assert_eq!(run_last(&mut eval, "(some odd? [2 4])"), "nil");
    assert_eq!(run_last(&mut eval, "(some :a [{:a 1} {:b 2}])"), "1");
    assert_eq!(run_last(&mut eval, "(some :c [{:a 1} {:b 2}])"), "nil");
    assert_eq!(run_last(&mut eval, "(some :a [:foo {:a 2}])"), "2");
    assert_eq!(
        run_last(&mut eval, "(some :a (subvec [1 2 {:a 3} 4] 1 3))"),
        "3"
    );
    assert_eq!(
        run_last(&mut eval, "(some :a [{:a false} #{:b} #{:a}])"),
        ":a"
    );
}

#[test]
fn indexed_peek_uses_live_roots_and_preserves_errors() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            r#"(let [v [10 20 30] f (fn [s] (nth v (peek s)))]
                 [(f [0 1]) (f '(2 0))
                  (with-redefs [peek (fn [_] 0)] (f [1]))
                  (with-redefs [nth (fn [_ i] i)] (f [1]))
                  (f [2]) (try (f [10]) (catch IndexOutOfBoundsException _ :miss))])"#
        ),
        "[20 30 10 1 30 :miss]"
    );
}

#[test]
fn map_walk_keeps_entry_types_and_seq_order() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            r#"(let [calls (atom [])
                     m (sorted-map 3 :c 1 false 2 :b)
                     hit (some (fn [[k v :as e]] (swap! calls conj k) (when v e)) m)]
                 [@calls (map-entry? hit) (key hit) (val hit)
                  (identical? hit (find m 2)) (some identity {})])"#
        ),
        "[[1 2] true 2 :b false nil]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            r#"(every? (fn [m] (let [keys (atom [])]
                                (some (fn [e] (swap! keys conj (key e)) nil) m)
                                (= @keys (mapv key (seq m)))))
                       [{:c 1 :a 2 :b 3} (zipmap (range 20) (range 20))
                        (sorted-map-by > 1 :a 2 :b)])"#
        ),
        "true"
    );
}

#[test]
fn not_any_every_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(not-any? odd? [2 4])"), "true");
    assert_eq!(run_last(&mut eval, "(not-any? odd? [2 3])"), "false");
    assert_eq!(run_last(&mut eval, "(not-every? odd? [1 3])"), "false");
    assert_eq!(run_last(&mut eval, "(not-every? odd? [1 2])"), "true");
}

#[test]
fn seq_names_reader_value_classes() {
    // Oracle O2: the `ISeq` error names the JVM class.
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(seq #\"x\")"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.util.regex.Pattern"
    );
}

#[test]
fn core_r4_take_counts() {
    let mut eval = boot();
    // `NaN` takes nothing; infinities take everything-or-nothing.
    assert_eq!(run_last(&mut eval, "(doall (take ##NaN [1]))"), "()");
    assert_eq!(run_last(&mut eval, "(doall (take ##Inf [1 2]))"), "(1 2)");
    assert_eq!(run_last(&mut eval, "(doall (take ##-Inf [1]))"), "()");
    // nil is the numbers NPE; non-numbers fail to `Number`.
    assert_eq!(
        uncaught(&mut eval, "(doall (take nil [1]))"),
        "java.lang.NullPointerException | Cannot invoke \"Object.getClass()\" because \"x\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(doall (take \"s\" [1]))"),
        "java.lang.ClassCastException | class java.lang.String cannot be cast to class java.lang.Number (java.lang.String and java.lang.Number are in module java.base of loader 'bootstrap')"
    );
}

#[test]
fn core_r4_repeat_counts() {
    let mut eval = boot();
    // Doubles truncate (`intValue`); `NaN` is zero items.
    assert_eq!(run_last(&mut eval, "(doall (repeat 2.5 :a))"), "(:a :a)");
    assert_eq!(run_last(&mut eval, "(doall (repeat ##NaN :a))"), "()");
    // nil trips the `Repeat.create` `doubleValue` NPE; the rest
    // fails to `Number`.
    assert_eq!(
        uncaught(&mut eval, "(doall (repeat nil :a))"),
        "java.lang.NullPointerException | Cannot invoke \"java.lang.Number.doubleValue()\" because \"x\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(doall (repeat \"s\" :a))"),
        "java.lang.ClassCastException | class java.lang.String cannot be cast to class java.lang.Number (java.lang.String and java.lang.Number are in module java.base of loader 'bootstrap')"
    );
    // Out-of-`long` doubles fail the range check (E9; oracle: IAE).
    for (src, msg) in [
        (
            "(take 3 (repeat ##Inf :a))",
            "Value out of range for long: Infinity",
        ),
        (
            "(take 3 (repeat ##-Inf :a))",
            "Value out of range for long: -Infinity",
        ),
        ("(repeat 1e300 :a)", "Value out of range for long: 1.0E300"),
    ] {
        assert_eq!(
            uncaught(&mut eval, src),
            format!("java.lang.IllegalArgumentException | {msg}"),
            "{src}"
        );
    }
}

#[test]
fn core_r4_reduced_rows() {
    let mut eval = boot();
    // Print shape (id is nondeterministic; prefix+suffix pinned).
    let s = run_last(&mut eval, "(pr-str (reduced 1))");
    assert!(s.starts_with("\"#object[clojure.lang.Reduced 0x"), "{s}");
    assert!(s.contains("clojure.lang.Reduced@"), "{s}");
    // Identity equality through `=`.
    assert_eq!(run_last(&mut eval, "(let [r (reduced 1)] (= r r))"), "true");
    assert_eq!(run_last(&mut eval, "(= (reduced 1) (reduced 1))"), "false");
    // Identity hashing through 3-arg `distinct?` (2-arg never hashes).
    assert_eq!(
        run_last(&mut eval, "(distinct? (reduced 1) (reduced 2) :x)"),
        "true"
    );
}

#[test]
fn invoke_non_fn_extension_is_cast_error() {
    let mut eval = boot();
    // Ranges are not `IFn` (short cast format).
    assert_eq!(
        uncaught(&mut eval, "((range 3) 0)"),
        "java.lang.ClassCastException | Cannot cast clojure.lang.LongRange to clojure.lang.IFn"
    );
}

/// T1200 D1 (red first): stateless transducer builders. Oracle
/// `docs/spec/t1200/probes/xform.out`: `map-*`, `filter-step-*`,
/// `remove-step`, `keep-step-*`, `map-indexed-step`,
/// `interpose-step`, `mapcat-step`, `cat-*`.
#[test]
fn xform_builders_stateless_rows() {
    let mut eval = boot();
    // `map`: init/complete/step (`map-init`, `map-complete`, `map-step`).
    assert_eq!(run_last(&mut eval, "(((map inc) +))"), "0");
    assert_eq!(run_last(&mut eval, "(((map inc) +) 0)"), "0");
    assert_eq!(run_last(&mut eval, "(((map inc) +) 0 5)"), "6");
    // `filter`/`remove` (`filter-step-t/f`, `remove-step`).
    assert_eq!(run_last(&mut eval, "(((filter odd?) +) 0 5)"), "5");
    assert_eq!(run_last(&mut eval, "(((filter odd?) +) 0 4)"), "0");
    assert_eq!(run_last(&mut eval, "(((remove odd?) +) 0 5)"), "0");
    // `keep`/`keep-indexed` (`keep-step-nil/v`, `keep-indexed-step`).
    assert_eq!(
        run_last(&mut eval, "(((keep #(when (odd? %) %)) +) 0 4)"),
        "0"
    );
    assert_eq!(
        run_last(&mut eval, "(((keep #(when (odd? %) %)) +) 0 5)"),
        "5"
    );
    assert_eq!(
        run_last(&mut eval, "(((keep-indexed #(when (odd? %2) %2)) +) 0 5)"),
        "5"
    );
    // `map-indexed` (`map-indexed-step`).
    assert_eq!(
        run_last(&mut eval, "(((map-indexed vector) conj) [] 5)"),
        "[[0 5]]"
    );
    // `interpose`/`mapcat`/`cat` live in `xform_builders_composite_rows`
    // (stateful single steps).
}

/// T1200 D1 (red first): `interpose`/`mapcat`/`cat` single steps
/// (`interpose-step` first call, `mapcat-step`, `cat-*`).
#[test]
fn xform_builders_composite_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(let [i ((interpose \\,) conj)] (i [] 5))"),
        "[5]"
    );
    // The second call on the same instance steps through the
    // separator (oracle `interpose-step`).
    assert_eq!(
        run_last(
            &mut eval,
            "(let [i ((interpose \\,) conj)] [(i [] 5) (i [] 6)])"
        ),
        "[[5] [\\, 6]]"
    );
    assert_eq!(
        run_last(&mut eval, "(((mapcat range) conj) [] 3)"),
        "[0 1 2]"
    );
    assert_eq!(run_last(&mut eval, "((cat +))"), "0");
    assert_eq!(run_last(&mut eval, "((cat +) 0)"), "0");
    assert_eq!(run_last(&mut eval, "((cat +) 0 [1 2])"), "3");
    // A downstream `Reduced` stops the inner walk (oracle
    // `cat-take1`: `(take 1)` short-circuits the first range).
    assert_eq!(
        run_last(
            &mut eval,
            "(transduce (comp (take 1) (mapcat range)) + [5 6])"
        ),
        "10"
    );
    // The other order trips inside the walked collection (oracle
    // `cat-take1b`).
    assert_eq!(
        run_last(
            &mut eval,
            "(transduce (comp (mapcat range) (take 1)) + [5 6])"
        ),
        "0"
    );
    // A `Reduced` separator step propagates untouched (oracle
    // `ipo-take`: the shared `(take 1)` window is spent).
    assert_eq!(
        run_last(
            &mut eval,
            "(let [t ((take 1) +) i ((interpose \\,) t)] [(reduced? (i 0 5)) (reduced? (i 0 6))])"
        ),
        "[true true]"
    );
}

/// T1200 D1 (red first): stateful builders, one fresh instance per
/// assertion (the oracle shares one instance across calls, so its
/// vectors differ; per-call values here match single steps).
/// Oracle: `take-step`, `drop-step`, `take-while-step`,
/// `drop-while-step`, `take-nth-step`, `distinct-step`,
/// `dedupe-step`.
#[test]
fn xform_builders_stateful_rows() {
    let mut eval = boot();
    // `take`: open window passes, exhaustion wraps `Reduced`.
    assert_eq!(run_last(&mut eval, "(let [t ((take 2) +)] (t 0 5))"), "5");
    assert_eq!(
        run_last(&mut eval, "(reduced? (let [t ((take 2) +)] (t (t 0 5) 6)))"),
        "true"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(unreduced (let [t ((take 2) +)] (t (t 0 5) 6)))"
        ),
        "11"
    );
    // An exhausted window returns the result untouched (still
    // `Reduced` through the spent check; oracle `take-step`'s
    // third call returns the accumulator as-is).
    assert_eq!(
        run_last(&mut eval, "(reduced? (let [t ((take 0) +)] (t 99 5)))"),
        "true"
    );
    assert_eq!(
        run_last(&mut eval, "(unreduced (let [t ((take 0) +)] (t 99 5)))"),
        "99"
    );
    // `drop`: skipped inputs leave the result alone (3-deep reaches
    // the pass-through transition).
    assert_eq!(run_last(&mut eval, "(let [d ((drop 2) +)] (d 0 5))"), "0");
    assert_eq!(
        run_last(&mut eval, "(let [d ((drop 2) +)] (d (d (d 0 5) 6) 7))"),
        "7"
    );
    // `take-while`: trip wraps `Reduced`.
    assert_eq!(
        run_last(&mut eval, "(let [t ((take-while odd?) +)] (t 0 5))"),
        "5"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(reduced? (let [t ((take-while odd?) +)] (t 0 4)))"
        ),
        "true"
    );
    // `drop-while`: dropping keeps the result, passing reduces.
    assert_eq!(
        run_last(&mut eval, "(let [d ((drop-while odd?) +)] (d 0 5))"),
        "0"
    );
    assert_eq!(
        run_last(&mut eval, "(let [d ((drop-while odd?) +)] (d 0 4))"),
        "4"
    );
    // One instance across the transition: drop, trip, then pass
    // with the latch already clear (oracle `dw-multi`).
    assert_eq!(
        run_last(
            &mut eval,
            "(let [d ((drop-while odd?) +)] [(d 0 5) (d 0 4) (d 0 6)])"
        ),
        "[0 4 6]"
    );
    // `take-nth`: every nth input reduces.
    assert_eq!(
        run_last(&mut eval, "(let [t ((take-nth 2) +)] (t 0 5))"),
        "5"
    );
    assert_eq!(
        run_last(&mut eval, "(let [t ((take-nth 2) +)] (t (t 0 5) 6))"),
        "5"
    );
    // `distinct`/`dedupe` share the oracle's call pattern verbatim.
    assert_eq!(
        run_last(
            &mut eval,
            "(let [d ((distinct) +)] [(d 0 5) (d 0 5) (d 0 7)])"
        ),
        "[5 0 7]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [d ((dedupe) +)] [(d 0 5) (d 0 5) (d 0 7)])"
        ),
        "[5 0 7]"
    );
}

/// T1200 D1: every builder's init (`(xf +)` → `(+)` → `0`) and
/// completion (`(xf 0)` → `(+ 0)` → `0`) arms, one fresh instance
/// per row. `map`/`cat` init+complete already live in their own
/// rows; `halt-when` init calls `(rf)`, completion without a
/// `::halt` marker calls `(rf result)`.
#[test]
fn xform_init_complete_rows() {
    let mut eval = boot();
    for src in [
        "(((filter odd?) +))",
        "(((remove odd?) +))",
        "(((keep identity) +))",
        "(((keep-indexed vector) +))",
        "(((map-indexed vector) +))",
        "(((take 2) +))",
        "(((drop 2) +))",
        "(((take-while odd?) +))",
        "(((drop-while odd?) +))",
        "(((take-nth 2) +))",
        "(((distinct) +))",
        "(((dedupe) +))",
        "(((interpose \\,) +))",
        "(((mapcat range) +))",
        "(((halt-when odd?) +))",
    ] {
        assert_eq!(run_last(&mut eval, src), "0", "{src}");
    }
    for src in [
        "(((filter odd?) +) 0)",
        "(((remove odd?) +) 0)",
        "(((keep identity) +) 0)",
        "(((keep-indexed vector) +) 0)",
        "(((map-indexed vector) +) 0)",
        "(((take 2) +) 0)",
        "(((drop 2) +) 0)",
        "(((take-while odd?) +) 0)",
        "(((drop-while odd?) +) 0)",
        "(((take-nth 2) +) 0)",
        "(((distinct) +) 0)",
        "(((dedupe) +) 0)",
        "(((interpose \\,) +) 0)",
        "(((mapcat range) +) 0)",
        "(((halt-when odd?) +) 0)",
    ] {
        assert_eq!(run_last(&mut eval, src), "0", "{src}");
    }
}

/// T1200 D1 (red first): `completing` 1/2-arg (`completing-*`).
#[test]
fn completing_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "((completing +))"), "0");
    assert_eq!(run_last(&mut eval, "((completing +) 5)"), "5");
    assert_eq!(run_last(&mut eval, "((completing +) 5 6)"), "11");
    assert_eq!(run_last(&mut eval, "((completing + str) 5)"), "\"5\"");
    // Only `map` takes extra step inputs; every other stepping fn
    // rejects them (only `map` has the N-ary arm in `core.clj`).
    for (src, display) in [
        ("(((filter odd?) +) 0 1 2)", "filter"),
        ("(((remove odd?) +) 0 1 2)", "remove"),
        ("(((keep identity) +) 0 1 2)", "keep"),
        ("(((keep-indexed vector) +) 0 1 2)", "keep-indexed"),
        ("(((map-indexed vector) +) 0 1 2)", "map-indexed"),
        ("(((take 2) +) 0 1 2)", "take"),
        ("(((drop 2) +) 0 1 2)", "drop"),
        ("(((take-while odd?) +) 0 1 2)", "take-while"),
        ("(((drop-while odd?) +) 0 1 2)", "drop-while"),
        ("(((take-nth 2) +) 0 1 2)", "take-nth"),
        ("(((distinct) +) 0 1 2)", "distinct"),
        ("(((dedupe) +) 0 1 2)", "dedupe"),
        ("(((interpose \\,) +) 0 1 2)", "interpose"),
        ("(((halt-when odd?) +) 0 1 2)", "halt-when"),
        ("((completing +) 1 2 3)", "completing"),
        ("((cat +) 0 [1] :extra)", "cat"),
    ] {
        assert_eq!(
            uncaught(&mut eval, src),
            format!(
                "clojure.lang.ArityException | Wrong number of args (3) passed to: clojure.core/{display}$fn"
            ),
            "{src}"
        );
    }
    // Public-arity errors keep the public display (oracle
    // `sequence-0`, `transduce-2arg`, `cat-0arg`).
    for (src, want, n) in [
        ("(sequence)", "clojure.core/sequence", 0),
        ("(transduce + [1])", "clojure.core/transduce", 2),
        ("(cat)", "clojure.core/cat", 0),
        ("(halt-when)", "clojure.core/halt-when", 0),
        ("(completing)", "clojure.core/completing", 0),
    ] {
        assert_eq!(
            uncaught(&mut eval, src),
            format!("clojure.lang.ArityException | Wrong number of args ({n}) passed to: {want}"),
            "{src}"
        );
    }
}

/// T1200 D1 (red first): `transduce` (`sum*`, `err-*`).
#[test]
fn transduce_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(transduce (comp (map inc) (filter odd?)) + (range 10))"
        ),
        "25"
    );
    assert_eq!(
        run_last(&mut eval, "(transduce (map inc) + 100 [1 2 3])"),
        "109"
    );
    assert_eq!(run_last(&mut eval, "(transduce (map inc) + [1 2 3])"), "9");
    // Bad xform callee: the call-site cast, JVM-verbatim through
    // `call_checked` (`err-bad-xform`).
    assert_eq!(
        uncaught(&mut eval, "(transduce 5 + [1 2 3])"),
        "java.lang.ClassCastException | class java.lang.Long cannot be cast to class clojure.lang.IFn (java.lang.Long is in module java.base of loader 'bootstrap'; clojure.lang.IFn is in unnamed module of loader 'app')"
    );
    // Non-seqable input: the ISeq error (`err-noncoll`).
    assert_eq!(
        uncaught(&mut eval, "(transduce (map inc) + 5)"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.lang.Long"
    );
    // A bad reducing fn only surfaces if the reduction calls it
    // (`err-completing-badf` never calls `f`).
    assert_eq!(run_last(&mut eval, "(transduce (completing 5) + [1])"), "1");
    // Empty input skips the walk and completes the init.
    assert_eq!(run_last(&mut eval, "(transduce (map inc) + [])"), "0");
    assert_eq!(run_last(&mut eval, "(into [] (map inc) [])"), "[]");
}

/// T1200 D1 (red first): `halt-when` (`halt*`).
#[test]
fn halt_when_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(transduce (halt-when #(> % 5)) conj [] (range))"
        ),
        "6"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(transduce (halt-when #(> % 5) (fn [r i] (conj r :halted))) conj [] (range))"
        ),
        "[0 1 2 3 4 5 :halted]"
    );
    assert_eq!(
        run_last(&mut eval, "(transduce (halt-when #(> % 5)) + 0 (range))"),
        "6"
    );
    // Init delegates to `rf`.
    assert_eq!(
        run_last(&mut eval, "(let [h ((halt-when odd?) +)] (h))"),
        "0"
    );
    // Step trips with `{::halt input}` (`halt-step`).
    assert_eq!(
        run_last(&mut eval, "(let [h ((halt-when odd?) +)] (h 0 4))"),
        "4"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(reduced? (let [h ((halt-when odd?) +)] (h 0 5)))"
        ),
        "true"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(unreduced (let [h ((halt-when odd?) +)] (h 0 5)))"
        ),
        "#:clojure.core{:halt 5}"
    );
    // Completion unwraps user maps carrying `::halt`
    // (`halt-complete-plain`, `halt-complete-usermap`).
    assert_eq!(
        run_last(&mut eval, "(let [h ((halt-when odd?) +)] (h 7))"),
        "7"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [h ((halt-when odd?) +)] (h {:clojure.core/halt 9, :other 1}))"
        ),
        "9"
    );
    // A map without `::halt` completes through `rf` untouched.
    assert_eq!(
        run_last(
            &mut eval,
            "(let [h ((halt-when odd?) conj)] (h {:other 1}))"
        ),
        "{:other 1}"
    );
}

/// T1200 D1 (red first): reduced helpers (`ensure*`, `unreduced`).
/// `preserving-reduced` is private: unresolvable unqualified
/// (`resolve-preserving`, `preserving-unqualified`), resolvable
/// qualified; cross-ns calls take the port's shared private-call
/// error (documented; the JVM raises `CompilerException` there).
#[test]
fn reduced_helpers_rows() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(reduced? (ensure-reduced 5))"), "true");
    assert_eq!(run_last(&mut eval, "(unreduced (ensure-reduced 5))"), "5");
    assert_eq!(run_last(&mut eval, "(unreduced 5)"), "5");
    // An already-`Reduced` value passes through untouched (oracle
    // `ensure-r2`).
    assert_eq!(
        run_last(&mut eval, "(unreduced (ensure-reduced (reduced 5)))"),
        "5"
    );
    assert_eq!(run_last(&mut eval, "(resolve 'preserving-reduced)"), "nil");
    assert_eq!(
        run_last(
            &mut eval,
            "(some? (resolve 'clojure.core/preserving-reduced))"
        ),
        "true"
    );
    assert_eq!(
        compile_chain(&mut eval, "(preserving-reduced +)"),
        vec![
            "Syntax error compiling at (user:1:1).".to_owned(),
            "java.lang.RuntimeException | Unable to resolve symbol: preserving-reduced in this context"
                .to_owned(),
        ]
    );
    assert_eq!(
        compile_chain(&mut eval, "((clojure.core/preserving-reduced +) 5 6)"),
        vec![
            "Syntax error compiling clojure.core/preserving-reduced at (user:1:2).".to_owned(),
            "java.lang.IllegalStateException | var: #'clojure.core/preserving-reduced is not public"
                .to_owned(),
        ]
    );
}

/// T1200 D1 (red first): `sequence`/`eduction`/`into`-xform
/// (`into-xf`, `eduction-*`, `sequence-take`, `err-into-xf-nonseq`,
/// `err-seq-nonseq`).
#[test]
fn sequence_eduction_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(into [] (map inc) [1 2 3])"),
        "[2 3 4]"
    );
    assert_eq!(
        run_last(&mut eval, "(into [] (halt-when odd?) [1 2 3])"),
        "1"
    );
    // A non-editable target reduces with plain `conj` (oracle
    // `into-list`: conj prepends onto a list).
    assert_eq!(run_last(&mut eval, "(into () (map inc) [1 2])"), "(3 2)");
    // Transient-of-transient takes the pre-existing transient cast
    // (oracle `into-to-transient`; the JVM targets
    // `IPersistentCollection` there — the difference lives in the
    // shared transient cast, out of D1 scope).
    assert_eq!(
        uncaught(&mut eval, "(into (transient []) (map inc) [1 2])"),
        "java.lang.ClassCastException | class clojure.lang.PersistentVector$TransientVector cannot be cast to class clojure.lang.IEditableCollection (clojure.lang.PersistentVector$TransientVector and clojure.lang.IEditableCollection are in unnamed module of loader 'app')"
    );
    assert_eq!(
        run_last(&mut eval, "(reduce + 0 (eduction (map inc) [1 2 3]))"),
        "9"
    );
    // Every use re-applies the transducer, so stateful xforms start
    // fresh per use (oracles `edu-reuse`, `edu-seq2`).
    assert_eq!(
        run_last(
            &mut eval,
            "(let [e (eduction (take 1) [1 2])] [(reduce + 0 e) (reduce + 0 e)])"
        ),
        "[1 1]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [e (eduction (take 1) [1 2])] [(seq e) (seq e)])"
        ),
        "[(1) (1)]"
    );
    // `into` reduces an eduction source through the plain seq path
    // (oracle `into-edu`).
    assert_eq!(
        run_last(&mut eval, "(into [] (map inc) (eduction (take 2) [1 2 3]))"),
        "[2 3]"
    );
    // 2-arg `reduce` over an eduction takes the `Map$Entry`-style
    // cast the JVM hits (`eduction-reduce2`).
    assert_eq!(
        uncaught(&mut eval, "(reduce + (eduction (map inc) [1 2 3]))"),
        "java.lang.ClassCastException | Cannot cast clojure.core.Eduction to clojure.lang.IReduce"
    );
    assert_eq!(
        run_last(&mut eval, "(seq (eduction (map inc) [1 2 3]))"),
        "(2 3 4)"
    );
    // A single collection educes through `identity` (oracle
    // `edu-1arg`).
    assert_eq!(run_last(&mut eval, "(seq (eduction [1 2]))"), "(1 2)");
    // `take` uses `ensure-reduced`: an already-`Reduced` inner
    // result (a nested tripper below, window spent) propagates
    // single-wrapped (oracles `take1-inner1`,
    // `seq-take1-inner1`, `take2-inner1`, `seq-take2-inner1`,
    // `seq-cat-take1`, `seq-cat-take1b`).
    assert_eq!(
        run_last(
            &mut eval,
            "(transduce (comp (take 1) (mapcat range) (take 1)) + [5 6])"
        ),
        "0"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(sequence (comp (take 1) (mapcat range) (take 1)) [5 6])"
        ),
        "(0)"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(transduce (comp (take 2) (mapcat range) (take 1)) + [5 6])"
        ),
        "0"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(sequence (comp (take 2) (mapcat range) (take 1)) [5 6])"
        ),
        "(0)"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (comp (mapcat range) (take 1)) [5 6])"),
        "(0)"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (comp (take 1) (mapcat range)) [5 6])"),
        "(0 1 2 3 4)"
    );
    assert_eq!(
        run_last(&mut eval, "(take 3 (sequence (map inc) (range)))"),
        "(1 2 3)"
    );
    // Stateful transducers keep one instance across the 32-item
    // chunk boundary (oracle `seq-take40`: a per-chunk reset would
    // realize all 100).
    assert_eq!(
        run_last(&mut eval, "(count (sequence (take 40) (range 100)))"),
        "40"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (map +) [1 2] [3 4])"),
        "(4 6)"
    );
    // Every `check_seqable` arm, behaviorally (lazy, range,
    // repeat, cycle, iterate, keys/vals views, subvec, eduction;
    // fns and `Reduced` take the eager ISeq error).
    assert_eq!(
        run_last(&mut eval, "(sequence (map inc) (map inc [1 2]))"),
        "(3 4)"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (map inc) (repeat 2 5))"),
        "(6 6)"
    );
    assert_eq!(
        run_last(&mut eval, "(take 2 (sequence (map inc) (cycle [7])))"),
        "(8 8)"
    );
    assert_eq!(
        run_last(&mut eval, "(take 2 (sequence (map inc) (iterate inc 1)))"),
        "(2 3)"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (map identity) (keys {:a 1}))"),
        "(:a)"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (map identity) (vals {:a 1}))"),
        "(1)"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (map inc) (subvec [1 2 3] 1))"),
        "(3 4)"
    );
    assert_eq!(
        run_last(&mut eval, "(sequence (map inc) (eduction (map inc) [1]))"),
        "(3)"
    );
    assert_eq!(
        uncaught(&mut eval, "(sequence (map inc) +)"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: clojure.core$_PLUS_"
    );
    assert_eq!(
        uncaught(&mut eval, "(sequence (map inc) (reduced [1]))"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: clojure.lang.Reduced"
    );
    assert_eq!(
        uncaught(&mut eval, "(into [] (map inc) 5)"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.lang.Long"
    );
    assert_eq!(
        uncaught(&mut eval, "(sequence (map inc) 5)"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.lang.Long"
    );
    assert_eq!(
        uncaught(&mut eval, "(seq (eduction (map inc) 5))"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.lang.Long"
    );
    // One-arg `sequence` nil-puns; transducers stop the walk.
    assert_eq!(run_last(&mut eval, "(sequence nil)"), "()");
    assert_eq!(run_last(&mut eval, "(sequence [1 2])"), "(1 2)");
    assert_eq!(run_last(&mut eval, "(sequence (take 2) [1 2 3])"), "(1 2)");
    assert_eq!(
        run_last(&mut eval, "(sequence (halt-when odd?) [1 2 3])"),
        "()"
    );
    // Eduction values: opaque print (identity, like `Reduced`),
    // identity equality, usable as map keys.
    assert!(run_last(&mut eval, "(eduction (map inc) [1])").contains("clojure.core.Eduction@"),);
    assert_eq!(
        run_last(&mut eval, "(let [e (eduction (map inc) [1])] (= e e))"),
        "true"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [e (eduction (map inc) [1])] (get {e 1} e))"
        ),
        "1"
    );
    // Zero-arg `eduction` is a valid (empty) value.
    assert_eq!(run_last(&mut eval, "(some? (eduction))"), "true");
    // Editable `to` reduces through `conj!`/`persistent!` (the
    // transient-of-transient throw above proves the `(transient
    // to)` call runs even for transient input, like the JVM).
    assert_eq!(run_last(&mut eval, "(into [1] (map inc) [2])"), "[1 3]");
    assert_eq!(
        run_last(&mut eval, "(into {} (map (fn [[k v]] [k (inc v)])) {:a 1})"),
        "{:a 2}"
    );
}

/// Sorted targets are not editable: 3-arg `into` transduces with
/// plain `conj` (JVM oracle: `(into (sorted-set) (map inc) [3 1])`
/// is `#{2 4}`, never a transient cast).
#[test]
fn into_xform_sorted_targets_201() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(into (sorted-set) (map inc) [3 1])"),
        "#{2 4}"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(into (sorted-map) (map (fn [[k v]] [k (inc v)])) {:a 1})"
        ),
        "{:a 2}"
    );
    // Editable targets keep the transient fast path.
    assert_eq!(run_last(&mut eval, "(into #{1} (map inc) [2])"), "#{1 3}");
}

#[test]
fn take_chain_drop_500k_201() {
    // A walked 500K lazy chain with the head held (the `nth` arg)
    // must clean up without overflowing the stack: each forced
    // cell's tail used to drop recursively (8MB stack gone at
    // ~500K cells); `PendingSeq::drop` now unwinds sole-owned
    // successor cells iteratively.
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(nth (take 500000 (range 500001)) 499999)"),
        "499999"
    );
}

#[test]
fn concat_many_inputs_order_201() {
    // `(apply concat buckets)` over thousands of inputs (recipes
    // `string_function_calculation` funnels tens of thousands of
    // buckets through one): order survives, empties vanish.
    // (Stepping used to `Vec::remove(0)` each exhausted input —
    // O(n^2) over the buckets — and now pops a deque front.)
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(vec (apply concat (conj (vec (repeat 2000 [])) [7])))",
        ),
        "[7]"
    );
    assert_eq!(
        run_last(&mut eval, "(vec (apply concat [[1] [] [2] [] [3]]))"),
        "[1 2 3]"
    );
    let want = format!(
        "[{}]",
        (0..2000)
            .map(|i: i32| i.to_string())
            .collect::<Vec<_>>()
            .join(" ")
    );
    assert_eq!(
        run_last(&mut eval, "(vec (apply concat (map vector (range 2000))))"),
        want
    );
}

#[test]
fn t73_next_nil_puns_spent_repeats() {
    // Torture #73 finding 6: `next` of an exhausted repeat is nil
    // (like the JVM), so `get-in` down a repeat path terminates.
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(nil? (next (repeat 1 0)))"), "true");
    assert_eq!(
        run_last(&mut eval, "(get-in [[[:leaf]]] (repeat 3 0))"),
        ":leaf"
    );
}

/// #227: `mapv`/`filterv` stream through a packed transient (no
/// intermediate `Vec<Value>`) with identical answers — all-int,
/// mixed (mid-stream unpack), empty, and throwing fns.
#[test]
fn mapv_filterv_packed_streaming_227() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(let [v (mapv #(* % %) (range 1000))] [(count v) (nth v 999)])"
        ),
        "[1000 998001]"
    );
    assert_eq!(
        run_last(&mut eval, "(mapv #(if (odd? %) :odd %) (range 6))"),
        "[0 :odd 2 :odd 4 :odd]"
    );
    assert_eq!(run_last(&mut eval, "(mapv inc [])"), "[]");
    assert_eq!(
        run_last(
            &mut eval,
            "(let [w (filterv even? (range 1000))] [(count w) (nth w 0) (nth w 499)])"
        ),
        "[500 0 998]"
    );
    assert_eq!(run_last(&mut eval, "(filterv odd? [2 4])"), "[]");
    assert_eq!(run_last(&mut eval, "(filterv some? [1 nil 2])"), "[1 2]");
    // A throwing fn surfaces mid-stream, like the old collect.
    assert_eq!(
        uncaught(
            &mut eval,
            "(mapv (fn [x] (throw (ex-info \"boom\" {}))) [1 2])"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(reduce (fn [a x] (throw (ex-info \"bap\" {}))) 0 [1 2])"
        ),
        "clojure.lang.ExceptionInfo | bap"
    );
}

#[test]
fn reduce_long_products_uses_vector_windows_and_preserves_fallbacks() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            r#"[(reduce + (map * (subvec [90 2 3 80] 1 3) [5 7 11]))
                (reduce + 4 (map * [2 3] (subvec [0 5] 1)))
                (reduce + (map * [] [3]))
                (reduce + 0.5 (map * [2] [3]))
                (reduce +' (map *' [9223372036854775807] [2]))
                (let [xs (map * [2] [3])] [(reduce + xs) (realized? xs) (first xs)])
                (reduce + (map (fn [a b] (+ a b)) [2] [3]))
                (reduce + (map - [2] [3]))]"#,
        ),
        "[31 14 0 6.5 18446744073709551614N [6 true 6] 5 -1]"
    );
    assert!(
        uncaught(&mut eval, "(reduce + (map * [9223372036854775807] [2]))")
            .starts_with("java.lang.ArithmeticException")
    );
    assert!(
        uncaught(&mut eval, "(reduce + 1 (map * [9223372036854775807] [1]))")
            .starts_with("java.lang.ArithmeticException")
    );
}

#[test]
fn mapv_static_parsers_keep_errors_and_redefinitions() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            r#"[(mapv #(Long/parseLong %) ["+1" "-2" "٣"])
                (mapv #(Integer/parseInt %) (subvec ["ignore" "3" "4"] 1))
                (mapv #(Double/parseDouble %) ["1.25" "2e1"])
                (mapv #(Long/parseLong %) [])
                (mapv #(Long/parseLong %) '("1" "2"))
                (mapv #(Long/parseLong % 16) ["a"])]"#,
        ),
        "[[1 -2 3] [3 4] [1.25 20.0] [] [1 2] [10]]"
    );
    for src in [
        r#"(mapv #(Long/parseLong %) ["1" "bad"])"#,
        r#"(mapv #(Integer/parseInt %) ["2147483648"])"#,
        r#"(mapv #(Double/parseDouble %) ["bad"])"#,
    ] {
        assert!(uncaught(&mut eval, src).starts_with("java.lang.NumberFormatException"));
    }
    assert_eq!(
        run_last(
            &mut eval,
            r#"(let [parse #(Long/parseLong %)]
                (with-redefs [clojure.core/__static* (fn [c m x] x)]
                  (mapv parse ["1" "2"])))"#,
        ),
        "[\"1\" \"2\"]"
    );
}
