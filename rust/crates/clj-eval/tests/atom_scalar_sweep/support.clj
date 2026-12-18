;; Shared helpers for the atom-vs-plain sweeps (#292). A check runs one form
;; with a value written inline and the same form with the value read back from
;; an atom; the two printed results must agree. The Rust runner evaluates this
;; file first, then one corpus file, and asserts on the `result` it defines.

;; `clojure.main` loads scripts inside a *warn-on-reflection* frame; loading
;; clojure.string sets that var, so the in-process load needs the same frame.
(binding [*warn-on-reflection* *warn-on-reflection*]
  (require 'clojure.string))

;; Identity hashes and gensym counters differ between calls; strip them.
(defn norm [s]
  (-> s
      (clojure.string/replace #"0x[0-9a-fA-F]+" "0x")
      (clojure.string/replace #"@[0-9a-fA-F]+" "@")
      (clojure.string/replace #"loading\d+" "loading")))

(defn show [thunk]
  (try
    (let [r (thunk)]
      (norm (if (seq? r) (str "seq:" (pr-str (take 3 r))) (pr-str r))))
    (catch Throwable t
      (norm (str "THREW " (.getName (class t)) ": " (ex-message t))))))

;; One check of the plain form `pform` against the atom form `aform`. Returns
;; [mismatch-or-nil returned?]: a mismatch is [id plain-text atom-text], and
;; returned? says whether the plain form produced a value rather than a throw.
(defn check-one [id pform aform]
  (let [p (show #(eval pform))
        q (show #(eval aform))]
    [(when (not= p q) [id p q])
     (not (clojure.string/starts-with? p "THREW"))]))

;; The sweep summary over a seq of check-one results.
(defn sweep-summary [rs]
  {:checks (count rs)
   :returned (count (filter second rs))
   :mismatches (vec (keep first rs))})
