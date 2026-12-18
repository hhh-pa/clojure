;; Atom-vs-plain sweep over special forms and macros that consume values
;; (case, cond, if-let, loop/recur, collection builders, host constructors,
;; format) (#292). Each template uses the symbol X for the sample: the plain
;; check inlines the sample, the atom check reads @a from a local atom.

(def samples
  [0 1 127 128 1000 -128 -129 2147483647 9223372036854775807
   -9223372036854775808 1.5 0.0 -0.0 ##Inf ##NaN (float 2.5) (float ##NaN)
   \a \é (bigint 5) 1/2 1.5M])

(def templates
  '[(case X 1000 :hit :miss)
    (case X 127 :c1 -128 :c2 1000 :hit :miss)
    (case X :k :kw 1000 :hit 2147483647 :big :miss)
    (case X \é :c :miss)
    (case X 1.5 :d :miss)
    (condp = X 1000 :hit :miss)
    (cond (= X 1000) :a :else :b)
    (if-let [v X] [:t v] :none)
    (if-some [v X] [:t v] :none)
    (let [v X] (+ v 1))
    (loop [i X acc 0] (if (< acc 3) (recur (inc i) (inc acc)) i))
    (reduce + [X X])
    (into [] [X])
    (vec [X])
    (set [X])
    (hash-set X)
    (hash-map X 1)
    (sorted-set X 3)
    (vector X)
    (list X)
    (conj [] X)
    (cons X [])
    (assoc {} :k X)
    (update {:a 1} :a + X)
    (let [r (atom 0)] (doseq [i [X]] (swap! r + i)) @r)
    (let [r (atom 0)] (dotimes [i 3] (swap! r + X)) @r)
    (for [i [1 2]] (+ i X))
    (str X)
    (format "%s" X)
    (pr-str X)
    (print-str X)
    (subs "abcdef" X)
    (sort [X 3 1000])
    (sort-by identity [X 1])
    (max X 1)
    (get {1000 :x} X)
    (get-in {1000 {:a 1}} [X :a])
    (contains? {X 1} 1000)
    (contains? #{1000} X)
    (apply + [X X])
    (instance? Long X)
    (class X)
    (letfn [(f [n] (* n 2))] (f X))
    (let [f (fn [a] (+ a 1))] (f X))
    (map inc [X])
    (filter pos? [X])
    (first [X])
    (last [X 1])
    (nth [X] 0)
    (second [1 X])
    (volatile! X)
    (Long. X)
    (Double. X)
    (= X 1000)
    (== X 1000)
    (compare X 1000)
    (hash X)
    (not= X 1000)
    (boolean X)
    (if X :truthy :falsy)
    (and X :yes)
    (or nil X)
    (when X :w)
    (when-not X :w)
    (not X)
    (some? X)
    (nil? X)
    (true? X)
    (number? X)
    (format "%d" X)
    (format "%.2f" X)
    (format "%c" X)
    (String/valueOf X)
    (Character/isDigit X)])

;; Replace the symbol X in a template with the sample.
(defn sub [form repl]
  (cond
    (= form 'X) repl
    (seq? form) (apply list (map #(sub % repl) form))
    (vector? form) (vec (map #(sub % repl) form))
    :else form))

(def result
  (sweep-summary
   (vec (for [t templates
              x samples]
          (check-one (str (pr-str t) " " (pr-str x))
                     (sub t x)
                     (list 'let ['a (list 'clojure.core/atom x)]
                           (sub t '(clojure.core/deref a))))))))
