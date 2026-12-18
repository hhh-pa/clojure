;; Atom-vs-plain sweep over every public clojure.core function (#292).
;; Atom-boxing (BoxedAtomScalar) covers integers outside -128..127, Double,
;; Float and non-ASCII chars, so the samples include those, plus the unboxed
;; kinds as controls. Five call shapes per function and sample. Macros are
;; skipped: they take forms, not values.

(def samples
  [0 1 127 128 1000 -128 -129 2147483647 9223372036854775807
   -9223372036854775808 1.5 0.0 -0.0 ##Inf ##NaN (float 2.5) (float ##NaN)
   \a \é (bigint 5) 1/2 1.5M])

;; Side-effecting, nondeterministic, identity-based, unbounded, or
;; memory-hungry functions. Arrays and buffers allocate their size eagerly,
;; `seque` preallocates its queue capacity, and `while`/`dotimes` loop
;; forever on truthy samples. The print family, `exit`, and anything that
;; changes the classpath, loads code, or registers taps or handlers never run
;; in-process.
(def skip-names
  #{"atom" "agent" "ref" "delay" "promise" "future" "volatile!" "sleep" "exit"
    "shutdown-agents" "rand" "rand-int" "rand-nth" "shuffle" "random-uuid"
    "random-sample" "gensym" "newline" "flush" "print" "println" "prn" "pr"
    "printf" "print-str" "println-str" "pr-str" "spit" "slurp" "read" "read-line"
    "read-string" "load" "load-file" "load-lib" "load-reader" "load-string"
    "add-classpath" "add-tap" "remove-tap" "tap>" "release-pending-sends"
    "set-error-handler!" "set-error-mode!" "eval" "require" "use" "import" "refer"
    "in-ns" "ns" "intern" "alter-var-root" "send" "send-off" "send-via" "await"
    "await-for" "set-agent-error-handler!" "push-thread-bindings"
    "pop-thread-bindings" "thread-bound?" "with-redefs-fn" "binding" "bound-fn"
    "trampoline" "line-seq" "lines" "file-seq" "make-hierarchy" "derive"
    "underive" "ancestors" "descendants" "methods" "remove-method"
    "remove-all-methods" "add-watch" "remove-watch" "set-validator!"
    "chunk-buffer" "seque" "while" "dotimes" "vary-meta" "with-meta"
    "alter-meta!" "reset-meta!"})

(defn skip-name? [nm]
  (or (contains? skip-names nm)
      (some (fn [s] (.contains nm s))
            ["array" "range" "repeat" "cycle" "iterate" "lazy" "chunk" "agent"
             "defrecord" "deftype" "definterface" "defprotocol" "extend"])))

(def fns
  (vec (for [[nm v] (ns-publics 'clojure.core)
             :when (fn? @v)
             :when (not (:macro (meta v)))
             :when (not (skip-name? (name nm)))]
         (name nm))))

;; [label plain-form atom-form] for one function symbol and one sample.
(defn variants [sym x]
  (let [a 'a
        at (list 'clojure.core/deref a)
        atom-of (fn [body] (list 'let [a (list 'clojure.core/atom x)] body))]
    [["1-arg" (list sym x) (atom-of (list sym at))]
     ["2-arg-value-left" (list sym x 2) (atom-of (list sym at 2))]
     ["2-arg-value-right" (list sym 2 x) (atom-of (list sym 2 at))]
     ["3-arg-middle" (list sym 2 x 3) (atom-of (list sym 2 at 3))]
     ["test-1-arg" (list 'if (list sym x) :t :f)
      (atom-of (list 'if (list sym at) :t :f))]]))

(def result
  (sweep-summary
   (vec (for [nm fns
              x samples
              [label pf af] (variants (symbol nm) x)]
          (check-one (str nm " " (pr-str x) " " label) pf af)))))
