;; A deoptimizing `nth` after a loop effect must not replay the effect.
(defn probe [t xs]
  (loop [i 0]
    (if (< i 1)
      (do
        (conj! t i)
        (recur (if (nth xs i) 1 2)))
      i)))

(let [t (transient [])]
  (println (probe t [:ok]) (persistent! t)))
