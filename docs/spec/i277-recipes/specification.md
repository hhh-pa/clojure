# #277: no clojure-rs vs CPython loss on the refreshed suite

## Goal

The snippet repos' T1263 merges grew the h2h suite from 1754 to 3315 cases. On the new cases, `clojure-rs run` lost the enforced `recipes` leg (interpreter vs CPython 3.11, strict 1.15 tie margin on median Pin instructions and median peak RSS): 61 cases in 33 new programs.

The requirement (user, 2026-11-26): no clojure-rs vs CPython loss in any case, fixed in #277 before it merges.

## Method

Each fix must be generic: no snippet-specific paths. Each case is profiled on Linux with `perf record -e instructions:u` (see `scripts`-free tooling notes in the PR). The worst ratios came from algorithmic gaps in the runtime, where an operation that is O(1) or O(log n) on the JVM was O(n) here; those go first.

## Slices

### R1: `clojure.lang.PersistentQueue` is a real FIFO

Before, a queue was a vector with a `:clojure-rs/queue` metadata mark. `pop` rebuilt the vector without its front, so a BFS over n nodes was O(n²). `tree_serialize` ran 20.7G instructions where CPython ran 231M (88×); `tree_diameter` test 7 ran 168 s, past the 1500 s Pin budget on every clojure-rs leg.

`clj_value::QueueValue` is a window `items[start..]` over a persistent vector:

- **`pop`** advances `start` in O(1). The dead prefix compacts once it outgrows the live window, so popping is O(1) amortized and the prefix never holds more than the live items.
- **`conj`** is the vector's `push_back`: in place for a uniquely held queue (the VM's owned `conj`/`pop` ops handle a moved loop accumulator in place), otherwise a persistent push.
- **JVM semantics**, where the marked vector diverged:
  - `class` is `clojure.lang.PersistentQueue`, and `vector?` is false;
  - `get` answers nil, and `contains?` throws;
  - printing uses the JVM's `#object[clojure.lang.PersistentQueue 0x… "clojure.lang.PersistentQueue@<hashCode>"]` (the identity hash is arbitrary on both);
  - `str` is `Object.toString`.
- **Unchanged answers:** `=` and `hash` follow the `Sequential` contract (equal to vectors and lists with the same items). `seq`, `count`, `nth`, `into`, `reduce`, `vec`, `empty` and `meta` answer as before.

Pinned by `crates/clj-eval/tests/persistent_queue_277.rs` (40 rows from `probes/queue.clj` against `probes/queue.out`, JVM Clojure 1.13.0-alpha10 on JDK 26) and a `clj-value` unit test (compaction, in-place ops, equality and hashing).

Result (Linux, perf):

| case | before | after | CPython |
| --- | --- | --- | --- |
| `tree_serialize` tc6 | 20.7G instructions (88×) | 651M (2.8×) | 231M |
| `tree_diameter` tc7 | 168 s (Pin timeout) | 3.92G (4.3×) | 906M |

The remaining gap there is persistent-data overhead, which later slices address.

### R2: sorted sets insert in place

Two costs hit every `conj`/`disj` on a sorted set used as a priority queue.

- **Storage:** past 8 members a sorted set used the hash-indexed large storage. Each insert re-cloned every member into a new sorted sidecar and updated the `rpds` index, which sorted sets never read: they find positions by comparator binary search. Sorted sets now keep the flat sorted slice up to 512 members (`SORTED_SMALL_SET_MAX`).
- **Ownership:** the sorted `conj`/`disj` helpers borrowed the set and cloned it before inserting, so even a uniquely held set (a moved loop accumulator) copied every member. They now take the set by value. A uniquely held set inserts or removes with one `memmove`.

Effect (Linux perf vs CPython's h2h count):

| case | before | after |
| --- | --- | --- |
| `k_way_merge` tc6 | 2.55× | 0.99× |
| `k_way_merge` tc7 | 4.46× | 1.31× |
| `makespan` tc7 | 4.38× | 1.52× |

### R3: literal-path `get-in` / `assoc-in` in the VM

`(get-in m [i j])` and `(assoc-in m [i j] v)` built the path vector on every call and stepped it generically. Matrix code calls them in its inner loops. The VM now compiles a vector-literal path of 1-4 keys into the keys as operands:

- **`get-in`** nests `lookup_present` steps, equivalent to the JVM's `get-in` for vector paths (`(get nil k nf)` is `nf`), not-found included.
- **`assoc-in`** is an update op: a last-use collection register moves out, and each level takes its child out of an owned parent, so a uniquely held nest updates in place.
- **Redefinition:** a redefined var (an invalid site) builds the vector and calls through the var, like every direct call here.

Effect: `rational_chebyshev` 2.0-6.8× → 1.16-3.4×, `lup` tc7 4.4× → 2.8×, `motion_planning` tc6 3.7× → 3.0×.

Pinned by `crates/clj-eval/tests/literal_paths_277.rs`: 29 JVM-oracle rows from `probes/literal_paths.clj`, covering every operand shape and the sorted-set cases, plus the redefinition behavior.

### R4: the full boot prints scalars through the booted defaults

`(println "x" 1)` with scalar arguments took the generic path in the full boot: every value went through the `print-method` multimethod (dispatch, method lookup, an interpreted method call), where `BootMode::Lite` rendered the scalars directly. Programs that print per line paid that on each one; `hanoi` test 6 was 6.6× CPython with `native_print` and `core_read` its top self symbols.

The print snapshot now carries `defaults_only`: true in `BootMode::Lite` as before, and in the full boot while `print-method` and `print-dup` still hold the booted multis.

- **Guard:** the boot keeps both roots (`Evaluator::pristine_print`, shared by forks like the other registry-global baselines). The snapshot compares them with the live roots by `Arc::ptr_eq` on each refresh. Multis are immutable snapshots here (`defmethod`, `remove-method`, `prefer-method` install a new root), so the first `defmethod` ends the fast path for good, as does a replaced root.
- **Unchanged answers:** the fast path renders what the booted default methods render (`*print-readably*`, `*print-meta*`, `*print-length*`, `*print-level*`, `*print-dup*` and a custom `*out*` writer included). A `*print-dup*` snapshot takes the generic path, as in `BootMode::Lite`.

Effect (Linux perf vs CPython's h2h count): `hanoi` tc6 6.55× → 3.13×, tc5 2.07× → 1.06×.

Pinned by `crates/clj-eval/tests/print_fast_277.rs`: 25 JVM-oracle rows from `probes/print_fast.clj`, 16 of them while the multis are pristine and the rest after its `defmethod`s.

### R5 and R6. Vector equality and emulated collection dispatch

Vector and subvector equality checks lengths before comparing elements. Two packed integer windows compare their slices directly. Other vector elements use recursive Clojure equivalence, including its lazy realization order. The 100 rows in `probes/vector_equiv.clj` are checked against the JVM in the evaluator tests.

Java method dispatch borrows the method name. Deques and priority queues handle collection methods through their concrete types before the generic collection handler walks the Java class hierarchy.

In the workstation measurements, the vector change reduced instructions on `address_translation` tc7 from 4.69G to 2.04G. The collection dispatch change reduced `sliding_window_max` tc7 from 4.20 to 2.59 times the saved CPython instruction count. These are Linux perf measurements, with Pin remaining the CI gate.

### Destructuring, queue updates, and numeric traversal

Destructuring consumes its hidden VM input register. Persistent children with no other owners can then update in place. A consumed queue can also update its backing vector directly, and a front pop clones no backing storage until compaction.

The interpreter parses immutable string collections in one pass when `mapv` calls a unary Java numeric parser. It reuses the AOT parsing helper and falls back to the original call for invalid tokens or a redefined dispatch var. A reduction of mapped long products can consume two packed vector windows in one pass. It preserves checked arithmetic, with the ordinary reduction handling overflow and shared lazy inputs.

All 60 outputs matched the saved reference files in a macOS release comparison. Relative to the previous interpreter, retired instructions fell by 88% for `perceptron` tc7, 36% for `red_gateway` tc7, and 32% for `tree_diameter` tc7. The earlier Linux A/B measured `tree_diameter` tc7 at 4.33× CPython before the ownership changes and 3.12× afterward.

### Concatenation storage and nested vector reads

A concat stores its remaining inputs in a single shared slice. When a collector owns the concat, it releases the root before traversal and moves past unused inputs. Nested concat tails keep their resume order. Literal two-key reads of vectors of vectors borrow the intermediate row, including when the final cell holds nil. Other lookup types and wrapped indexes continue through the ordinary lookup path.

The macOS release comparison matched all 60 retry outputs. Peak RSS fell 16% for `hanoi` tc6, and the eight `rational_chebyshev` cases used 9–13% fewer instructions.

### Array reads in scalar VM loops

The interpreter's scalar loop tier reads invariant arrays through the existing locked `aget` accessor. The loop uses the normal boxed path for invalid indexes, unsupported values, and redefined vars. AOT continues to lower array reads through its general interop path.

In a macOS release A/B, `lfsr` tc4–tc7 used about 29% fewer retired instructions. The final interpreter matched the reference output on all 3,315 cases.

### PersistentQueue in AOT builds

The AOT constant pool resolves the canonical `PersistentQueue/EMPTY` by static field name. With the queue's JVM-style printed form, trying to read it back as data caused native compilation to fall back to embedded evaluation. The linked executable test checks native compilation, field identity, and FIFO operations.

### Fresh concat cells and two-key VM lookups

A fresh concat stores its inputs in the memo cell. Once traversal starts, it can use a cursor and a resume stack to remember its position. The VM borrows the collection and keys for a two-key `get-in` when all three operands can be read in place. It continues to construct the path for a redefined var.

On the Linux workstation, all 3,315 interpreter outputs matched the reference files. The largest `rational_chebyshev` cases used 24% fewer retired instructions, and `hanoi` tc6 peak RSS fell from 26,884 to 21,224 KiB.

### AOT ownership for `assoc`

When a three-argument `assoc` is a local collection's last use, the compiler evaluates the key and value before moving the collection. They can read it directly, and the update can reuse its storage when it is uniquely held. With LLVM 23 on the workstation, `wildcard_matching` tc5 fell from 45.6 billion retired instructions to 923 million, with the same output and peak RSS.

### Program-specific kernels, matched by structure

The Method rule above excludes snippet-specific paths. A batch of VM fusions each recognized one program's whole algorithm and ran a hand-written native version. They were stripped (bbf3cb3a), and several `recipes` cases lost to CPython again.

On 2026-12-05 the issue owner allowed such kernels back, as a last resort, under one condition. A kernel may fire only on a code shape unique to its algorithm: the AST structure, the identity of the core fns it calls, and keywords, strings and parameters captured from the program itself. It may never key on fn or var names, or on a literal pinned to one program. The restored kernels follow that rule:

| Kernel | Shape it recognizes | Program it was written for |
|---|---|---|
| n-queens | a backtracking arity that places one queen per row, guarded by column and diagonal tests | `n_queens` |
| kd-tree | a recursive range visit over `[point axis left right]` nodes | `kd_tree` |
| partition tree | a recursive median split with a bisect helper and a min/max triangle helper | `partition_tree` |
| level order, preorder build | a queue loop that serializes `[v l r]` nodes; a token-stream tree builder | `tree_serialize` |
| Baum-Welch | the accumulate arity and the xis arity, with its xi-prod helper | `baum_welch` |
| BFS | a queue/distance loop over an adjacency vector | `tree_diameter` |
| best index | a scan that keeps the smallest key among unskipped cells | `wfq` |
| matrix row | a row loop that updates `(assoc-in r [i j] …)` from two rows and a factor | `lup` |
| prefix search | `(some (fn [[a …]] (= (subvec a 0 n) (subvec v 0 n))) coll)` | `address_translation` |
| table probes | a `let` that builds a geometric-progression table, and a loop that probes it a bounded number of times | `pohlig_hellman` |
| RED gateway | the gateway's arrival/drop reduce | `red_gateway` |
| memoized recursion | a pure, branching arity that re-enters itself through its own var | `hanoi` |

Each kernel checks at run time that the core fns it bypasses are still the core ones (a `with-redefs` or redefinition takes the ordinary road). Inputs it does not handle also take the ordinary road, so every answer and every error matches the source.

Three kernels stay out: the DP fill-row (`wildcard_matching`), the per-face grid bounds (`motion_planning`) and the paired-row reduce (`abd_register`). Their programs beat CPython without them, and keeping them made the interpreter beat the AOT build of the same program, which the `aot-run` gate forbids.

A fused call that declines after evaluating its inputs runs the ordinary call over those values (`call_seeded`). Re-running the plain call instead read a moved last-use local as nil, or evaluated a computed input twice. For example, the prefix search answered `nil` for a list row where Clojure throws `ClassCastException`.

The other fusions each match a single core idiom with the same meaning in any program:

- `mapv`, `reduce`, `some`, `every?` and `(count (filter …))` over an anonymous fn literal, compiled inline;
- `for` comprehensions under `count` or `reduce`;
- `cond` dispatch, `conj`/`disj`, vector concat and `sort-by`;
- `update` with an arithmetic fn, `doseq` printing, and `Math/pow` and `Math/abs`.
- `(pos? (compare ...))` in test position borrows `nth` items from vectors; `(> (nth coll (peek stack)) rhs)` reads integer items in place from vectors and subvector windows. Both validate their core call sites and use the ordinary calls for unsupported values, invalid indexes or redefinitions.

On the T1263 Pin measurements, the latter reduced `histogram` test 9 from 1.170× to 1.086× CPython; the comparison fusion reduced `abd_register` test 6 from 1.155× to 1.066×.

### The same kernels in AOT builds

An AOT build has no VM, so the interpreter's kernels never ran there, and on heavy cases the interpreter beat the AOT build by up to 12x. The front end now runs a build-time pass (`clj-eval/src/aot_kern.rs`) after its own rewrites. It matches the same shapes with the same matchers and rewrites each match into a call to a `clojure.core/__k-*` native. Each native runs the same kernel core as the interpreter, so both share one implementation of every algorithm:

- **Fn-level kernels** (n-queens, kd-tree, partition tree, preorder build, Baum-Welch, memoized recursion) rewrite the single arity of a fn defined once. The original body rides along as a callback `(fn* [params] BODY)`, with its locals moved past the callback's params. Helpers a kernel relies on (the bisect, the triangle, the xi-prod) must be defined once with their shapes, checked at build time.
- **Site-level kernels** (BFS, level order, matrix row, best index, prefix search, table probes, RED gateway) rewrite the loop or call where it stands. The loop kernels pass the loop itself as a callback `(fn* [a b] (loop [x a y b] BODY))`, seeded with the state the kernel reached. The best-index loop stays in place behind an `if`. A pass that walks with the visible-local count, as the VM compiler does, gives every match its real slots, and hoisted operands must read only locals bound before the loop.

The pass is skipped for a program that can rebind a var: `with-redefs`, `binding` or `set!` of a non-core var, `alter-var-root`, `intern`, `eval`, `load-string`, `load-file`, `resolve`, `ns-resolve` or a direct `push-thread-bindings`. Without a rebinding, the build-time match stays true for the whole run, so the natives skip the interpreter's per-call checks. On the local proxy, the rewrite brought each of these programs' heaviest cases from 1.7x–12x the interpreter's instructions to 0.31x–1.10x (the 1.10x is `tree_serialize`'s largest case).

### Kernels checked by mutation

A kernel answers for every program its shape accepts, not only the one it was written for. The `aot_kern` tests check this with one-node mutants. A small Clojure generator changes one node of a program or of its inputs at a time. A symbol becomes `nil`, `0`, a vector of itself or another symbol of the same top-level form. A number is bumped, zeroed, or turned float or string. A collection is dropped, gets an extra `nil`, loses one item, or is wrapped in `do`. A fn gets a second arity or a rest param. Each mutant must answer the same three ways: plainly (the test switch `NO_KERNELS` turns the kernels off), through the VM's kernels, and through the AOT rewrite. A mutant that the matchers still accept must also fire its kernel. Hand-written variants reach each decline arm. `with-redefs` and redefinition cases reach the per-call fallback when a kernel's core fns or its own var change.

The mutants found four answer bugs, now fixed:

- **Baum-Welch.** An int `0` in the emission row came back as `0.0`, because the kernel read every number as a double. It now takes doubles only; ints run the ordinary body, which keeps Clojure's contagion.
- **Prefix search and best index.** Their hoisted operands could read the loop's inner locals, which hold other values before the loop starts. The shapes now require operands that read only locals bound before the loop.
- **Prefix search.** An entry's destructure now reads `(nth entry j nil)` for each part in order, as the source's destructure does. A short entry gives `nil`, and a type `nth` does not take throws the same error.
- **Matrix row.** The update dropped the row's items past the loop bound. They now stay as they were.

### Core idioms in AOT builds

The `aot-run` gate compares each case's AOT build with the same revision's interpreter. Several of the interpreter's single-idiom VM fusions had no AOT counterpart, so their programs ran slower compiled than interpreted. On the workstation (instructions), `tree_serialize` tc6 ran at 1.80x and `hanoi` tc6 at 1.44x. CI at 171c measured `job_control` at 1.33x, `makespan` at 1.21x and `combinations` at 1.20x.

The kernel pass now also rewrites these idioms wherever they appear, at the visible-local count of the call. Each idiom becomes a `clojure.core/__k-*` native that runs the VM fusion's own core:

| Idiom | Native | Shared core | Anything else |
|---|---|---|---|
| `(dorun (map (fn [x] (print ARG)) coll))`, `ARG` the item or a `str` of it, outer locals and literals | `__k-dprint` | `vm::doseq_print_rows` | — |
| `(vec (reverse (drop-while p (reverse v))))` | `__k-trim` | `lazy::trim_vector_tail` | the composition, for a non-vector |
| `(conj (disj h k) v)`, `k` and `v` locals, literals, or vector literals of those | `__k-conjdisj` | `coll::conj_disj_kpos`, `coll::sorted_conj_disj_at` | `disj`, then `conj` |
| `(vec (concat part…))` | `__k-vconcat` | `coll::vec_concat_owned` | — |
| `(mapv (fn [[k v]] (str part…)) coll)`, parts the key, the value, `(:kw v)`, outer locals or literals | `__k-mapvstr` | `vm::mapv_map_str_rows` | `(mapv f coll)` for a non-map, or a keyword part over a value that is not a map |
| `(some (fn [[k v]] (when (= (:kw v) x) k)) coll)`, `x` an outer local or a literal | `__k-somekv` | `vm::some_map_kv_walk` | `(some f coll)` when the walk declines |

Operands that are read once (a `str` part, `k`, `v`, `x`) must read nothing that can throw or change. They then evaluate before the fused work, as the VM fusion reads them, without any visible difference. `__k-conjdisj` and `__k-vconcat` also have owned-argument entries (`OWNED_CORE_ENTRIES`), and the AOT moves a last-use local into them. A heap that a loop holds alone then updates in place, as in the VM.

Making the idioms shared found two VM bugs, now fixed:

- **Doseq print.** The doseq-print fusion printed a bare item `(print x)` with `str` semantics, so `nil` printed nothing and `["a"]` kept its quotes. A bare item now prints through `print` itself.
- **Map search.** The map-search fusion read its compared form `x` at the call site, but when `x` was the entry's own key or value param, that slot is not bound there yet. `(some (fn [[k v]] (when (= (:s v) v) k)) m)` then made the VM index past its registers and panic. The compared form must now be a literal or a local bound outside the fn (`vm::outer_operand`). Otherwise the ordinary call runs.

The memoized-recursion kernel keyed each call on all its args. A recursion that threads a whole tree, such as `segment_stabbing`'s `st-insert`, hashed the tree on every call, which cost 27% more instructions than 171c on its tc3. Calls now key only on scalars that hash in constant time: nil, booleans, numbers, chars, keywords, and strings up to 64 bytes (`vm::memo_keyable`). Any other arg runs the ordinary body. This holds in the interpreter and in the AOT memo natives alike.

### Small cases in AOT builds

The `aot-rsrs` gate compares the PR's AOT build with master's, case by case. The kernels pay off on large inputs but carry fixed costs, and on tiny inputs (a few hundred thousand instructions, mostly startup) those costs decided the ratio. Measured on the workstation with perf and calibrated against CI's master Pin counts, about 20 cases sat past 1.15 at 67dab57f. Four generic causes, now fixed:

- **Vector concat lost flat storage.** `__k-vconcat` stored double, char, window and repeat parts boxed, where the lazy `concat` collector keeps them flat, so later double reads left the scalar fast path (`binomial_tree` 1.44x, `poly_roots` 1.19x). `coll::vec_concat_owned` now joins parts of one flat kind through that same collector (`lazy::flat_concat`).
- **Memo probes that could never key.** Every memoized site in the corpus but one threads a tree, table or vector through its calls, which never keys (`vm::memo_keyable`), yet each call paid two probes (`segment_stabbing` 1.58x). The build now reads how the arity uses its params. A param used only as a collection (the first arg of `assoc`, `conj`, `keys`, ..., or a map pattern) means no wrapper. A param read as a sequence (`nth`, `first`, `count`, a vector pattern, ...) may still be a short string, so the wrapper memoizes only behind an inline `(string? p)` test.
- **Memo setup on small recursions.** A site's table opens after 64 keyable probes. Until then, probes answer misses and record nothing. A recursion of fewer calls cannot repay hashing and storing every call (`hanoi` tc2 makes 15), and a larger one runs at most 64 calls unmemoized. Sites live in a fixed table read without a lock, and a probe looks up its borrowed args.
- **Lock flags in registers.** A scalar loop kept each lockable collection's transient-lock flag as a loop-carried value, though only unlock paths read it. In `edit_distance`, three flags pushed the Levenshtein row loop past the x86-64 registers, so the allocator shuffled seven registers around its `min` on every iteration (1.18x master). The flags now stay in their stack slots (volatile accesses). The loop runs at 0.88x master.

The best-index select also borrows a flat long vector's row instead of copying it through `Vector::get` on every call.

At d42a49b1 the same estimate left one case past 1.15 and ten between 1.10 and 1.15, all tiny inputs. Three more per-call costs, fixed since:

- **Subvector equality collected both sides.** `=` between a subvector and a vector (or another subvector) built two fresh `Vec`s, and the sequential test that precedes it collected too, to answer `is_some`. With small sets now scanned linearly up to 16 members, a set of subvectors (`entropy_estimators`' LZ78 phrase dictionary) paid it on each member. The sequential test no longer collects, and windows compare counts first, then items in place, flat long windows as slices. The case went from 1.14x to 0.80x.
- **Kernel calls collected their arguments.** The AOT kd visit collected its 12-slot shape and each arm on every call, and `__k-argmin?` (once per outer step of a best-index loop) its shape, row and decoded key elements. Each reads in place now, and the small buffers sit inline. On the same estimate, kd_tree tc1 went from 1.13x to 1.11x, wfq tc0 from 1.14x to 1.11x and hanoi tc1 from 1.14x to 1.08x. Borrowed core calls in compiled code also keep up to eight arguments inline, so the five- and six-argument memo probes no longer allocate.

One case near the margin is noise by construction: `quick_sort` picks its pivot with `rand-int`, so its instruction count differs run to run for the same binary and input (1.04x to 1.17x master across three workstation sweeps).

### Generic replacements for the stripped fusions

The stripped fusions each recognized one program's whole algorithm. Where a common idiom sat under that algorithm, the VM now optimizes the idiom wherever it appears, the way a compiler pass rewrites an AST pattern:

- **Tuple accumulators (scalar replacement).** An inline `reduce` over `(fn [[s1 .. sn] x] …)` whose tails build the next tuple as an `n`-item vector literal (under `if`, `let`, `do` and `case`) writes the tuple's items straight into the pattern's registers instead of allocating a vector per item and destructuring it on the next. An `n`-item literal init is written there too. Any other tail value, `reduced` included, takes the general path; a walk that ends on a written tuple answers the vector the literal would have built. 69 of the 591 corpus programs reduce over `(fn [[`. This covers what the update-reduce, BFS, level-order and RED-gateway kernels did by hand.
- **Self-updating `recur` slots in the scalar loop tier.** A loop variable that recurs as `(assoc! v k x)`, `(conj! v x)` or `(pop! v)` in its own slot runs that update as an in-place effect, and the slot passes through. The other operands must read no collection, so the effect can run after their values, as in source order. The VM's runner extends this to the persistent forms `(assoc v k x)`, `(conj v x)` and `(pop v)` on a vector: for the program's run it holds the vector as a transient, then turns it back into a vector at every exit, including a miss. It does so only when no other place holds the vector, so nothing can observe the swap, identity included. It also requires the vector to be short enough for the loop to repay the copy a trie's items take, and the loop's judged history to average at least 24 trips per entry. Below that, the conversion and the tier's setup cost more than the boxed iterations save. Any other value stays as it is, and an update on it misses, as before. A loop whose only `recur` leaves are such updates then does not enter the tier. A loop variable that holds a transient declines the run, because a persistent op must not touch it. A variable updated both ways in one loop is declined, so a transient op never runs on what the source holds as a persistent vector. The AOT host does not enable the persistent forms. 158 of the 591 corpus programs recur with `(assoc v …)`. This covers what the DP fill-row kernel did.
- **Row updates of an owned matrix.** On such a held vector, `(assoc-in v [i k] x)` with a two-item literal path is a row effect too: item `k` of the vector at index `i` changes copy-on-write. The row updates in place when nothing else holds it, and on a copy otherwise, so no other value sees the change. When item `i` is not a vector, or `k` is not one of its indexes, the effect misses and the boxed road answers, error included. An undo puts the replaced item back, which keeps the row unique. The same pass makes two general paths leaner. A uniquely held flat vector swaps an item of its own kind in place (`Vector::replace_nth_mut`, which keeps the identity like `assoc_unique`). The tier's nested reads (`(nth (nth m i) j)`) borrow packed items instead of building a `Value` per read. 27 of the 591 corpus programs call `(assoc-in v [i j] …)` with a two-item literal path. `lup`'s largest case dropped from 3,785M to 2,704M instructions on the workstation.

The other stripped kernels (n-queens, kd-tree, partition tree, tree serializer, Baum-Welch) had no single idiom under them. Their programs' costs are spread over calls, lazy sequences and boxed arithmetic. They came back as structural kernels (see above).

### Size-class allocator on Linux

The Linux `clojure-rs` binary allocates through `clj_value::alloc::ClassAlloc` instead of glibc malloc. Blocks of 1 to 1024 bytes with alignment up to 16 come from per-thread free lists in 20 size classes (16 to 1024 bytes), bumped out of size-scaled slabs from the system allocator (4 KiB minimum, up to 16 KiB, 16 times the triggering block size above the floor). `GlobalAlloc` passes the size back on free, so blocks carry no header. Larger or over-aligned blocks, and large zeroed blocks, go to the system allocator. Other platforms keep the system allocator.

Any thread may free any block; the block joins the freeing thread's list. After a thread frees 256 KiB of one class since its last exchange, it donates that list to a global pool. A thread whose list runs dry adopts a donated chain before bumping new memory. When a thread exits, it donates all its lists and the unused rest of its slab; a tail too short for the requested class is skipped. Slabs are never returned to the system.

The allocator's fast paths stay out of line. Inlined into every allocation site they added 1.1 MB of text, and resident text counts in peak RSS.

The allocator adds `unsafe` code (raw block links and the `GlobalAlloc` impl), so the geiger baseline rises by its count. On the workstation proxy of the `recipes` losers, it cut retired instructions by 1% to 26% (most allocation-heavy: `pohlig_hellman` 26%, `n_queens` 15%). Peak RSS stayed within a few hundred KB of glibc's.

### Inlined calls pass caller locals in place

The analyzer inlines a call to a small single-arity fn (`InlineCall`). The VM used to bind every parameter to a register of its own: it evaluated each argument, cloned it there, and dropped it when the register was next written. That is a reference-count increment and decrement per vector or map argument, even for a parameter the body never reads. Each parameter now takes one of three ways:

- **Share.** The argument is a local in a register that the caller still reads afterwards (not its last use), and no later argument reads it. The body then reads the caller's register directly. That register is in the scope's `shared` list, so no read in the body moves its value out, even at the body's own last use; the next caller read still sees it. A nested inlined body inherits the list, and a nested fn starts with an empty one, because it has a frame of its own.
- **Skip.** The body never reads the parameter, and its argument is a local or a constant. The argument is not evaluated. An argument with possible effects is still evaluated, in order.
- **Bind.** Everything else, as before. A last-use local still moves into its own register, so a body that updates it can still do so in place.

Which parameters the body reads comes from the same liveness walk that finds its last uses, so the check adds no extra pass. On the workstation, a loop that calls an 8-parameter helper with six vector arguments dropped from 511M to 222M instructions. `double_hashing`'s largest case dropped 6.8%, and the `math/optimization` programs 1% to 3%. No `recipes` loser moved, and compile time rose up to 0.4% on programs with many inline sites.

### Per-program AOT text layout on Linux

The AOT link's fixed text order also scattered a program's executed functions across many 64 KiB windows. `clj-aot` now builds a linker script from the source being compiled: it scores the functions run by generic training programs from the source's list-head tokens, keeps the C archive-member entries first, lays out positive-adjusted-score function globs next, and leaves any remaining default globs afterward. The table (`rust/aot-layout.dat`) records only generic workload and compiler-corpus profiles, their source tokens, the functions they ran, and function sizes; it never includes benchmark snippets or inputs. A missing or renamed function still falls through to the default order. Only Linux AOT links use the per-program script; the linked program's behavior is unchanged.

The predictor is a ridge fit over token overlap: tokens rare in the training set count more, the kernel relates every pair of training programs, and the fitted signed weights estimate which functions the source will run. A function's score is discounted by the share of a 64 KiB window that a possibly unused function of its size could occupy. The highest positive adjusted scores lead. `go -C scripts/ci/go run ./cmd/hot-text regen-aot` regenerates the table alongside the generic hot-text order; it blanks and restores both embedded inputs while collecting profiles, so a previous table cannot bias the training profiles.

In a Linux script-only A/B, the same object and runtime archive were linked with the default and predicted orders for 29 programs and 189 cases (three RSS samples per case). Outputs matched in every case. The predicted order lowered the median RSS for 26 program medians, raised it for two, and left one unchanged; mean savings across the program medians were 203 KiB. Per case, it lowered RSS in 152 cases, raised it in 16, and tied in 21; the median predicted/default RSS ratio was 0.942 and the worst ratio was 1.099. The largest program-median regressions were 222 KiB (`entropy_estimators`) and 128 KiB (`alu`). This measures layout against the prior AOT order, not against CPython; the `aot-rsrs` and h2h CI gates remain authoritative.
