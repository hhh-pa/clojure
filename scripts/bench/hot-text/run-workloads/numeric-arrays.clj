;; A generic primitive-array dot product for interpreter hot-text training.
(defn dot-product [^doubles left ^doubles right]
  (loop [i 0 total 0.0]
    (if (< i (alength left))
      (recur (inc i) (+ total (* (aget left i) (aget right i))))
      total)))

(defn saxpy [^doubles x ^doubles y scale]
  (let [n (alength x)
        out (double-array n)]
    (loop [i 0]
      (when (< i n)
        (aset out i (+ (* scale (aget x i)) (aget y i)))
        (recur (inc i))))
    out))

(let [left (double-array 32)
      right (double-array 32)]
  (loop [i 0]
    (when (< i 32)
      (aset left i (double (inc i)))
      (aset right i (double (inc (* i i))))
      (recur (inc i))))
  (println (dot-product (saxpy left right 0.25) right)))
