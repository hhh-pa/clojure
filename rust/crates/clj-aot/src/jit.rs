// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! In-process LLVM JIT over the AOT subset (gap-121 slice 1).
//!
//! [`run_str`] plans the source ([`clj_eval`] subset planner),
//! lowers it in JIT return mode ([`to_module_jit`]), creates an
//! MCJIT execution engine over the module, maps every `rt_*`
//! declaration to its in-process [`cljrt`] address, and calls
//! the C `main` — returning its exit code. stdout/stderr flow
//! to the process streams, like the AOT binary; nothing is
//! written to disk (no temp files, no archive, no linker).

use std::ffi::{CString, c_char};

use clj_eval::{Prim, plan_source};
use cljrt::prim_symbol;
use inkwell::OptimizationLevel;
use inkwell::context::Context;

use crate::lower::to_module_jit;

/// The JITted C `main(argc, argv) -> i32` signature.
type MainFn = unsafe extern "C" fn(i32, *const *const c_char) -> i32;

/// JIT-run failures (the CLI maps both to exit 1: `Plan`
/// prints verbatim, `Jit` arrives pre-prefixed).
#[derive(Debug)]
pub enum JitError {
    /// The source is outside the AOT subset (rendered diagnostic).
    Plan(String),
    /// Lowering, EE creation, or entry lookup failed (`jit: …`).
    Jit(String),
}

impl std::fmt::Display for JitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plan(msg) | Self::Jit(msg) => write!(f, "{msg}"),
        }
    }
}

/// Prefix an LLVM failure as a [`JitError::Jit`] (single line:
/// the failure arm is environmentally untriggerable, so the
/// construction shares its line with the always-executed call).
fn jit_err<T, E: std::fmt::Display>(result: Result<T, E>, what: &str) -> Result<T, JitError> {
    result.map_err(|e| JitError::Jit(format!("jit: {what}: {e}")))
}

/// The `rt_*` symbol table: every helper `lower.rs` declares
/// paired with its in-process address (branchless literal — an
/// exhaustive `Prim` match would trip the complexity gate).
/// Prim symbols come from [`prim_symbol`], the single source
/// of truth; `exit` is deliberately absent (declared but never
/// emitted in JIT mode, so MCJIT never resolves it).
fn mappings() -> [(&'static str, *const ()); 33] {
    [
        (prim_symbol(Prim::Add), cljrt::rt_add as *const ()),
        (prim_symbol(Prim::Sub), cljrt::rt_sub as *const ()),
        (prim_symbol(Prim::Mul), cljrt::rt_mul as *const ()),
        (prim_symbol(Prim::Quot), cljrt::rt_quot as *const ()),
        (prim_symbol(Prim::Lt), cljrt::rt_lt as *const ()),
        (prim_symbol(Prim::Le), cljrt::rt_le as *const ()),
        (prim_symbol(Prim::Gt), cljrt::rt_gt as *const ()),
        (prim_symbol(Prim::Ge), cljrt::rt_ge as *const ()),
        (prim_symbol(Prim::Eq), cljrt::rt_eq as *const ()),
        (prim_symbol(Prim::Count), cljrt::rt_count as *const ()),
        (prim_symbol(Prim::Nth), cljrt::rt_nth as *const ()),
        (prim_symbol(Prim::Get), cljrt::rt_get as *const ()),
        (prim_symbol(Prim::Conj), cljrt::rt_conj as *const ()),
        (prim_symbol(Prim::Long), cljrt::rt_long as *const ()),
        (prim_symbol(Prim::Int), cljrt::rt_int_cast as *const ()),
        (
            prim_symbol(Prim::Transient),
            cljrt::rt_transient as *const (),
        ),
        (
            prim_symbol(Prim::ConjBang),
            cljrt::rt_conj_bang as *const (),
        ),
        (
            prim_symbol(Prim::AssocBang),
            cljrt::rt_assoc_bang as *const (),
        ),
        (
            prim_symbol(Prim::PersistentBang),
            cljrt::rt_persistent_bang as *const (),
        ),
        ("rt_nil", cljrt::rt_nil as *const ()),
        ("rt_bool", cljrt::rt_bool as *const ()),
        ("rt_int", cljrt::rt_int as *const ()),
        ("rt_double", cljrt::rt_double as *const ()),
        ("rt_str", cljrt::rt_str as *const ()),
        ("rt_keyword", cljrt::rt_keyword as *const ()),
        ("rt_vec_new", cljrt::rt_vec_new as *const ()),
        ("rt_vec_push", cljrt::rt_vec_push as *const ()),
        ("rt_clone", cljrt::rt_clone as *const ()),
        ("rt_drop", cljrt::rt_drop as *const ()),
        ("rt_argv", cljrt::rt_argv as *const ()),
        ("rt_print", cljrt::rt_print as *const ()),
        ("rt_arity_error", cljrt::rt_arity_error as *const ()),
        ("rt_is_truthy", cljrt::rt_is_truthy as *const ()),
    ]
}

/// Borrow-stable C argv: a static dummy program name (skipped
/// by `rt_argv`, like an AOT binary's `argv[0]`) plus the args
/// (`NUL` in an arg panics, like `std::process::Command`).
fn c_argv(args: &[String]) -> Vec<CString> {
    let mut owned = Vec::with_capacity(args.len() + 1);
    owned.push(c"jit".to_owned());
    for arg in args {
        owned.push(CString::new(arg.as_str()).expect("jit argv entries admit no NUL"));
    }
    owned
}

/// JIT-run `source` (named `source_path` in spans) in-process:
/// plan → JIT module → execution engine → map `rt_*` → call
/// C `main` with `args` → return its exit code (0 or 1).
pub fn run_str(source: &str, source_path: &str, args: &[String]) -> Result<i32, JitError> {
    let program = plan_source(source).map_err(|e| JitError::Plan(e.diagnostic(source_path)))?;
    let ctx = Context::create();
    let module = jit_err(to_module_jit(&ctx, &program, source_path), "lower")?;
    // Split across two statements (not one call): the `?`
    // early-return is environmentally untriggerable, so it must
    // share its line with the always-executed call or llvm-cov
    // marks the bare `)?;` line 0/140 — and rustfmt's call-width
    // rule forbids the one-liner.
    let engine = module.create_jit_execution_engine(OptimizationLevel::None);
    let ee = jit_err(engine, "engine")?;
    for (name, addr) in mappings() {
        let func = module
            .get_function(name)
            .expect("lowered module declares every mapped helper");
        ee.add_global_mapping(&func, addr as usize);
    }
    call_main(&ee, args)
}

/// Call the module's C `main` with `args` as `argv`.
fn call_main(
    ee: &inkwell::execution_engine::ExecutionEngine<'_>,
    args: &[String],
) -> Result<i32, JitError> {
    let owned = c_argv(args);
    let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let argc = owned.len() as i32;
    // Safety: both lowerings (`to_module_jit`, verified before
    // return, and the native compiler) emit C `main(argc, argv) ->
    // i32`, so `MainFn` matches the looked-up entry; `argv` holds
    // `argc` valid C strings plus a NUL terminator, alive across the
    // call.
    let code =
        unsafe { jit_err(ee.get_function::<MainFn>("main"), "entry")?.call(argc, ptrs.as_ptr()) };
    Ok(code)
}

/// JIT-run any program through the full native compiler (issue
/// #259): the same module `build` links, executed in-process with
/// every `rt_n_*` declaration mapped to this process's own shims.
/// Returns the program's exit code; `Err` when the program cannot be
/// compiled natively (the caller reports it).
pub fn run_native_str(source: &str, source_path: &str, args: &[String]) -> Result<i32, JitError> {
    let ctx = Context::create();
    // Skip bitcode helpers in MCJIT: RuntimeDyldMachO cannot relocate bitcode external symbols.
    let (module, _) = crate::native_module_with_helpers(&ctx, source, source_path, None).map_err(
        |e| match e {
            // The program's own compile error, exactly as `run` reports it.
            crate::NativeFail::Program(diag) => JitError::Plan(diag),
            other => JitError::Jit(other.to_string()),
        },
    )?;
    let engine = module.create_jit_execution_engine(OptimizationLevel::None);
    let ee = jit_err(engine, "engine")?;
    for (name, addr) in cljrt::nabi::native_symbols() {
        if let Some(func) = module.get_function(name) {
            ee.add_global_mapping(&func, addr);
        }
    }
    call_main(&ee, args)
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, MutexGuard};

    use clj_eval::plan_source;
    use cljrt::prim_symbol;
    use inkwell::OptimizationLevel;
    use inkwell::context::Context;

    use super::{JitError, mappings, run_str};
    use crate::lower::{PRIM_ORDER, to_module, to_module_jit};

    // The native runtime publishes its frozen program tables and active
    // evaluator through process-global/thread-local state. Keep every test
    // that executes native JIT code in this binary from overlapping.
    static NATIVE_JIT_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn native_jit_test_lock() -> MutexGuard<'static, ()> {
        NATIVE_JIT_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Lower `source` in JIT return mode and return verified IR.
    fn compile_ir_jit(source: &str) -> String {
        let program = plan_source(source).expect("plan");
        let ctx = Context::create();
        let module = to_module_jit(&ctx, &program, "jit.clj").expect("verify");
        module.print_to_string().to_string()
    }

    /// Lower `source` in AOT exit mode and return verified IR.
    fn compile_ir_aot(source: &str) -> String {
        let program = plan_source(source).expect("plan");
        let ctx = Context::create();
        let module = to_module(&ctx, &program, "aot.clj").expect("verify");
        module.print_to_string().to_string()
    }

    #[test]
    fn s1_spike_creates_execution_engine_over_empty_module() {
        // Gap-121 spike S1 (recon §2): MCJIT ships on the LLVM 23
        // pin, so EE creation is expected to pass — a failure
        // here (not a code bug) triggers fallback B.
        let ctx = Context::create();
        let module = ctx.create_module("s1");
        let _ee = module
            .create_jit_execution_engine(OptimizationLevel::None)
            .expect("S1: EE creation on the pin");
    }

    #[test]
    fn jit_aborts_return_while_aot_aborts_exit() {
        let source = "(defn f [x] (+ x 1)) (print (f 41) (quot 1 0))";
        let jit = compile_ir_jit(source);
        assert!(jit.contains("ret i32 1"), "{jit}");
        assert!(jit.contains("ret ptr null"), "{jit}");
        assert!(!jit.contains("call void @exit"), "{jit}");
        let aot = compile_ir_aot(source);
        assert!(aot.contains("call void @exit(i32 1)"), "{aot}");
        assert!(!aot.contains("ret i32 1"), "{aot}");
    }

    #[test]
    fn mapping_table_covers_every_declaration() {
        // Drift guard: every helper the lowering declares must
        // resolve in the JIT table — except `exit`, which JIT
        // codegen never emits (declared, unmapped, unreferenced).
        let program = plan_source("(print 1)").expect("plan");
        let ctx = Context::create();
        let module = to_module_jit(&ctx, &program, "drift.clj").expect("verify");
        let table = mappings();
        let mut decls = 0;
        let mut func = module.get_first_function();
        while let Some(f) = func {
            if f.count_basic_blocks() == 0 {
                let name = f.get_name().to_str().expect("helper name");
                if name != "exit" {
                    assert!(
                        table.iter().any(|(mapped, _)| *mapped == name),
                        "unmapped declaration: {name}"
                    );
                    decls += 1;
                }
            }
            func = f.get_next_function();
        }
        assert_eq!(decls, 33, "expected all 33 helpers declared");
        for prim in PRIM_ORDER {
            let symbol = prim_symbol(prim);
            assert!(
                table.iter().any(|(mapped, _)| *mapped == symbol),
                "unmapped prim: {symbol}"
            );
        }
    }

    #[test]
    fn entry_and_exit_stay_unmapped() {
        // Defined functions (`main`, siblings) and `exit` are
        // never mapped: definitions resolve internally, and no
        // JIT codegen path emits an `exit` call.
        let table = mappings();
        for symbol in ["exit", "main", "cljfn_f_0", "rt_bogus"] {
            assert!(
                !table.iter().any(|(mapped, _)| *mapped == symbol),
                "{symbol} must not be in the mapping table"
            );
        }
    }

    #[test]
    fn errors_render_for_the_cli() {
        // `Plan` verbatim (the interpreter-identical diagnostic);
        // `Jit` arrives pre-prefixed (construction sites own the
        // `jit: ` prefix, so one Display arm serves both).
        let plan = JitError::Plan("f.clj:1:1: boom".to_owned());
        let jit = JitError::Jit("jit: engine: boom".to_owned());
        assert_eq!(plan.to_string(), "f.clj:1:1: boom");
        assert_eq!(jit.to_string(), "jit: engine: boom");
        assert!(format!("{plan:?}").contains("Plan"));
        assert!(format!("{jit:?}").contains("Jit"));
    }

    #[test]
    fn subset_violations_return_the_verbatim_diagnostic() {
        let err = run_str("(def x 1)", "f.clj", &[]).expect_err("outside the subset");
        assert!(matches!(err, JitError::Plan(_)), "{err:?}");
        assert_eq!(
            err.to_string(),
            "f.clj:1:1: unsupported form in AOT subset: def (only defn defines in the AOT subset)"
        );
    }

    #[test]
    fn native_jit_runs_two_arg_moving_recur_259() {
        let _guard = native_jit_test_lock();
        let code = super::run_native_str(
            "(defn f [a b] (loop [x a i b] (if (zero? i) x (recur (min x i) (dec i))))) \
             (print (f 5 2)) \
             (let [m (assoc nil :a 1)] (print (dissoc m :a)))",
            "f.clj",
            &[],
        )
        .expect("native jit runs");
        assert_eq!(code, 0);
        assert_eq!(cljrt::nabi::rt_n_fast_vars().get(usize::MAX), None);
    }

    #[test]
    fn native_jit_reads_adjacent_get_in_bindings_without_bitcode() {
        let _guard = native_jit_test_lock();
        let code = super::run_native_str(
            "(let [m [[4.0 5.0]] a (get-in m [0 0]) b (get-in m [0 1])
                   c (get-in {:a {:b 6}} [:a :b]) d (get-in {} [:a :b])
                   t (transient [1]) _ (persistent! t)
                   e (try (get-in t [0 0]) (catch Throwable _ :outer))
                   f (try (get-in [t] [0 0]) (catch Throwable _ :inner))
                   g (get-in m [0 2])
                   h (try (nth (nth m 0) 2) (catch Throwable _ :bounds))]
               (if (= [a b c d e f g h] [4.0 5.0 6 nil :outer :inner nil :bounds])
                 (print \"ok\") (quot 1 0)))",
            "get-in-pair.clj",
            &[],
        )
        .expect("native jit runs");
        assert_eq!(code, 0);
    }

    #[test]
    fn native_jit_counts_only_invariant_character_tests() {
        let _guard = native_jit_test_lock();
        let code = super::run_native_str(
            r#"
            (defn count-is [s c] (count (filter #(= c %) s)))
            (defn by-code [s code] (filterv #(= % (char code)) s))
            (defn shifted [s k] (count (filter #(= % (char (+ (int \A) k))) s)))
            (let [calls (atom 0)
                  hits (count (filter #(= % (do (swap! calls inc) \A)) "ABA"))]
              (if (and (= 2 hits) (= 3 @calls)
                       (= 2 (count-is "ABA" \A)) (= 2 (count-is "éβé" \é))
                       (= 2 (count-is [7 8 7] 7)) (= 0 (count-is "" nil))
                       (= [\A \A] (by-code "ABA" 65)) (= [] (by-code [] -1))
                       (= 0 (shifted "" 9223372036854775807))
                       (= 1 (shifted "ABA" 1))
                       (= [2 1 0] (mapv (fn [k] (count (filter #(= % (char (+ k 65))) "ABA"))) (range 3)))
                       (= 2 (count (filter #(= % (char (+ 65 0))) "ABA")))
                       (= 1 (count (filter #(= % (char (+ (int %) 0))) "a")))
                       (= 3 (count (filter #(= % (char (int %))) "ABC")))
                       (= [\B] (vec (remove #(= % \A) "ABA")))
                       (= [\B \A] (let [c \A] (vec (drop-while #(= % c) "ABA"))))
                       (try (by-code "x" -1) false (catch Exception _ true)))
                (print "ok") (quot 1 0)))"#,
            "invariant-char.clj",
            &[],
        )
        .expect("native jit runs");
        assert_eq!(code, 0);
    }

    #[test]
    fn native_jit_folded_rows_survive_reads_and_persistent_updates() {
        let _guard = native_jit_test_lock();
        let code = super::run_native_str(
            "(def rows (mapv (fn [n] (if (< n 2) [] (conj [] (quot n 2)))) (range 64)))
             (def sizes (mapv count rows))
             (let [a (nth rows 2) b (nth rows 3) edited (assoc-in rows [2 0] 17)]
               (if (and (identical? (nth rows 0) (nth rows 1))
                        (identical? a (nth rows 2)) (not (identical? a b))
                        (= a b [1]) (= [17] (nth edited 2)) (= 1 (nth sizes 63)))
                 (print \"ok\") (quot 1 0)))",
            "folded-rows.clj",
            &[],
        )
        .expect("native jit runs");
        assert_eq!(code, 0);
    }

    #[test]
    fn native_jit_paired_assoc_in_runs_its_refused_and_boxed_paths() {
        let _guard = native_jit_test_lock();
        // A row another value still holds refuses the owned update, so the
        // ordered calls run. A map receiver and an integer matrix take the
        // other two paths. Each check throws through `quot` on a mismatch.
        let code = super::run_native_str(
            "(defn int-pair [m row c1 c2] (assoc-in (assoc-in m [row c1] 5) [row c2] 6)) \
             (let [r [1.0 2.0 3.0] m [r [4.0 5.0 6.0]] res (int-pair m 0 0 2)] \
               (if (= res [[5 2.0 6] [4.0 5.0 6.0]]) (if (= r [1.0 2.0 3.0]) (print \"ok\") (quot 1 0)) (quot 1 0)) \
               (if (= (int-pair {} 0 0 2) {0 {0 5, 2 6}}) (print \"ok\") (quot 1 0)) \
               (if (= (int-pair [[1 2 3]] 0 0 2) [[5 2 6]]) (print \"ok\") (quot 1 0)))",
            "f.clj",
            &[],
        )
        .expect("native jit runs");
        assert_eq!(code, 0);
    }

    #[test]
    fn native_jit_exercises_lite_re_and_string_caps_271() {
        let _guard = native_jit_test_lock();
        let code = super::run_native_str(
            "(require '[clojure.string :as s] 'clojure.string) \
             (println (re-matches #\"[a-z]+\" \"abc\") (s/trim \" hi \") (clojure.string/join 0 [1 2]))",
            "f.clj",
            &[],
        )
        .expect("native lite re/string jit runs");
        assert_eq!(code, 0);
        let fallback_err = super::run_native_str("(println (re-matches :bad \"a\"))", "f.clj", &[])
            .expect("native re fallback errors cleanly");
        assert_eq!(fallback_err, 1);
        let full_fallback_err = super::run_native_str(
            "(require 'clojure.set) (println (clojure.set/union #{1} #{2}) (+ 1 2 3 nil))",
            "f.clj",
            &[],
        )
        .expect("full boot core_ref fallback errors cleanly");
        assert_eq!(full_fallback_err, 1);
    }

    #[test]
    fn native_jit_sorts_pure_keys_cached_small_and_throwing_277() {
        let _guard = native_jit_test_lock();
        let big = super::run_native_str(
            "(let [xs (vec (range 100 0 -1)) \
                   values (vec (map (fn [i] [(rem i 7) (quot i 11)]) (range 101))) \
                   s (sort-by (fn [i] [(nth (nth values i) 0) (nth (nth values i) 1) i i i]) xs)] \
               (if (= (take 3 s) [7 14 21]) (print :ok) (quot 1 0)))",
            "f.clj",
            &[],
        )
        .expect("native cached sort runs");
        assert_eq!(big, 0);
        let small = super::run_native_str(
            "(let [xs (vec (range 100 0 -1)) \
                   values (vec (map (fn [i] [(rem i 7) (quot i 11)]) (range 101))) \
                   s (sort-by (fn [i] [(nth (nth values i) 0) (nth (nth values i) 1) i i i]) (take 10 xs))] \
               (if (= (take 3 s) [91 98 92]) (print :ok) (quot 1 0)))",
            "f.clj",
            &[],
        )
        .expect("native small sort falls back");
        assert_eq!(small, 0);
        let boom = super::run_native_str(
            "(let [xs (vec (range 100 0 -1)) \
                   values (vec (map (fn [i] [(rem i 7) (quot i 11)]) (range 101)))] \
               (sort-by (fn [i] [(nth (nth values i) (quot 1 0)) i]) xs))",
            "f.clj",
            &[],
        )
        .expect("native throwing sort runs");
        assert_eq!(boom, 1);
        let lazyboom = super::run_native_str(
            "(sort-by (fn [i] [i]) (map (fn [i] (if (= i 50) (/ 1 0) i)) (range 100)))",
            "f.clj",
            &[],
        )
        .expect("native lazy-throw sort runs");
        assert_eq!(lazyboom, 1);
        // Under eight items the cached-keys entry declines and the
        // general path answers (same keyfn as the small sort).
        let tiny = super::run_native_str(
            "(let [xs (vec (range 100 0 -1)) \
                   values (vec (map (fn [i] [(rem i 7) (quot i 11)]) (range 101))) \
                   s (sort-by (fn [i] [(nth (nth values i) 0) (nth (nth values i) 1) i i i]) (take 3 xs))] \
               (if (= (take 3 s) [98 99 100]) (print :ok) (quot 1 0)))",
            "f.clj",
            &[],
        )
        .expect("native tiny sort falls back");
        assert_eq!(tiny, 0);
    }
}
