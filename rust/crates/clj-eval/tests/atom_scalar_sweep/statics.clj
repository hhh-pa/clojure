;; Atom-vs-plain sweep over Java statics, instance methods on scalar receivers,
;; and index or count arguments into real collections (#292). Each spec is
;; [head args]; `:X` marks the sample slot. For each spec and sample, the call
;; with the sample inline must equal the call with @(atom sample), both as a
;; value and in `if` test position (the VM's fast path differs by position).

(def samples
  [0 1 127 128 1000 -128 -129 2147483647 9223372036854775807
   -9223372036854775808 1.5 0.0 -0.0 ##Inf ##NaN (float 2.5) (float ##NaN)
   \a \é (bigint 5) 1/2 1.5M])

(def specs
  (vec
   (concat
    ;; Math, one argument
    (for [m ["abs" "signum" "sqrt" "cbrt" "floor" "ceil" "rint" "round" "exp"
             "log" "log10" "sin" "cos" "tan" "toRadians" "toDegrees" "ulp"
             "expm1" "log1p" "asin" "acos" "atan" "sinh" "cosh" "tanh"]]
      [(str "Math/" m) [:X]])
    ;; Math, two arguments, sample in either slot
    (for [m ["pow" "max" "min" "atan2" "hypot" "floorDiv" "floorMod"
             "addExact" "multiplyExact" "subtractExact" "copySign" "IEEEremainder"]
          slot [[:X 2] [2 :X]]]
      [(str "Math/" m) slot])
    ;; Double and Float
    (for [m ["isNaN" "isInfinite" "isFinite" "valueOf" "toString" "hashCode"
             "doubleToLongBits" "doubleToRawLongBits"]]
      [(str "Double/" m) [:X]])
    (for [m ["isNaN" "isInfinite" "isFinite" "valueOf" "toString" "hashCode"
             "floatToIntBits"]]
      [(str "Float/" m) [:X]])
    (for [m ["compare" "max" "min" "sum"] slot [[:X 2] [2 :X]]]
      [(str "Double/" m) slot])
    ;; Long, Integer, Short, Byte
    (for [m ["valueOf" "toString" "hashCode" "bitCount" "numberOfTrailingZeros"
             "numberOfLeadingZeros" "toBinaryString" "toHexString"
             "toOctalString" "signum" "reverse" "highestOneBit" "lowestOneBit"
             "toUnsignedString"]]
      [(str "Long/" m) [:X]])
    (for [m ["compare" "max" "min" "sum" "divideUnsigned" "remainderUnsigned"]
          slot [[:X 2] [2 :X]]]
      [(str "Long/" m) slot])
    [["Long/toString" [:X 16]] ["Long/rotateLeft" [:X 3]]]
    (for [m ["valueOf" "toString" "hashCode" "bitCount" "signum" "reverse"
             "highestOneBit" "lowestOneBit" "numberOfLeadingZeros"
             "numberOfTrailingZeros" "toBinaryString" "toHexString" "toOctalString"]]
      [(str "Integer/" m) [:X]])
    (for [m ["compare" "max" "min"] slot [[:X 2] [2 :X]]]
      [(str "Integer/" m) slot])
    [["Integer/toString" [:X 16]] ["Integer/rotateLeft" [:X 3]]]
    (for [m ["valueOf" "toString" "hashCode"]]
      [(str "Short/" m) [:X]])
    (for [m ["valueOf" "toString" "hashCode"]]
      [(str "Byte/" m) [:X]])
    ;; Character (boxed non-ASCII chars, and boxed integers as code points)
    (for [m ["isDigit" "isLetter" "isLetterOrDigit" "isWhitespace" "isUpperCase"
             "isLowerCase" "toUpperCase" "toLowerCase" "getNumericValue" "valueOf"
             "toString" "isAlphabetic" "isSpaceChar" "hashCode"]]
      [(str "Character/" m) [:X]])
    [["Character/digit" [:X 16]] ["Character/forDigit" [:X 16]]]
    ;; Instance methods on the boxed value (target slot)
    (for [m [".intValue" ".longValue" ".doubleValue" ".floatValue" ".shortValue"
             ".byteValue" ".toString" ".hashCode" ".isNaN" ".isInfinite"]]
      [m [:X]])
    [[".equals" [:X 2]] [".equals" [2 :X]] [".compareTo" [:X 2]] [".compareTo" [2 :X]]]
    ;; Index and count arguments into real collections
    [["nth" [[10 20 30 40] :X]] ["nth" [[10 20 30 40] :X :nf]]
     ["get" [[10 20 30 40] :X]] ["get" ["abcdef" :X]]
     ["subs" ["abcdef" :X]] ["subs" ["abcdef" 1 :X]]
     ["nthnext" [[10 20 30 40] :X]] ["nthrest" [[10 20 30 40] :X]]
     ["take" [:X [10 20 30]]] ["drop" [:X [10 20 30]]]
     ["take-last" [:X [10 20 30]]] ["drop-last" [:X [10 20 30]]]
     ["subvec" [[10 20 30 40] 1 :X]]
     ["bit-shift-left" [1 :X]] ["bit-shift-right" [1000 :X]]
     ["unsigned-bit-shift-right" [-1 :X]] ["bit-test" [5 :X]]
     ["bit-set" [5 :X]] ["bit-clear" [5 :X]] ["bit-flip" [5 :X]]
     [".charAt" ["abcdef" :X]] [".substring" ["abcdef" :X]]
     ["aget" [(list 'clojure.core/int-array 2000) :X]]
     ["aset" [(list 'clojure.core/int-array 2000) :X 7]]
     ["aget" [(list 'clojure.core/int-array 2000) 1 :X]]])))

;; A head symbol: "Math/abs" is a qualified static, ".intValue" a method
;; symbol, "nth" a plain call.
(defn head-sym [s]
  (let [[c m] (clojure.string/split s #"/")]
    (if m (symbol c m) (symbol c))))

(defn call-form [s args x atom?]
  (cons (head-sym s)
        (map (fn [a] (if (= a :X)
                       (if atom? (list 'clojure.core/deref 'a) x)
                       a))
             args)))

;; The value check and the `if` test check for one spec and sample.
(defn checks-for [s args x]
  (let [plain (call-form s args x false)
        atomic (list 'let ['a (list 'clojure.core/atom x)]
                     (call-form s args x true))]
    [["call" plain atomic]
     ["test" (list 'if plain :t :f)
      (list 'let ['a (list 'clojure.core/atom x)]
            (list 'if (call-form s args x true) :t :f))]]))

;; Probes: each must evaluate to its expected value. A spec that failed to
;; resolve would throw the same way on both sides and pass vacuously.
(def probes
  [(= 5 (eval (call-form "Math/abs" [:X] -5 false)))
   (= 77 (eval (call-form "Long/valueOf" [:X] "77" false)))
   (= 30 (eval (call-form "nth" [[10 20 30 40] :X] 2 false)))
   (= "bc" (eval (call-form ".substring" ["abc" :X] 1 false)))])

(def result
  (assoc
   (sweep-summary
    (vec (for [[s args] specs
               x samples
               [label pf af] (checks-for s args x)]
           (check-one (str s " " (pr-str args) " " (pr-str x) " " label) pf af))))
   :probes-ok (every? true? probes)))
