// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Full link + execute: real `cc`/`link` against the real archive,
//! then run the binary and pin stdout/exit (the S8D corpus replay
//! generalizes this over every corpus file).

use std::path::PathBuf;
use std::process::Command;

use clj_aot::{EmitOptions, LinkOptions, compile_str};
use clj_value::Value;

fn tmp(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("clj-aot-exe-{}-{name}", std::process::id()))
}

/// The active Cargo profile dir (e.g. `<target>/debug`), supporting
/// both legacy `<target>/<profile>/deps/<bin>` and Cargo >=1.100
/// `<target>/<profile>/build/<pkg>/<hash>/out/<bin>`.
fn target_dir() -> PathBuf {
    let exe = std::env::current_exe().expect("current exe");
    let bin_dir = exe.parent().expect("test binary parent");
    if bin_dir.file_name() == Some(std::ffi::OsStr::new("deps")) {
        return bin_dir.parent().expect("profile").to_path_buf();
    }
    if let Some(profile) = bin_dir
        .file_name()
        .filter(|n| *n == "out")
        .and_then(|_| bin_dir.parent())
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .filter(|p| p.file_name() == Some(std::ffi::OsStr::new("build")))
        .and_then(|b| b.parent())
    {
        return profile.to_path_buf();
    }
    bin_dir
        .ancestors()
        .find(|p| p.join(".cargo-lock").is_file())
        .map(PathBuf::from)
        .unwrap_or_else(|| bin_dir.parent().expect("profile").to_path_buf())
}

/// Ensure the static archive exists (plain `cargo test` only builds
/// the rlib — build the staticlib on demand, cached by fingerprints).
/// Builds in an isolated `cljrt-archive` target dir with coverage
/// instrumentation stripped: sharing the test target dir would reuse
/// instrumented dependency objects, whose profile-runtime symbols no
/// plain `cc` link can resolve. Built once per test process — parallel
/// tests must never spawn competing nested cargo builds.
fn ensure_archive() -> PathBuf {
    static ARCHIVE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ARCHIVE.get_or_init(build_archive).clone()
}

struct DirLock(PathBuf);

impl Drop for DirLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

fn acquire_lock(lock_dir: &std::path::Path) -> DirLock {
    let stale = std::time::Duration::from_secs(600);
    let wait = std::time::Duration::from_millis(25);
    // Windows refuses to create a directory whose previous instance is
    // still pending deletion ("Access is denied", os error 5): a lock
    // just released by another test process. That is a held lock, not a
    // failure; a denial lasting this long is a real permission problem.
    let denied_limit = std::time::Duration::from_secs(120);
    let mut denied_since = None;
    loop {
        match std::fs::create_dir(lock_dir) {
            Ok(()) => return DirLock(lock_dir.to_path_buf()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                let expired = std::fs::metadata(lock_dir)
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > stale));
                if expired {
                    let _ = std::fs::remove_dir(lock_dir);
                    continue;
                }
                std::thread::sleep(wait);
            }
            Err(err)
                if err.kind() == std::io::ErrorKind::PermissionDenied
                    && denied_since
                        .get_or_insert_with(std::time::Instant::now)
                        .elapsed()
                        < denied_limit =>
            {
                std::thread::sleep(wait);
            }
            Err(err) => panic!("create lock {}: {err}", lock_dir.display()),
        }
    }
}

fn prune_old_published(pub_root: &std::path::Path) {
    let max_age = std::time::Duration::from_secs(3600);
    let Ok(entries) = std::fs::read_dir(pub_root) else {
        return;
    };
    for entry in entries.flatten() {
        let expired = entry
            .metadata()
            .and_then(|m| m.modified())
            .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > max_age));
        if expired {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

fn build_archive() -> PathBuf {
    let dir = target_dir();
    let name = if cfg!(windows) {
        "cljrt.lib"
    } else {
        "libcljrt.a"
    };
    let tops = dir.parent().expect("target root").join("cljrt-archive");
    let run_key = std::env::var("NEXTEST_RUN_ID")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| format!("pid-{}", std::process::id()));
    let pub_root = tops.join("published");
    let pub_dir = pub_root.join(&run_key);
    let published = pub_dir.join(name);
    if published.is_file() {
        return published;
    }
    std::fs::create_dir_all(&tops).expect("create cljrt-archive");
    let _guard = acquire_lock(&tops.join(".archive-lock"));
    if published.is_file() {
        return published;
    }
    let archive = tops.join("debug").join(name);
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates")
        .parent()
        .expect("workspace")
        .join("Cargo.toml");
    let mut cmd = Command::new("cargo");
    cmd.args(["build", "--locked", "-p", "clj-rt", "--manifest-path"])
        .arg(&manifest)
        .arg("--target-dir")
        .arg(&tops);
    cmd.env_remove("RUSTC_WRAPPER")
        .env_remove("LLVM_PROFILE_FILE");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().contains("LLVM_COV") {
            cmd.env_remove(key);
        }
    }
    let built = cmd.status().expect("run cargo build");
    assert!(built.success(), "cargo build -p clj-rt failed");
    assert!(archive.is_file(), "missing {}", archive.display());
    std::fs::create_dir_all(&pub_dir).expect("create published dir");
    let staged = pub_dir.join(format!(".tmp-{}-{name}", std::process::id()));
    std::fs::copy(&archive, &staged).expect("stage runtime archive");
    std::fs::rename(&staged, &published).expect("publish runtime archive");
    prune_old_published(&pub_root);
    published
}

fn exe_suffix() -> &'static str {
    if cfg!(windows) { ".exe" } else { "" }
}

/// Build `source` to a binary and run it (stdout + exit pinned).
fn build_and_run(name: &str, source: &str) -> (String, String, i32) {
    let dir = tmp(name);
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let out = dir.join(format!("prog{}", exe_suffix()));
    compile_str(
        source,
        "f.clj",
        &out,
        &EmitOptions::default(),
        &LinkOptions {
            runtime_archive: Some(ensure_archive()),
            exe_dir: dir.clone(),
            linker: None,
            keep_symbols: false,
            portable: false,
        },
    )
    .expect("compile");
    let ran = Command::new(&out).output().expect("run binary");
    let code = ran.status.code().expect("exit code");
    let stdout = String::from_utf8_lossy(&ran.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&ran.stderr).into_owned();
    if code != 0 || !stderr.is_empty() {
        eprintln!("binary failed: {code} stdout={stdout:?} stderr={stderr:?}");
    }
    std::fs::remove_dir_all(&dir).expect("cleanup");
    (stdout, stderr, code)
}

#[test]
fn linked_binary_prints() {
    let (stdout, stderr, code) =
        build_and_run("hello", "(defn f [x] (+ x 1)) (print (f 41) \"done\")");
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("42 done", "", 0));
}

#[test]
fn linked_binary_runs_control_flow() {
    let (stdout, stderr, code) = build_and_run(
        "control",
        "(let [x 7] (if (> x 5) (print \"big\" x) (print \"small\"))) (print (nth [1 2] 1))",
    );
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("big 72", "", 0));
}

#[test]
fn linked_binary_survives_untaken_let_branches() {
    // T73 item 9: a `let` in an untaken branch never stores — the
    // scope-end drop must see nil-inited slots, not stack garbage
    // (pre-fix: correct stdout, then SIGABRT/SIGSEGV in teardown).
    let (stdout, stderr, code) = build_and_run(
        "cond-let",
        "(defn f [c] (if c (let [x 1] x) (let [y 2] y))) \
         (print (f false) (f true) (if false (let [z 3] z) 4))",
    );
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("2 1 4", "", 0));
}

#[test]
fn linked_binary_flows_keywords() {
    // T73 item 8: keywords are subset values — the vector-001
    // shape that used to fail the build with `unsupported form
    // in AOT subset: :miss` (JVM prints the same line).
    let (stdout, stderr, code) = build_and_run(
        "keyword",
        "(print [(get [1 2] 5 :miss) (= :a :a) (= :a :b) :x :u/id])",
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[:miss true false :x :u/id]", "", 0)
    );
}

#[test]
fn linked_binary_runs_slice_a_forms() {
    // Slice A: `cond`/`and`/`or`/`when`/`when-not` desugar with
    // short-circuit semantics (the trailing statements print
    // nothing — their branches never evaluate), `long`/`int` cast
    // through the shared natives (JVM prints the same line).
    let (stdout, stderr, code) = build_and_run(
        "slice-a",
        "(print (cond false 1 (= 1 2) 2 :else 3) (and 1 2) (and 1 nil 3) \
         (or false nil 7) (or) (when (> 2 1) \"y\") (when-not (= 1 1) \"n\") \
         (long 5.9) (int 7) (clojure.core/when true :q)) \
         (and false (print \"X\")) (or true (print \"Y\")) (when false (print \"W\")) \
         (cond true 1 false (print \"Z\"))",
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("3 2 nil 7 nil y nil 5 7 :q", "", 0)
    );
}

#[test]
fn linked_binary_reports_runtime_errors() {
    let (stdout, stderr, code) = build_and_run("divzero", "(print (quot 1 0))");
    assert_eq!(stdout, "");
    assert_eq!(code, 1);
    assert_eq!(
        stderr,
        "f.clj:1:8: java.lang.ArithmeticException: / by zero\n"
    );
}

/// `build_str` in `mode`, then run the binary with `args`.
fn build_mode_and_run(name: &str, source: &str, args: &[&str]) -> (String, String, i32, String) {
    let dir = tmp(name);
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let out = dir.join(format!("prog{}", exe_suffix()));
    let report = clj_aot::build_str(
        source,
        "f.clj",
        &out,
        &EmitOptions::default(),
        &LinkOptions {
            runtime_archive: Some(ensure_archive()),
            exe_dir: dir.clone(),
            linker: None,
            keep_symbols: false,
            portable: false,
        },
        clj_aot::BuildMode::Mixed,
    )
    .expect("build");
    let ran = Command::new(&out).args(args).output().expect("run binary");
    std::fs::remove_dir_all(&dir).expect("cleanup");
    (
        String::from_utf8_lossy(&ran.stdout).into_owned(),
        String::from_utf8_lossy(&ran.stderr).into_owned(),
        ran.status.code().expect("exit code"),
        report,
    )
}

#[test]
fn mixed_binary_interns_natives_and_runs_embedded_256() {
    // `add` (arity 2) and `twice` (arity 1, calls `add`) go native;
    // `fmt` and the tops stay embedded and call them through vars.
    let source = "(defn add [a b] (+ a b))\n\
                  (defn twice [x] (add x x))\n\
                  (defn fmt [x] (str \"<\" x \">\"))\n\
                  (println (fmt (twice (add 1 2))) *command-line-args*)\n\
                  (print (try (add :a 1) (catch ClassCastException _ :cce)))\n\
                  (eval '(def zz 5))\n(print zz)\n";
    // `zz` only exists at run time (via `eval`), so the native front
    // end cannot analyze the last form: the mixed path takes over.
    let (stdout, stderr, code, report) = build_mode_and_run("mixed", source, &["x"]);
    assert!(
        report.starts_with("aot: native 2/3 defns, embedded 5 top-level forms (native: front end"),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("<6> (x)\n:cce5", "", 0)
    );
    // Without the runtime-only var the whole program goes native.
    let native = source.replace("(eval '(def zz 5))\n(print zz)\n", "");
    let (stdout, stderr, code, report) = build_mode_and_run("native", &native, &["x"]);
    assert_eq!(
        report,
        format!(
            "aot: native 3/3 defns, embedded 0 top-level forms, {}",
            clj_aot::helpers_summary()
        )
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("<6> (x)\n:cce", "", 0)
    );
}

#[test]
fn mixed_binary_native_failure_exits_like_run_256() {
    let (stdout, stderr, code, _) =
        build_mode_and_run("mixed-fail", "(defn f [v] (nth v 3))\n(f [1])\n", &[]);
    assert_eq!(stdout, "");
    assert_eq!(code, 1);
    assert!(stderr.starts_with("f.clj:"), "{stderr}");
    assert!(stderr.contains("IndexOutOfBoundsException"), "{stderr}");
}

#[test]
fn native_binary_resolves_persistent_queue_empty() {
    let source = "\
(defn queue [] clojure.lang.PersistentQueue/EMPTY)
(let [q (conj (queue) 1 2)]
  (println [(identical? (queue) clojure.lang.PersistentQueue/EMPTY)
            (vector? q) (peek q) (peek (pop q)) (count (queue))
            (= '(1 2) (seq q))]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("queue-empty", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[true false 1 2 0 true]\n", "", 0)
    );
}

#[test]
fn native_assoc_reads_the_collection_before_consuming_it() {
    let source = "\
(defn fill [v]
  (loop [i 1 out v]
    (if (= i (count out)) out
        (recur (inc i)
               (assoc out i (if (nth out (dec i)) false true))))))
(let [base [true true true true]]
  (println [(fill base) base]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("assoc-last-read", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[[true false true false] [true true true true]]\n", "", 0)
    );

    let rebound = source.replace(
        "(fill base)",
        "(with-redefs [assoc (fn [v _ _] v)] (fill base))",
    );
    let (stdout, stderr, code, report) = build_mode_and_run("assoc-redefined", &rebound, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[[true true true true] [true true true true]]\n", "", 0)
    );
}

#[test]
fn native_indexed_loops_respect_windows_and_shortest_input() {
    let source = r#"
(defn pairs [xs ys] (mapv (fn [x y] [x y]) xs ys))
(let [xs (subvec [99 -1 2 3 98] 1 4)
      ys (subvec [4.5 -0.0 6.5 9.0] 1 3)]
  (println [(pairs xs ys) (pairs "abc" xs) (pairs ys "abc")
            (pairs [] xs) (pairs [nil :k] (range 7 11))
            (pairs "éλ" [1 2]) (pairs (range 3) (range 9 2 -2))
            (filterv (fn [x] (neg? x)) xs)
            (reduce (fn [s c] (str s c)) "" "A0")]))
"#;
    let (stdout, stderr, code, _) = build_mode_and_run("indexed-plans", source, &[]);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(
        stdout,
        "[[[-1 -0.0] [2 6.5]] [[a -1] [b 2] [c 3]] [[-0.0 a] [6.5 b]] [] [[nil 7] [:k 8]] [[é 1] [λ 2]] [[0 9] [1 7] [2 5]] [-1] A0]\n"
    );
}

#[test]
fn native_hof_array_reads_require_an_array() {
    let source = r#"
(defn values [xs n] (mapv (fn [i] (aget xs i)) (range n)))
(defn total [xs n] (reduce (fn [a i] (+ a (aget xs i))) 0 (range n)))
(doseq [xs [[3 7] "37" (int-array [3 7]) (double-array [3.0 7.0])]]
  (println (try (values xs 2) (catch IllegalArgumentException _ :not-array))
           (try (total xs 2) (catch IllegalArgumentException _ :not-array))))
(println (try (values (long-array [3]) 2)
              (catch ArrayIndexOutOfBoundsException _ :bounds)))
"#;
    let (stdout, stderr, code, report) = build_mode_and_run("hof-array-read", source, &[]);
    assert!(
        report.starts_with("aot: native 2/2 defns, embedded 0 "),
        "{report}"
    );
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(
        stdout,
        ":not-array :not-array\n:not-array :not-array\n[3 7] 10\n[3.0 7.0] 10.0\n:bounds\n"
    );
}

#[test]
fn native_array_stores_preserve_aliases_errors_and_redefinitions() {
    let source = r#"
(defn put [a i x] (aset a i x))
(defn collect [t a]
  (loop [i 0 sum 0]
    (if (< i 2)
      (do (conj! t i) (recur (inc i) (+ sum (aget a i))))
      sum)))
(let [a (int-array [3]) alias a b (double-array [0.0]) c (long-array [0])
      t (transient [])]
  (println [(put alias 0 4) (aget a 0) (put b 0 4.5) (put c 0 9876543210)
            (try (put a 1 4) (catch ArrayIndexOutOfBoundsException _ :bounds))
            (try (put a 1 2147483648) (catch ArithmeticException _ :overflow))
            (try (put b 0 2) (catch IllegalArgumentException _ :type))
            (aget b 0) (aget c 0)
            (try (collect t a) (catch ArrayIndexOutOfBoundsException _ :bounds))
            (persistent! t)]))
"#;
    for (name, src, first) in [
        ("array-store", source.to_owned(), "4 4"),
        (
            "array-store-rebound",
            source.replace(
                "(put alias 0 4)",
                "(with-redefs [aset (fn [_ _ _] 7)] (put alias 0 4))",
            ),
            "7 3",
        ),
    ] {
        let (stdout, stderr, code, report) = build_mode_and_run(name, &src, &[]);
        assert!(
            report.starts_with("aot: native 2/2 defns, embedded 0 "),
            "{report}"
        );
        assert_eq!((code, stderr.as_str()), (0, ""));
        assert_eq!(
            stdout,
            format!(
                "[{first} 4.5 9876543210 :bounds :overflow :type 4.5 9876543210 :bounds [0 1]]\n"
            )
        );
    }
}

#[test]
fn native_scalar_array_reads_preserve_fallbacks_and_redefinitions() {
    let source = "\
(defn isum [xs n]
  (loop [i 0 sum 0]
    (if (< i n)
      (recur (inc i) (+ sum (aget xs i)))
      sum)))
(defn dsum [xs n]
  (loop [i 0 sum 0.0]
    (if (< i n)
      (recur (inc i) (+ sum (aget xs i)))
      sum)))
(let [ints (int-array [3 4 5])
      objects (object-array [3 \"x\" 5])
      doubles (double-array [1.25 2.5 3.75])]
  (println [(isum ints 3)
            (dsum doubles 3)
            (try (isum ints 4)
                 (catch ArrayIndexOutOfBoundsException _ :bounds))
            (try (isum [3 4 5] 3)
                 (catch Throwable _ :not-array))
            (try (isum objects 3)
                 (catch Throwable _ :object-fallback))]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("scalar-array-read", source, &[]);
    assert!(
        report.starts_with("aot: native 2/2 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[12 7.5 :bounds :not-array :object-fallback]\n", "", 0)
    );

    let rebound = source.replace(
        "(isum ints 3)",
        "(with-redefs [aget (fn [_ _] 7)] (isum ints 3))",
    );
    let (stdout, stderr, code, report) =
        build_mode_and_run("scalar-array-read-rebound", &rebound, &[]);
    assert!(
        report.starts_with("aot: native 2/2 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[21 7.5 :bounds :not-array :object-fallback]\n", "", 0)
    );
}

#[test]
fn native_map_indexed_vector_stages_keep_indices_and_fallbacks() {
    let source = "\
(defn indexed [xs]
  (vec (map-indexed (fn [i x] [i x]) xs)))
(defn named-indexed [xs]
  (vec (map-indexed vector xs)))
(defn indexed-into [xs]
  (into {} (map-indexed vector xs)))
(println [(indexed [7 9])
          (indexed (range 4))
          (named-indexed [10 20])
          [(get (indexed-into [30 40]) 0)
           (get (indexed-into (range 3)) 2)]
          (vec (map-indexed vector '(3 4)))
          (count (map-indexed (fn [i x] [i x]) [1 2 3]))])
";
    let (stdout, stderr, code, report) = build_mode_and_run("map-indexed-vector", source, &[]);
    assert!(
        report.starts_with("aot: native 3/3 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[0 7] [1 9]] [[0 0] [1 1] [2 2] [3 3]] [[0 10] [1 20]] [30 2] [[0 3] [1 4]] 3]\n",
            "",
            0
        )
    );
}

#[test]
fn native_assoc_still_fuses_an_indexed_increment() {
    let source = "\
(defn bump [v]
  (loop [i 0 out v]
    (if (= i (count out)) out
        (recur (inc i) (assoc out i (inc (nth out i)))))))
(let [base [0 5 7]]
  (println [(bump base) base]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("assoc-indexed-inc", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}",
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[[1 6 8] [0 5 7]]\n", "", 0),
    );
}

#[test]
fn native_assoc_in_reads_and_then_moves_the_matrix() {
    let source = "\
(defn bump [m]
  (loop [i 0 out m]
    (if (= i (count out)) out
        (recur (inc i) (assoc-in out [i 0] (inc (get-in out [i 0])))))))
(let [base [[2.0 3.0] [4.0 5.0]]]
  (println [(bump [[2.0]]) (bump base) base
            (with-redefs [assoc-in (fn [m _ _] m)] (bump base))]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("assoc-in-last-read", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[3.0]] [[3.0 3.0] [5.0 5.0]] [[2.0 3.0] [4.0 5.0]] [[2.0 3.0] [4.0 5.0]]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_adjacent_assoc_in_pair_executes_fused_arithmetic_and_fallbacks() {
    let source = "\
(defn rotate [m row p q c s a b]
  (assoc-in (assoc-in m [row p] (- (* c a) (* s b)))
            [row q] (+ (* s a) (* c b))))
(println [(assoc-in (assoc-in [[1.0 2.0 3.0]] [0 0]
                             (- (* 0.5 2.0) (* 0.5 4.0)))
                   [0 2] (+ (* 0.5 2.0) (* 0.5 4.0)))
            (rotate [[1.0 2.0 3.0]] 0 0 2 0.5 0.5 2.0 4.0)
            (let [m [[1.0 2.0 3.0]] shared m]
              [(rotate m 0 0 2 0.5 0.5 2.0 4.0) shared])
            (rotate [[1.0 2.0 3.0]] 0 0 2 0.5 1 2 4)
            (rotate [[1.0 2.0]] 0 2 3 0.5 0.5 2.0 4.0)
            (rotate [[1.0 2.0 3.0]] 0 1 1 0.5 0.5 2.0 4.0)
            (rotate [[1 2 3]] 0 0 2 0.5 0.5 2.0 4.0)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("assoc-in-pair-arithmetic", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[-1.0 2.0 3.0]] [[-1.0 2.0 3.0]] [[[-1.0 2.0 3.0]] [[1.0 2.0 3.0]]] [[-3.0 2.0 4.0]] [[1.0 2.0 -1.0 3.0]] [[1.0 3.0 3.0]] [[-1.0 2 3.0]]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_adjacent_assoc_in_pair_keeps_order_and_fallbacks() {
    let source = "\
(defn pair [m row c1 c2 a b]
  (assoc-in (assoc-in m [row c1] a) [row c2] b))
(println [(pair [[1.0 2.0 3.0]] 0 0 2 8.0 9.0)
          (pair [[1.0 2.0]] 0 2 3 8.0 9.0)
          (pair [[1.0 2.0 3.0]] 0 1 1 8.0 9.0)
          (with-redefs [assoc-in (fn [m _ _] m)]
            (pair [[1.0 2.0 3.0]] 0 0 2 8.0 9.0))])
";
    let (stdout, stderr, code, report) = build_mode_and_run("assoc-in-pair", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[8.0 2.0 9.0]] [[1.0 2.0 8.0 9.0]] [[1.0 9.0 3.0]] [[1.0 2.0 3.0]]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_sum_reads_two_key_paths_and_preserves_get_in_fallbacks() {
    let source = "\
(defn sum-column [m row col]
  (loop [i 0 total 0]
    (if (< i 2)
      (recur (inc i) (+ total (get-in m [(+ row i) col])))
      total)))
(defn count-column [m]
  (loop [i 0 n 0]
    (if (< i 2)
      (recur (inc i) (if (get-in m [i 1]) (inc n) n))
      n)))
(println [(sum-column [[2 3] [4 5]] 0 1)
          (sum-column [[2 3] [4 5]] 4294967296 4294967297)
          (sum-column {0 {:x 3} 1 {:x 5}} 0 :x)
          (sum-column (subvec [[0] [2 3] [4 5]] 1) 0 1)
          (count-column [[1] [nil nil]])
          (count-column [\"ab\" nil])
          (with-redefs [get-in (fn [_ _] 10)] (sum-column nil 0 1))])
";
    let (stdout, stderr, code, report) = build_mode_and_run("two-key-scalar-read", source, &[]);
    assert!(
        report.starts_with("aot: native 2/2 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[8 8 8 8 0 1 20]\n", "", 0)
    );
}

#[test]
fn scalar_reduce_pairs_same_row_reads_and_falls_back_for_generic_rows() {
    let source = "\
(defn dot-column [m p q]
  (reduce (fn [sum row]
            (+ sum (* (get-in m [row p]) (get-in m [row q]))))
          0.0 (range (count m))))
(println [(dot-column [[3.0 4.0] [5.0 6.0]] 0 1)
          (dot-column [[3.0 4.0] [5.0 6.0]] 0 0)
          (dot-column {0 [3.0 4.0] 1 [5.0 6.0]} 0 1)
          (dot-column [{:a 3.0 :b 4.0} {:a 5.0 :b 6.0}] :a :b)
          (try (dot-column [[3.0] [5.0]] 0 1)
               (catch Exception _ :fallback))])
";
    let (stdout, stderr, code, report) = build_mode_and_run("scalar-get-in-pair", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[42.0 34.0 42.0 42.0 :fallback]\n", "", 0)
    );
}

#[test]
fn adjacent_scalar_dot_reductions_fuse_and_preserve_fallbacks() {
    let source = "\
(defn dot3 [m n p q]
  (let [pp (reduce (fn [sum row]
                     (+ sum (* (get-in m [row p]) (get-in m [row p]))))
                   0.0 (range n))
        qq (reduce (fn [sum row]
                     (+ sum (* (get-in m [row q]) (get-in m [row q]))))
                   0.0 (range n))
        pq (reduce (fn [sum row]
                     (+ sum (* (get-in m [row p]) (get-in m [row q]))))
                   0.0 (range n))]
    [pp qq pq]))
(println [(dot3 [[3.0 4.0] [5.0 6.0]] 2 0 1)
          (dot3 {0 [3.0 4.0] 1 [5.0 6.0]} 2 0 1)
          (dot3 [{0 3.0 1 4.0} {0 5.0 1 6.0}] 2 0 1)
          (try (dot3 [[3.0] [5.0]] 2 0 1)
               (catch Exception _ :fallback))])
";
    let (stdout, stderr, code, report) = build_mode_and_run("scalar-dot3", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[34.0 52.0 42.0] [34.0 52.0 42.0] [34.0 52.0 42.0] :fallback]\n",
            "",
            0
        )
    );
}

#[test]
fn reduce_fuses_pure_two_column_double_transforms() {
    let source = "\
(defn rotate-cols [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* c x) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(println [(rotate-cols [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (let [m [[1.0 2.0] [3.0 4.0]] shared m]
            [(rotate-cols m 2 0 1 2.0 3.0) shared])
          (rotate-cols [[1 2] [3 4]] 2 0 1 2.0 3.0)])
";
    let dir = tmp("pair-linear-transform-ir");
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let ir_path = dir.join("program.ll");
    clj_aot::build_str(
        source,
        "f.clj",
        &dir.join("unused"),
        &EmitOptions {
            emit_ir: Some(ir_path.clone()),
            emit_obj: None,
        },
        &LinkOptions {
            exe_dir: dir.clone(),
            ..LinkOptions::default()
        },
        clj_aot::BuildMode::Mixed,
    )
    .expect("emit pair-linear transform IR");
    let ir = std::fs::read_to_string(&ir_path).expect("read emitted IR");
    assert!(
        ir.matches("@rt_n_matrix_pair_linear_update(").count() >= 2,
        "{ir}"
    );
    std::fs::remove_dir_all(&dir).expect("cleanup");

    let (stdout, stderr, code, report) = build_mode_and_run("pair-linear-transform", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[-4.0 7.0] [-6.0 17.0]] [[[-4.0 7.0] [-6.0 17.0]] [[1.0 2.0] [3.0 4.0]]] [[-4.0 7.0] [-6.0 17.0]]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_adjacent_get_in_reads_preserve_flat_and_general_fallbacks() {
    let source = "\
(defn pair [m row c1 c2]
  (let [a (get-in m [row c1])
        b (get-in m [row c2])]
    [a b]))
(println [(pair [[4.0 5.0]] 0 0 1)
          (pair [[4.0]] 0 0 1)
          (pair {0 {:a 6 :b 7}} 0 :a :b)])
";
    let (stdout, stderr, code, report) = build_mode_and_run("get-in-pair", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[[4.0 5.0] [4.0 nil] [6 7]]\n", "", 0)
    );
}

#[test]
fn native_adjacent_get_in_reads_follow_the_current_root() {
    let source = "\
(defn pair [m]
  (let [a (get-in m [0 0]) b (get-in m [0 1])] [a b]))
(let [m [[4.0 5.0]]]
  (prn [(pair m)
        (with-redefs [get-in (fn [_ path] (last path))] (pair m))
        (pair m)]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("get-in-pair-redefs", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[[4.0 5.0] [0 1] [4.0 5.0]]\n", "", 0)
    );
}

#[test]
fn native_deque_members_preserve_other_receivers_and_errors() {
    let source = "\
(defn empty-member [x] (.isEmpty x))
(defn add-member [x v] (.addLast x v))
(let [q (java.util.ArrayDeque.) name (str \"peekLast\")]
  (println [(empty-member q) (empty-member [1])
            (add-member q 7) (.peekLast q)
            (clojure.core/__meth* name q) (.peekLast (identity q))
            (letfn [(f [] 0)] (if (empty-member q) (.peekLast f) :kept))
            (try (add-member q nil) (catch NullPointerException _ :nil))
            (.pollLast q) (empty-member q)]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("deque-members", source, &[]);
    assert!(
        report.starts_with("aot: native 2/2 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[true false true 7 7 7 :kept :nil 7 true]\n", "", 0)
    );
}

#[test]
fn native_reversed_double_fold_keeps_order_and_generic_reducers() {
    let source = "\
(defn polynomial [factor xs]
  (reduce (fn [acc item] (+ (* acc factor) item)) 0.0 (reverse xs)))
(let [xs [1.0 2.0 3.0] factor 2.0 calls (atom [])]
  (println [(polynomial factor xs)
            (polynomial -2 xs) (polynomial 2 [1 2 3])
            (polynomial 2 '(1.0 2.0 3.0)) (polynomial nil [])
            (reduce (fn [acc item] (+ (* acc factor) item)) 0.0 (reverse xs))
            (reduce (fn [acc item] (+ (* acc factor) item)) 0.0 (reverse (identity xs)))
            (let [ys []]
              (letfn [(scale [] 2)]
                (reduce (fn [acc item] (+ (* acc scale) item)) 0.0 (reverse ys))))
            (reduce (fn [acc item] (+ acc item)) 0.0 xs)
            (reduce (fn [acc item] (- acc item)) 0.0 (reverse xs))
            (reduce (fn [acc item] (+ acc item)) 0.0 (reverse xs))
            (reduce (fn [acc item] (swap! calls conj item) (+ acc item)) 0.0 (reverse xs))
            @calls
            (reduce (fn ([acc item] (+ acc item)) ([acc] acc)) 0.0 (reverse xs))
            (reduce (fn [acc item & _] (+ acc item)) 0.0 (reverse xs))]))
";
    let (stdout, stderr, code, report) = build_mode_and_run("reversed-double-fold", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[17.0 9.0 17.0 17.0 0.0 17.0 17.0 0.0 6.0 -6.0 6.0 6.0 [3.0 2.0 1.0] 6.0 6.0]\n",
            "",
            0
        )
    );

    let source = "\
(defn polynomial [factor xs]
  (reduce (fn [acc item] (+ (* acc factor) item)) 0.0 (reverse xs)))
(println (with-redefs [reverse identity] (polynomial 2 [1.0 2.0 3.0])))
";
    let (stdout, stderr, code, _) =
        build_mode_and_run("reversed-double-fold-redefined", source, &[]);
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("11.0\n", "", 0));

    let source = "\
(require 'clojure.java.io)
(defn polynomial [factor xs]
  (reduce (fn [acc item] (+ (* acc factor) item)) 0.0 (reverse xs)))
(println (polynomial 2 [1.0 2.0 3.0]))
";
    let (stdout, stderr, code, _) = build_mode_and_run("reversed-double-fold-full", source, &[]);
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("17.0\n", "", 0));
}

#[test]
fn native_reduce_inlines_a_destructured_accumulator() {
    let source = "\
(defn fold-items [items start]
  (reduce (fn [[out total] x]
            (if (= x 4) (reduced [out total]) [(conj out x) (+ total x)]))
          start items))
(let [start [[0] 0]]
  (println [(fold-items [1 2 4 9] start)
            (fold-items '(1 2 4 9) start)
            (with-redefs [reduce (fn [_ init _] init)]
              (fold-items [1 2 4 9] start))
            start]))
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("reduce-destructured-accumulator", source, &[]);
    assert!(
        report.starts_with("aot: native 1/1 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[[[0 1 2] 3] [[0 1 2] 3] [[0] 0] [[0] 0]]\n", "", 0)
    );
}

#[test]
fn native_binary_runs_assoc_conj_and_fx_259() {
    let source = "\
(let [t (transient [[1] [2]])
      k 1
      x 9
      r (assoc! t 0 (conj (nth t 0) x))]
  (assoc! r k (conj (nth r k) [x]))
  (pop! (transient [1 2]))
  (assoc! (transient [1 2]) 0 9)
  (println (persistent! r)))
";
    let (stdout, stderr, code, report) = build_mode_and_run("assoc-conj-fx", source, &[]);
    assert_eq!(
        report,
        format!(
            "aot: native 0/0 defns, embedded 0 top-level forms, {}",
            clj_aot::helpers_summary()
        )
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[[1 9] [2 [9]]]\n", "", 0)
    );
}

#[test]
fn native_binary_runs_nested_loop_move_and_string_preds() {
    let source = "\
(require '[clojure.string :as str])
(defn sweep [words w]
  (loop [k 0 stack [] best -1]
    (if (= k (count words))
      [best (count stack)]
      (let [cur (nth words k)
            stack (loop [st stack]
                    (if (and (seq st)
                             (not (str/starts-with? w (peek st))))
                      (recur (pop st))
                      st))
            best (if (and (seq stack)
                          (str/ends-with? cur \"b\")
                          (str/includes? cur \"a\"))
                   k
                   best)]
        (recur (inc k) (conj stack cur) best)))))
(println (sweep [\"a\" \"ab\" \"c\"] \"ab\")
         (try (str/starts-with? nil \"a\") (catch Exception _ :npe))
         (with-redefs [str/starts-with? (fn [_ _] true)]
           (str/starts-with? \"a\" \"z\")))
";
    let (stdout, stderr, code, _report) = build_mode_and_run("nested-loop-str", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[1 3] :npe true\n", "", 0)
    );
}

#[test]
fn native_binary_preserves_nested_or_defaults_and_assoc_miss_parity() {
    let source = "\
(defn nested-vec-or []
  (loop [n 1 acc nil]
    (if (zero? n)
      acc
      (let [x [10 20]
            [_ {:keys [b] :or {b x}}] [x {}]]
        (recur 0 b)))))
(defn nested-map-or []
  (loop [n 1 acc nil]
    (if (zero? n)
      acc
      (let [x [30 40]
            {a :a {:keys [b] :or {b x}} :k} {:a x :k {}}]
        (recur 0 [a b])))))
(println (nested-vec-or)
         (nested-map-or)
         (try (assoc 2 3 4) (catch Exception _ :err))
         (try (* {} :k (count [1 2])) (catch Exception _ :err)))
";
    let (stdout, stderr, code, _report) = build_mode_and_run("nested-or-assoc-miss", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[10 20] [[30 40] [30 40]] :err :err\n", "", 0)
    );
}

#[test]
fn native_binary_exercises_lite_ns_stdin_and_full_cli() {
    use std::io::Write;
    use std::process::Stdio;

    let dir = tmp("lite-stdin");
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let out = dir.join(format!("prog{}", exe_suffix()));
    let lite_src = "\
(ns demo.app (:require [clojure.string :as s]))
(println (read-line) (s/join \",\" *command-line-args*))
";
    let report = clj_aot::build_str(
        lite_src,
        "f.clj",
        &out,
        &EmitOptions::default(),
        &LinkOptions {
            runtime_archive: Some(ensure_archive()),
            exe_dir: dir.clone(),
            linker: None,
            keep_symbols: false,
            portable: false,
        },
        clj_aot::BuildMode::Mixed,
    )
    .expect("compile lite stdin");
    assert!(report.starts_with("aot: native "), "{report}");
    let mut child = Command::new(&out)
        .args(["x", "y"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn lite");
    child
        .stdin
        .take()
        .expect("stdin pipe")
        .write_all(b"hi\n")
        .expect("write stdin");
    let ran = child.wait_with_output().expect("wait lite");
    std::fs::remove_dir_all(&dir).expect("cleanup");
    assert_eq!(
        (
            String::from_utf8_lossy(&ran.stdout).into_owned().as_str(),
            String::from_utf8_lossy(&ran.stderr).into_owned().as_str(),
            ran.status.code()
        ),
        ("hi x,y\n", "", Some(0))
    );

    let req_src = "\
(require 'clojure.string '[clojure.string :as rq] '[clojure.string :refer [trim]])
(println (trim (rq/join \",\" [(Long/parseLong \"7\") (instance? Long 1)])))
";
    let (stdout, stderr, code, _report) = build_mode_and_run("lite-require-string", req_src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("7,true\n", "", 0)
    );

    let caps_src = "\
(println (deref (atom [(re-find #\"a+\" \"baa\") (re-matches #\"a+\" \"aa\") (vec (take 2 (map inc [1 2]))) (Long/parseLong \"7\")])))
";
    let (stdout, stderr, code, _report) =
        build_mode_and_run("lite-caps-seq-re-host", caps_src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[aa aa [2 3] 7]\n", "", 0)
    );

    let lite_str_src = "\
(ns demo.str (:require [clojure.string :as s]))
(println (s/blank? \" \") (vec *command-line-args*))
";
    let (stdout, stderr, code, _report) = build_mode_and_run("lite-str-cli", lite_str_src, &["a"]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("true [a]\n", "", 0)
    );

    let full_src = "\
(ns demo.full (:require [clojure.walk :as w]))
(println (w/postwalk identity [1 2]) (vec *command-line-args*))
";
    let (stdout, stderr, code, _report) = build_mode_and_run("full-ns-cli", full_src, &["a"]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[1 2] [a]\n", "", 0)
    );

    let full_err_src = "(println (eval '(/ 1 0)))";
    let (stdout, stderr, code, _report) = build_mode_and_run("full-err", full_err_src, &[]);
    assert_eq!(stdout, "");
    assert_eq!(code, 1);
    assert!(stderr.contains("ArithmeticException"), "{stderr}");

    let scalar_src = "\
(defn step [x] (+ x 1))
(defn run-scalar [s u pairs]
  (let [t (transient [])]
    (loop [i 0 acc 0]
      (if (< i 20)
        (do
          (conj! t i)
          (if (> i 0) (assoc! t (- i 1) (* i 2)) nil)
          (recur (step i) (+ acc (if (= (nth s (mod i (count s))) \\a) 1 0))))
        (do
          (pop! t)
          [acc
           (count (persistent! t))
           (loop [j 0 uacc 0]
             (if (< j (count u))
               (recur (+ j 1) (+ uacc (if (= (nth u j) \\é) 10 1)))
               uacc))
           (loop [k 0 pacc 0]
             (if (< k (count pairs))
               (let [[a b] (nth pairs k)]
                 (recur (+ k 1) (+ pacc a b)))
               pacc))
           (loop [m 0 hi 0 lo 1000]
             (if (< m 20)
               (recur (+ m 1) (max hi (rem (* m 37) 101)) (min lo (rem (* m 53) 97)))
               (+ hi lo)))])))))
(println (run-scalar \"aba\" \"aé\" [[3 4] [5 6]]))
";
    let (stdout, stderr, code, _report) = build_mode_and_run("scalar-271", scalar_src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[13 19 11 18 97]\n", "", 0)
    );
}

#[test]
fn native_binary_maps_packed_vectors_and_restarts_on_type_change() {
    let source = "(def weights [4 5 6])
                  (def offset (+ 1 1))
                  (def ^:dynamic *weight* 1)
                  (defn add-weights [extra]
                    (mapv (fn [i] (+ (nth weights i) extra offset)) (range 3)))
                  (println (mapv (fn [x] (+ x 1)) [4 5 6])
                           (mapv (fn [x y] (+ x y)) [0.5 1.5 2.5] (range 2))
                           (mapv (fn [x] (if (zero? x) x (> x 1))) (range 3)))
                  (println (add-weights 3) (mapv (fn [x] (inc x)) []))
                  (println (reduce (fn [a x] (+ a x)) 8 [])
                           (every? (fn [x] (pos? x)) [])
                           (count (filter (fn [x] (pos? x)) [])))
                  (binding [*weight* 3]
                    (println (mapv (fn [x] (+ x *weight*)) [1 2])))
                  (letfn [(f [] 8)]
                    (println (mapv (fn [x] (if f (inc x) x)) [2 4])))";
    let (stdout, stderr, code, _) = build_mode_and_run("packed-mapv", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[5 6 7] [0.5 2.5] [0 false true]\n[9 10 11] []\n8 true 0\n[4 5]\n[3 5]\n",
            "",
            0
        )
    );
}

#[test]
fn native_loops_walk_small_and_sorted_maps_by_entry() {
    // Shaped and sorted maps loop by index (entries in seq order);
    // a hash trie keeps the general walk. `[k v]` reads each entry.
    let source = "(def small {:a 1 :b 2 :c 3})
                  (def jobs (sorted-map 3 {:s \"BG\"} 1 {:s \"ST\"} 2 {:s \"FG\"}))
                  (def big (zipmap (range 40) (range 40)))
                  (println (some (fn [[k v]] (when (= (:s v) \"FG\") k)) jobs)
                           (some (fn [[k v]] (when (= v 9) k)) small)
                           (mapv (fn [[k v]] (str k \"=\" (:s v))) jobs)
                           (mapv (fn [[k v]] [v k]) small)
                           (every? (fn [[k v]] (pos? v)) small)
                           (filterv (fn [[k v]] (odd? v)) small))
                  (println (reduce + (map (fn [[k v]] (* k v)) big))
                           (some (fn [[k v]] (when (= v 39) k)) big)
                           (vec (for [[k v] jobs] k))
                           (mapv (fn [e] [(key e) (val e)]) (sorted-map))
                           (mapv (fn [[k v z]] [k v z]) {:x 1}))
                  (println (count (filter (fn [c] (= c \\a)) \"banana\"))
                           (mapv (fn [c] (int c)) \"AZ\")
                           (count (filter (fn [c] (= c \\é)) \"éaé\"))
                           (some (fn [c] (when (Character/isDigit c) c)) \"ab7c\")
                           (vec (for [c \"xy\"] (str c c))))";
    let (stdout, stderr, code, _) = build_mode_and_run("map-entries", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "2 nil [1=ST 2=FG 3=BG] [[1 :a] [2 :b] [3 :c]] true [[:a 1] [:c 3]]\n\
             20540 39 [1 2 3] [] [[:x 1 nil]]\n\
             3 [65 90] 2 7 [xx yy]\n",
            "",
            0
        )
    );
}

#[test]
fn native_loops_inline_destructuring_fns() {
    // Loop bodies bind a destructured item (or accumulator) per item
    // like a `let`: vectors with rest and `:as`, nested vectors, and map
    // patterns with defaults; a filter keeps the whole item it tested.
    // The parse and character probes need a symbol param, so `[s]` and
    // `[c]` items take the plain loop.
    let source = r#"(def m (sorted-map 1 {:s "ST" :pid 7} 2 {:s "FG" :pid 9}))
                  (def rows [[1 [2 3]] [4 [5 6]]])
                  (println (some (fn [[k j]] (when (= (:s j) "FG") k)) m)
                           (mapv (fn [[k {:keys [pid]}]] (+ k pid)) m)
                           (filterv (fn [[k _]] (odd? k)) m)
                           (reduce (fn [acc [k j]] (+ acc k (:pid j))) 0 m)
                           (reduce (fn [[lo hi] [k _]] [(min lo k) (max hi k)]) [9 0] m))
                  (println (mapv (fn [[a [b c]]] (+ a b c)) rows)
                           (mapv (fn [[a & more :as all]] [a more (count all)]) [[1 2 3] [4]])
                           (mapv (fn [{:keys [x y] :or {y 10}}] (+ x y)) [{:x 1} {:x 2 :y 3}])
                           (every? (fn [[_ [b]]] (pos? b)) rows)
                           (count (filter (fn [[c]] (= c \a)) [[\a] [\b] [\a]]))
                           (mapv (fn [[s]] (parse-long s)) [["12"] ["-3"]])
                           (reduce + (map (fn [[a [b]]] (* a b)) rows)))
                  (println (mapv (fn [[a b]] [(/ a b) (/ a b 2)]) [[12 3] [1 3] [7.0 2]]))
                  (println (some (fn [[k v]] (when (= v 2) k)) {:a 1 :b 2})
                           (reduce (fn [n [k v]] (+ n k (:pid v))) 100 m)
                           (count (filter (fn [[k v]] (< k 2)) m))
                           (try (mapv (fn [[a b]] a) (range 3))
                                (catch UnsupportedOperationException _ :uoe))
                           (reduce (fn [[a b] [c d]] [(+ a c) (+ b d)]) [[1 2] [3 4]])
                           (mapv (fn [[k v] y] (+ k y)) m [10 20]))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("destructuring-loops", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "2 [8 11] [[1 {:s ST, :pid 7}]] 19 [1 2]\n\
             [6 15] [[1 (2 3) 3] [4 nil 1]] [11 5] true 2 [12 -3] 22\n\
             [[4 2] [1/3 1/6] [3.5 1.75]]\n\
             :b 119 1 :uoe [4 6] [11 22]\n",
            "",
            0
        )
    );
}

#[test]
fn native_packed_character_selection_matches_general_traversal() {
    let source = r#"
        (let [chars (vec "éé.é.as")
              window (subvec chars 1 6)
              effects (atom [])]
          (prn (count (filter #(= % \é) chars)) (vec (filter #(= \é %) window)))
          (println (apply str (vec (remove #(= % \.) window))))
          (println (apply str (vec (drop-while #(= % \é) chars))))
          (println (vec (drop-while #(= % \é) (vec "éé"))))
          (prn (vec (remove #(= \a %) (map (fn [x] (swap! effects conj x) x) [\a 1 \b]))))
          (prn @effects)
          (println (apply str (vec (concat (subvec chars 0 2) (repeat 2 \x) (vec "z")))))
          (prn (vec (concat [1] (repeat 2 \a))))
          (prn (vec (filter (fn [x] (swap! effects conj x) (= x \a)) [\a])))
          (prn (try (vec (remove #(= % \a))) (catch Exception _ :error)))
          (prn @effects))
    "#;
    let (stdout, stderr, code, _) = build_mode_and_run("packed-char-selection", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            concat!(
                "3 [\\é \\é]\nééa\n.é.as\n[]\n[1 \\b]\n[\\a 1 \\b]\nééxxz\n[1 \\a \\a]\n",
                "[\\a]\n:error\n[\\a 1 \\b \\a]\n",
            ),
            "",
            0
        )
    );
}

#[test]
fn recur_retains_an_unchanged_binding_used_by_other_operands() {
    let source = r#"
        (defn collect [i kept out]
          (if (< i 3)
            (recur (inc i) kept (conj out (conj kept i)))
            [kept out]))
        (println (collect 0 [1] []))
        (println
          (loop [i 0 a [:a] b [:b] kept [:shared]]
            (if (< i 3)
              (recur (inc i) b (conj a (first kept)) kept)
              [a b kept])))
    "#;
    let (stdout, stderr, code, _) = build_mode_and_run("retained-recur-bindings", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[1] [[1 0] [1 1] [1 2]]]\n[[:b :shared] [:a :shared :shared] [:shared]]\n",
            "",
            0
        )
    );
}

#[test]
fn atom_nth_reads_before_index_side_effects() {
    let source = "(let [a (atom [[11 12]]) i 0]
                     (println (nth @a i) (nth (nth @a i) 1))
                     (println (nth (nth @a i) (do (reset! a [[21 22]]) 1)))
                     (println (nth @a (do (reset! a [[31 32]]) i))))";
    let (stdout, stderr, code, _) = build_mode_and_run("atom-nth-order", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[11 12] 12\n12\n[21 22]\n", "", 0)
    );
}

#[test]
fn native_swap_in_keeps_value_and_effect_position_semantics() {
    let source = "(let [a (atom {:x {:y 0}})]
                     (swap! a assoc-in [:x :y] 1)
                     (swap! a assoc :z 2)
                     (swap! a identity)
                     (println (get-in @a [:x :y]) (:z @a))
                     (println (get-in (swap! a assoc-in [:x :y] 3) [:x :y])))";
    let (stdout, stderr, code, _) = build_mode_and_run("swap-in-positions", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("1 2\n3\n", "", 0)
    );
}

#[test]
fn scalar_row_reads_keep_early_errors_and_results() {
    let source = "(defn row-sums [rows]
                     (loop [i 0 acc 0]
                       (if (< i (count rows))
                         (let [row (nth rows i)]
                           (recur (inc i) (+ acc (nth row 0) (nth row 1))))
                         acc)))
                  (defn update-before-next-row [rows dst]
                    (loop [i 0 acc 0]
                      (if (< i 2)
                        (let [row (nth rows i)]
                          (assoc! dst 0 i)
                          (recur (inc i) (+ acc (nth row 0))))
                        acc)))
                  (println (row-sums [[1 2] [3 4]]))
                  (let [dst (transient [9])]
                    (try (update-before-next-row [[1]] dst)
                         (catch IndexOutOfBoundsException _ (println (nth dst 0)))))
                  (defn row-with-try [rows]
                    (loop [i 0]
                      (if (< i 1)
                        (let [row (nth rows i)]
                          (if (pos? (try (nth row 0) (catch Exception _ 0)))
                            (recur (inc i))
                            i))
                        i)))
                  (defn computed-row [rows use-rows]
                    (loop [i 0 acc 0]
                      (if (< i 1)
                        (let [row (nth (if use-rows rows [[3]]) i)]
                          (recur (inc i) (+ acc (nth row 0))))
                        acc)))
                  (defn conditional-nth [use-nth]
                    (loop [i 0 acc 0]
                      (if (< i 1)
                        (let [n (inc i)]
                          (recur n (+ acc (if use-nth (nth n 0) n))))
                        acc)))
                  (println (row-with-try [[2]]) (computed-row [[5]] true)
                           (conditional-nth false))";
    let (stdout, stderr, code, _) = build_mode_and_run("scalar-row-errors", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("10\n0\n1 5 1\n", "", 0)
    );
}

#[test]
fn native_cached_functions_preserve_identity_recursion_and_var_observers() {
    let source = r#"
(defn descend [n] (if (zero? n) descend (descend (dec n))))
(defn twice [f x] (f (f x)))
(defn step [x] (inc x))
(println (identical? descend (descend 2000)) (twice step 5) (mapv step [1 2]))
(def step)
(println (step 9))
"#;
    let (stdout, stderr, code, _) = build_mode_and_run("cached-functions", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("true 7 [2 3]\n10\n", "", 0)
    );
    let observed = "(defn f [x] (inc x)) (println (identical? f (var-get #'f)) (f 5))";
    let (stdout, stderr, code, _) = build_mode_and_run("observed-function", observed, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("true 6\n", "", 0)
    );
}

#[test]
fn native_stable_lookups_and_scalars_match_boxed_values() {
    let source = "(def table {:a 3})
                  (def chars (zipmap \"éx\" (range)))
                  (def allowed #{:a})
                  (def read-label ':label)
                  (def delta 0.5)
                  (defn adjust [nums] (mapv (fn [x] (+ delta x)) nums))
                  (println (table :a) (table :missing 7)
                           (chars \\x) (allowed :a) (read-label {:label :ok}))
                  (println (adjust [2 3]))
                  (let [big {1N :big}
                        sorted (sorted-map-by (fn [x y] (compare (count x) (count y)))
                                              \"aa\" :matched)]
                    (println (get big 1 :missing) (contains? big 1)
                             (get sorted \"bb\" :missing) (contains? sorted \"bb\")))";
    let (stdout, stderr, code, _) = build_mode_and_run("stable-kinds", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("3 7 1 :a :ok\n[2.5 3.5]\n:big true :matched true\n", "", 0)
    );
}

#[test]
fn native_read_chains_borrow_through_nested_reads_271() {
    let source = "(def grid [[1 2 3] [4 5 6]])
                  (def g {:adj [[1] [0 2]] :w {:a 1}})
                  (defn cell [r c] (nth (nth grid r) c))
                  (defn deep [x i j k] (nth (nth (nth x i) j) k))
                  (defn deg [v] (count (get (get g :adj) v)))
                  (println (cell 1 2) (deep [[[1 2] [3 4]]] 0 1 0) (deg 1)
                           (nth (nth '[[7 8] [9 10]] 1) 0) (get (get g :w) :a)
                           (get (get g :w) :z :none) (count (nth [[1 2] [3]] 0)))";
    let (stdout, stderr, code, _) = build_mode_and_run("read-chains", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("6 3 2 9 1 :none 2\n", "", 0)
    );
}

#[test]
fn native_nth_front_and_small_set_lookups_match_general_reads_271() {
    let source = "(defn at [v i] (nth v i))
                  (defn at3 [v i d] (nth v i d))
                  (def big (vec (range 2000)))
                  (defn has [s k] (contains? s k))
                  (defn getk [s k] (get s k))
                  (println (at [1 2 3] 1) (at [1.5 2.5] 1) (at [[1] :k] 0) (at big 1500)
                           (at \"abc\" 2) (at (transient [4 5]) 1) (at3 [1 2] 5 :d)
                           (at3 [1 2] -1 :d) (at (subvec [1 2 3] 1) 0))
                  (println (has #{1 :a} 1) (has #{1 :a} 2) (has #{1N} 1) (has #{1.0} 1)
                           (has (sorted-set 3 1) 1) (has (set (range 20)) 7)
                           (getk #{1N} 1) (getk #{:a} :b) (getk #{\\c} \\c))
                  (println (try (at [1 2] 5) (catch Exception _ :oob)))";
    let (stdout, stderr, code, _) = build_mode_and_run("nth-front-sets", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "2 2.5 [1] 1500 c 5 :d :d 2\ntrue false true false true true 1N nil c\n:oob\n",
            "",
            0
        )
    );
}

/// Release binaries ship without their symbol table; `--keep-symbols`
/// keeps it for profilers (#271). Same program, same output.
#[cfg(unix)]
#[test]
fn native_binaries_strip_symbols_unless_kept_271() {
    let dir = tmp("strip-symbols");
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let build = |keep_symbols: bool, name: &str| {
        let out = dir.join(name);
        clj_aot::build_str(
            "(println (reduce + (range 10)))",
            "f.clj",
            &out,
            &EmitOptions::default(),
            &LinkOptions {
                runtime_archive: Some(ensure_archive()),
                exe_dir: dir.clone(),
                linker: None,
                keep_symbols,
                portable: false,
            },
            clj_aot::BuildMode::Mixed,
        )
        .expect("build");
        let ran = Command::new(&out).output().expect("run binary");
        assert_eq!(String::from_utf8_lossy(&ran.stdout), "45\n");
        std::fs::metadata(&out).expect("binary").len()
    };
    let stripped = build(false, "stripped");
    let kept = build(true, "kept");
    assert!(stripped < kept, "stripped {stripped} vs kept {kept}");
    std::fs::remove_dir_all(&dir).expect("cleanup");
}

#[test]
fn native_core_fns_by_name_run_traversals_inline_271() {
    let source = "(def v [3 1 4 1 5]) (def d [1.5 2.5 3.0])
                  (defn total [xs] (reduce + xs))
                  (defn total-from [k xs] (reduce + k xs))
                  (defn biggest [xs] (reduce max xs))
                  (defn incs [xs] (mapv inc xs))
                  (println (total v) (total []) (total d) (total (range 5)) (total (list 1 2))
                           (total-from 1 v) (total-from 0.5 d))
                  (println (biggest v) (biggest [2]) (biggest (list 3 4)) (incs v) (incs (range 3))
                           (mapv + v v))
                  (println (filterv odd? v) (some even? v) (every? pos? v) (vec (map inc v))
                           (count (filter odd? v)) (filterv seq [\"a\" \"\"]) (some nil? v)
                           (count (filter seq [\"a\" \"\"])))
                  (println (try (biggest []) (catch Exception _ :arity)))";
    let (stdout, stderr, code, _) = build_mode_and_run("eta-traversals", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "14 0 7.0 10 3 15 7.5\n5 2 4 [4 2 5 2 6] [1 2 3] [6 2 8 2 10]\n\
             [3 1 1 5] true true [4 2 5 2 6] 4 [a] nil 1\n:arity\n",
            "",
            0
        )
    );
}

#[test]
fn native_owned_arguments_follow_destructured_parameters() {
    let source = "(defn extend [[x y] items {:keys [z]}]
                     (conj items (+ x y z)))
                  (let [pair [1 2] items [4]]
                    (println (extend pair items {:z 3}) pair items))
                  (println (extend [1 2] [4] {:z 3}))";
    let (stdout, stderr, code, _) = build_mode_and_run("mixed-parameters", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("[4 6] [1 2] [4]\n[4 6]\n", "", 0)
    );
}

#[test]
fn native_cached_sort_matches_general_sort_277() {
    let source = "(let [xs (vec (range 100 0 -1))
                    values (vec (map (fn [i] [(rem i 7) (quot i 11)]) (range 101)))
                    keyfn (fn [i] [(nth (nth values i) 0) (nth (nth values i) 1) i i i])
                    slow (fn [f c] (sort-by f (fn [a b] (compare a b)) c))]
                (println (= (sort-by keyfn xs) (slow keyfn xs))
                         (= (sort-by keyfn (take 10 xs)) (slow keyfn (take 10 xs)))
                         (take 3 (sort-by keyfn xs))))";
    let (stdout, stderr, code, _) = build_mode_and_run("cached-sort", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("true true (7 14 21)\n", "", 0)
    );
}

#[test]
fn native_get_in_evaluates_both_keys_once_and_propagates_lookup_errors() {
    let source = r#"
(defn read-pair [coll a b] (get-in coll [a b]))
(let [log (atom [])
      record (fn [x] (swap! log conj x) x)
      v (transient [3])
      _ (persistent! v)
      m [(subvec [99 1 2 77] 1 3)]]
  (println [(get-in (record {}) [(record :a) (record :b)]) @log
            (read-pair m 0 1) (read-pair m 0 2)
            (read-pair {:k "hello"} :k 1)
            (try (read-pair v 0 1) (catch Throwable _ :first))
            (try (read-pair [v] 0 1) (catch Throwable _ :second))]))
"#;
    let (stdout, stderr, code, _) = build_mode_and_run("key-pair-order", source, &[]);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(stdout, "[nil [{} :a :b] 2 nil e :first :second]\n");
}

#[test]
fn native_key_pair_reads_hit_and_miss_277() {
    let source = "(let [m [[1 2] [3 4]]]
                    (println (get-in m [0 1]) (get-in m [1 0]) (get-in m [2 0])
                             (get-in m [0 2]) (get-in nil [0 0])
                             (get-in {:a {:b 7}} [:a :b])))";
    let (stdout, stderr, code, _) = build_mode_and_run("key-pair-reads", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("2 3 nil nil nil 7\n", "", 0)
    );
}

#[test]
fn native_assoc_in_pair_boxed_values_and_keys_fall_back_in_order() {
    let source = "\
(defn int-pair [m row c1 c2]
  (assoc-in (assoc-in m [row c1] 5) [row c2] 6))
(defn keyword-pair [m]
  (assoc-in (assoc-in m [:a :b] 1.5) [:a :c] 2.5))
(defn quoted-pair [m]
  (assoc-in (assoc-in m ['a 'b] 1.0) ['a 'c] 2.0))
(defn count-pair [m row c1 c2 a]
  (assoc-in (assoc-in m [row c1] (count [a a])) [row c2] a))
(defn plus-pair [m row c1 c2 a]
  (assoc-in (assoc-in m [row c1] (+)) [row c2] a))
(println [(int-pair [[1 2 3]] 0 0 2)
          (int-pair [[1.0 2.0 3.0]] 0 0 2)
          (keyword-pair {})
          (quoted-pair {})
          (count-pair [[1.0 2.0 3.0]] 0 0 2 4.0)
          (plus-pair [[1.0 2.0 3.0]] 0 0 2 4.0)
          (int-pair {} 0 0 2)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("assoc-in-pair-boxed-values", source, &[]);
    assert!(
        report.starts_with("aot: native 5/5 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[5 2 6]] [[5 2.0 6]] {:a {:b 1.5, :c 2.5}} {a {b 1.0, c 2.0}} [[2 2.0 4.0]] [[0 2.0 4.0]] {0 {0 5, 2 6}}]\n",
            "",
            0
        )
    );
}

#[test]
fn native_assoc_in_pair_unary_and_folded_double_arithmetic_fuses() {
    let source = "\
(defn unary-pair [m row c1 c2 a b]
  (assoc-in (assoc-in m [row c1] (inc a)) [row c2] (dec (- b))))
(defn recip-pair [m row c1 c2 a b]
  (assoc-in (assoc-in m [row c1] (/ a)) [row c2] (- (/ b) (* 2.0 a) 1.0)))
(defn fold-pair [m row c1 c2 a b]
  (assoc-in (assoc-in m [row c1] (+ a b 1.0)) [row c2] (* a b (+ a))))
(defn divide-pair [m row c1 c2 a b]
  (assoc-in (assoc-in m [row c1] (/ a b 2.0)) [row c2] (- a)))
(println [(unary-pair [[1.0 2.0 3.0]] 0 0 2 2.0 4.0)
          (recip-pair [[1.0 2.0 3.0]] 0 0 2 2.0 4.0)
          (fold-pair [[1.0 2.0 3.0]] 0 0 2 2.0 4.0)
          (divide-pair [[1.0 2.0 3.0]] 0 0 2 2.0 4.0)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("assoc-in-pair-double-ops", source, &[]);
    assert!(
        report.starts_with("aot: native 4/4 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[3.0 2.0 -5.0]] [[0.5 2.0 -4.75]] [[7.0 2.0 16.0]] [[0.25 2.0 -2.0]]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_pair_linear_reduce_keeps_base_results_for_near_miss_shapes() {
    let source = "\
(defn rotate [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* c x) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn three-bindings [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])
                  z 0.0]
              (assoc-in (assoc-in m [row p] (- (* c x) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn extra-body-form [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              x
              (assoc-in (assoc-in m [row p] (- (* c x) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn literal-write-columns [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row 0] (- (* c x) (* s y)))
                        [row 1] (+ (* s x) (* c y)))))
          m (range rows)))
(defn literal-reads [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row 0])
                  y (get-in m [row 1])]
              (assoc-in (assoc-in m [row p] (- (* c x) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn literal-coefficient [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* 2.0 x) (* s y)))
                        [row q] (+ (* s x) (* 2.0 y)))))
          m (range rows)))
(defn int-coefficient [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* 2 x) (* s y)))
                        [row q] (+ (* s x) (* 2 y)))))
          m (range rows)))
(println [(rotate [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (three-bindings [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (extra-body-form [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (literal-write-columns [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (literal-reads [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (literal-coefficient [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (int-coefficient [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("pair-linear-base-near-misses", source, &[]);
    assert!(
        report.starts_with("aot: native 7/7 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[-4.0 7.0] [-6.0 17.0]] [[-4.0 7.0] [-6.0 17.0]] [[-4.0 7.0] [-6.0 17.0]] [[-4.0 7.0] [-6.0 17.0]] [[-4.0 7.0] [-6.0 17.0]] [[-4.0 7.0] [-6.0 17.0]] [[-4.0 7.0] [-6.0 17.0]]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_pair_linear_reduce_computes_its_own_values_for_rejected_arithmetic() {
    let source = "\
(defn three-terms [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (+ (* c x) (* s y) (* c y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn product-top [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (* (* c x) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn sum-of-cells [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (+ c x) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn constant-product [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* c s) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn cell-coefficient [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* x y) (* s y)))
                        [row q] (+ (* s x) (* c y)))))
          m (range rows)))
(defn swapped-cells [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* c x) (* s y)))
                        [row q] (+ (* s y) (* c x)))))
          m (range rows)))
(defn same-cell [m rows p q c s]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc-in (assoc-in m [row p] (- (* c x) (* s y)))
                        [row q] (+ (* s x) (* c x)))))
          m (range rows)))
(defn keyword-cells [m rows c s]
  (reduce (fn [m row]
            (let [x (get-in m [row :a])
                  y (get-in m [row :b])]
              (assoc-in (assoc-in m [row :a] (- (* c x) (* s y)))
                        [row :b] (+ (* s x) (* c y)))))
          m (range rows)))
(println [(three-terms [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (product-top [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (sum-of-cells [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (constant-product [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (cell-coefficient [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (swapped-cells [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (same-cell [[1.0 2.0] [3.0 4.0]] 2 0 1 2.0 3.0)
          (keyword-cells [{:a 1.0 :b 2.0} {:a 3.0 :b 4.0}] 2 2.0 3.0)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("pair-linear-rejected-arithmetic", source, &[]);
    assert!(
        report.starts_with("aot: native 8/8 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[12.0 7.0] [26.0 17.0]] [[12.0 7.0] [72.0 17.0]] [[-3.0 7.0] [-7.0 17.0]] [[0.0 7.0] [-6.0 17.0]] [[-4.0 7.0] [0.0 17.0]] [[-4.0 8.0] [-6.0 18.0]] [[-4.0 5.0] [-6.0 15.0]] [{:a -4.0, :b 7.0} {:a -6.0, :b 17.0}]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_dot_reductions_and_scalar_reads_keep_their_own_results() {
    let source = "\
(defn dot3-ranges [m n k p q]
  (let [pp (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row p])))) 0.0 (range n))
        qq (reduce (fn [sum row] (+ sum (* (get-in m [row q]) (get-in m [row q])))) 0.0 (range k))
        pq (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row q])))) 0.0 (range n))]
    [pp qq pq]))
(defn dot3-matrices [m m2 n p q]
  (let [pp (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row p])))) 0.0 (range n))
        qq (reduce (fn [sum row] (+ sum (* (get-in m2 [row q]) (get-in m2 [row q])))) 0.0 (range n))
        pq (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row q])))) 0.0 (range n))]
    [pp qq pq]))
(defn dot3-int-init [m n p q]
  (let [pp (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row p])))) 0 (range n))
        qq (reduce (fn [sum row] (+ sum (* (get-in m [row q]) (get-in m [row q])))) 0.0 (range n))
        pq (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row q])))) 0.0 (range n))]
    [pp qq pq]))
(defn single-sum [m n p]
  (reduce (fn [sum row] (+ sum (+ (get-in m [row p]) (get-in m [row p])))) 0.0 (range n)))
(defn row-product [m n q]
  (reduce (fn [sum row] (+ sum (* row (get-in m [row q])))) 0.0 (range n)))
(defn cross-matrix [m m2 n p q]
  (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m2 [row q])))) 0.0 (range n)))
(defn computed-column [m n p]
  (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row (inc p)])))) 0.0 (range n)))
(defn kst-row [m n q]
  (reduce (fn [sum row] (+ sum (* (get-in m [0 q]) (get-in m [0 q])))) 0.0 (range n)))
(defn loc-row [m n q]
  (let [r 0]
    (reduce (fn [sum row] (+ sum (* (get-in m [r q]) (get-in m [r q])))) 0.0 (range n))))
(defn offset-product [m n p q]
  (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (+ 1.0 (get-in m [row q]))))) 0.0 (range n)))
(defn dot3-literal-range [m p q]
  (let [pp (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row p])))) 0.0 (range 2))
        qq (reduce (fn [sum row] (+ sum (* (get-in m [row q]) (get-in m [row q])))) 0.0 (range 2))
        pq (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row q])))) 0.0 (range 2))]
    [pp qq pq]))
(defn dot3-map-middle [m n p q]
  (let [pp (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row p])))) 0.0 (range n))
        qq (mapv (fn [row] (get-in m [row q])) (range n))
        pq (reduce (fn [sum row] (+ sum (* (get-in m [row p]) (get-in m [row q])))) 0.0 (range n))]
    [pp qq pq]))
(println [(dot3-map-middle [[3.0 4.0] [5.0 6.0]] 2 0 1)
          (dot3-literal-range [[3.0 4.0] [5.0 6.0]] 0 1)
          (dot3-ranges [[3.0 4.0] [5.0 6.0]] 2 1 0 1)
          (dot3-matrices [[3.0 4.0] [5.0 6.0]] [[1.0 2.0] [3.0 4.0]] 2 0 1)
          (dot3-int-init [[3.0 4.0] [5.0 6.0]] 2 0 1)
          (single-sum [[3.0 4.0] [5.0 6.0]] 2 0)
          (row-product [[3.0 4.0] [5.0 6.0]] 2 1)
          (cross-matrix [[3.0 4.0] [5.0 6.0]] [[1.0 2.0] [3.0 4.0]] 2 0 1)
          (computed-column [[3.0 4.0] [5.0 6.0]] 2 0)
          (kst-row [[3.0 4.0] [5.0 6.0]] 2 1)
          (loc-row [[3.0 4.0] [5.0 6.0]] 2 1)
          (offset-product [[3.0 4.0] [5.0 6.0]] 2 0 1)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("dot-reductions-near-misses", source, &[]);
    assert!(
        report.starts_with("aot: native 12/12 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[34.0 [4.0 6.0] 42.0] [34.0 52.0 42.0] [34.0 16.0 42.0] [34.0 20.0 42.0] [34.0 52.0 42.0] 16.0 6.0 26.0 42.0 32.0 32.0 50.0]\n",
            "",
            0
        )
    );
}

#[test]
fn native_pair_linear_reduce_accepts_literal_and_quoted_keys() {
    let source = "\
(defn literal-keys [m rows c s]
  (reduce (fn [m row]
            (let [x (get-in m [row 0])
                  y (get-in m [row 1])]
              (assoc-in (assoc-in m [row 0] (- (* c x) (* s y)))
                        [row 1] (+ (* s x) (* c y)))))
          m (range rows)))
(defn quoted-keys [m rows c s]
  (reduce (fn [m row]
            (let [x (get-in m [row 'a])
                  y (get-in m [row 'b])]
              (assoc-in (assoc-in m [row 'a] (- (* c x) (* s y)))
                        [row 'b] (+ (* s x) (* c y)))))
          m (range rows)))
(println [(literal-keys [[1.0 2.0] [3.0 4.0]] 2 2.0 3.0)
          (quoted-keys [{'a 1.0 'b 2.0} {'a 3.0 'b 4.0}] 2 2.0 3.0)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("pair-linear-literal-and-quoted-keys", source, &[]);
    assert!(
        report.starts_with("aot: native 2/2 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[-4.0 7.0] [-6.0 17.0]] [{a -4.0, b 7.0} {a -6.0, b 17.0}]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_dot_reduce_reads_a_global_row_key() {
    let source = "\
(def row-index 0)
(defn global-row [m n q]
  (reduce (fn [sum row] (+ sum (* (get-in m [row-index q]) (get-in m [row-index q])))) 0.0 (range n)))
(println (global-row [[3.0 4.0] [5.0 6.0]] 2 1))
";
    let (stdout, stderr, code, report) = build_mode_and_run("dot-reduce-global-row", source, &[]);
    assert!(
        report.starts_with("aot: native 2/2 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("32.0\n", "", 0));
}

#[test]
fn native_assoc_and_get_in_shape_rejects_keep_the_original_calls() {
    let source = "\
(defn inner-not-assoc-in [m] (assoc-in (assoc m 0 [9.0 9.0]) [0 1] 5.0))
(defn inner-key-local [m k] (assoc-in (assoc-in m k 7.0) [0 1] 2.0))
(defn inner-path-three [] (assoc-in (assoc-in {} [:a :b :c] 7.0) [:a :b] 2.0))
(defn outer-path-one [m] (assoc-in (assoc-in m [0 0] 7.0) [0] 2.0))
(defn body-not-assoc-in [m rows p q]
  (reduce (fn [m row]
            (let [x (get-in m [row p])
                  y (get-in m [row q])]
              (assoc m row [y x])))
          m (range rows)))
(defn get-in-local-key [m k] (let [a (get-in m k) b (get-in m [0 1])] [a b]))
(defn get-in-second-local [m k] (let [a (get-in m [0 0]) b (get-in m k)] [a b]))
(defn get-in-path-one [m] (let [a (get-in m [0]) b (get-in m [0 1])] [a b]))
(defn get-in-second-path-one [m] (let [a (get-in m [0 0]) b (get-in m [0])] [a b]))
(defn literal-get-in-pair [m] (let [a (get-in m [0 1]) b (get-in m [0 2])] [a b]))
(defn mixed-rows [m row c1 c2] (assoc-in (assoc-in m [row c1] 5.0) [0 c2] 6.0))
(println [(inner-not-assoc-in [[1.0 2.0] [3.0 4.0]])
          (inner-key-local [[1.0 2.0] [3.0 4.0]] [0 0])
          (inner-path-three)
          (outer-path-one [[1.0 2.0] [3.0 4.0]])
          (body-not-assoc-in [[1.0 2.0] [3.0 4.0]] 2 0 1)
          (get-in-local-key [[1.0 2.0] [3.0 4.0]] [1 1])
          (get-in-second-local [[1.0 2.0] [3.0 4.0]] [1 0])
          (get-in-path-one [[1.0 2.0] [3.0 4.0]])
          (get-in-second-path-one [[1.0 2.0] [3.0 4.0]])
          (literal-get-in-pair [[1.0 2.0 3.0]])
          (mixed-rows [[1.0 2.0 3.0]] 0 0 2)])
";
    let (stdout, stderr, code, report) =
        build_mode_and_run("assoc-get-in-shape-rejects", source, &[]);
    assert!(
        report.starts_with("aot: native 11/11 defns, embedded 0 top-level forms, "),
        "{report}"
    );
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[[9.0 5.0] [3.0 4.0]] [[7.0 2.0] [3.0 4.0]] {:a {:b 2.0}} [2.0 [3.0 4.0]] [[2.0 1.0] [4.0 3.0]] [4.0 2.0] [1.0 3.0] [[1.0 2.0] 2.0] [1.0 [1.0 2.0]] [2.0 3.0] [[5.0 2.0 6.0]]]\n",
            "",
            0
        )
    );
}

#[test]
fn native_loop_index_read_after_effect_does_not_replay_it() {
    // A read whose result cannot be unboxed (`nth`, two-key `get-in`)
    // deoptimizes the iteration. The boxed body restarts that iteration,
    // so no effect of the iteration may run before such a read: the
    // `conj!` must happen once, not once per attempt.
    let nth = r#"(defn probe [t xs]
                    (loop [i 0]
                      (if (< i 1)
                        (do (conj! t i)
                            (recur (if (nth xs i) 1 2)))
                        i)))
                  (let [t (transient [])]
                    (println (probe t [:ok]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("nth-after-effect", nth, &[]);
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("1 [0]\n", "", 0));
    let get_in = r#"(defn probe [t rows]
                      (loop [i 0]
                        (if (< i 1)
                          (do (conj! t i)
                              (recur (if (get-in rows [i 0]) 1 2)))
                          i)))
                    (let [t (transient [])]
                      (println (probe t [[:ok]]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("get-in-after-effect", get_in, &[]);
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("1 [0]\n", "", 0));
}

#[test]
fn native_loop_undoes_effects_before_an_index_restart() {
    // An `nth` deoptimizes after an iteration's effect, so the iteration
    // restarts boxed. The rollback must undo the effect first: each
    // `conj!` lands once, and the iteration's appends and overwrites are
    // not repeated on top of their first attempt.
    let conj = r#"(defn probe [t xs]
                    (loop [i 0]
                      (if (< i 4)
                        (do (conj! t i)
                            (recur (if (nth xs i) (inc i) 9)))
                        i)))
                  (let [t (transient [])]
                    (println (probe t [1 2 3 :x]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("conj-restart-once", conj, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("4 [0 1 2 3]\n", "", 0)
    );
    // `count` sees the append of the same iteration, so a replayed append
    // would land one slot further.
    let append = r#"(defn probe [t xs]
                      (loop [i 0]
                        (if (< i 2)
                          (do (assoc! t (count t) i)
                              (recur (if (nth xs i) (inc i) 0)))
                          i)))
                    (let [t (transient [])]
                      (println (probe t [1 :ok]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("append-restart-once", append, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("2 [0 1]\n", "", 0)
    );
    // The overwritten item is read back by the iteration's own `nth`, so
    // a restart that kept the overwrite would count it twice.
    let overwrite = r#"(defn probe [t xs]
                         (loop [i 0]
                           (if (< i 2)
                             (do (assoc! t 0 (inc (nth t 0)))
                                 (recur (if (nth xs i) (inc i) 0)))
                             i)))
                       (let [t (transient [0])]
                         (println (probe t [1 :ok]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("overwrite-restart-once", overwrite, &[]);
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("2 [2]\n", "", 0));
}

#[test]
fn native_loop_grows_its_transient_under_the_undo_log() {
    // A `conj!` that outgrows the transient's buffer takes the boxed path
    // inside the loop, and a later `nth` in the same iteration deoptimizes.
    // The rollback must pop that append, or the restart appends it again.
    let source = r#"(defn probe [t xs]
                      (loop [i 0]
                        (if (< i 20)
                          (do (conj! t i)
                              (recur (if (nth xs i) (inc i) 9)))
                          i)))
                    (let [t (transient [])]
                      (println (probe t [1 1 1 1 1 1 1 1 :ok 1 1 1 1 1 1 1 1 1 1 1 1])
                               (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("grow-restart-once", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "20 [0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19]\n",
            "",
            0
        )
    );
}

#[test]
fn native_loop_leaves_a_generic_transient_to_the_boxed_loop() {
    // A transient of non-int items cannot take the logged boxed append (its
    // inverse is a plain pop only for packed ints), so the loop deoptimizes
    // before the append and each `conj!` still lands exactly once.
    let source = r#"(defn probe [t xs]
                      (loop [i 0]
                        (if (< i 3)
                          (do (conj! t i)
                              (recur (if (nth xs i) (inc i) 9)))
                          i)))
                    (let [t (transient [:a])]
                      (println (probe t [1 :ok 1]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("generic-conj-once", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("3 [:a 0 1 2]\n", "", 0)
    );
}

#[test]
fn native_loop_rolls_back_many_writes_to_one_slot() {
    // An iteration that writes one slot twelve times logs twelve entries
    // (the log grows past its first allocation). Its `nth` then
    // deoptimizes, and the rollback must restore all twelve writes: a
    // restart that kept them would add the iteration's increments twice.
    let bump = "(assoc! t 0 (inc (nth t 0)))\n".repeat(12);
    let source = format!(
        r#"(defn probe [t xs]
             (loop [i 0]
               (if (< i 2)
                 (do {bump}
                     (recur (if (nth xs i) (inc i) 9)))
                 i)))
           (let [t (transient [0])]
             (println (probe t [1 :ok]) (persistent! t)))"#
    );
    let (stdout, stderr, code, _) = build_mode_and_run("undo-spill", &source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("2 [24]\n", "", 0)
    );
}

#[test]
fn native_owned_vector_loops_restore_persistent_values_and_fallbacks() {
    let source = r#"
(defn grow [n]
  (loop [i 0 v []]
    (if (< i n) (recur (inc i) (conj v i)) v)))
(defn fill [n]
  (loop [i 0 v (vec (repeat n 0))]
    (if (< i n) (recur (inc i) (assoc v i i)) v)))
(defn shrink [n]
  (loop [i n v (vec (range n))]
    (if (> i 0) (recur (dec i) (pop v)) v)))
(defn patch-shared [v n]
  (loop [i 0 v v]
    (if (< i n) (recur (inc i) (assoc v i 9)) v)))
(defn mixed [base]
  (loop [i 0 a [] b base]
    (if (< i 2) (recur (inc i) (conj a i) (assoc b i 9)) b)))
(defn row-update [v n]
  (loop [i 0 v v]
    (if (< i n) (recur (inc i) (assoc-in v [0 1] i)) v)))
(let [base [7 8 9]
      tagged (loop [i 0 v (with-meta [] {:tag :owned})]
               (if (< i 3) (recur (inc i) (conj v i)) v))]
  (println [(grow 5) (fill 5) (shrink 5)
            (patch-shared base 3) (mixed base) (row-update [[7 8]] 2)
            base (meta tagged)
            (with-redefs [conj (fn [_ _] [:redef])] (grow 2))
            (with-redefs [persistent! (fn [_] [:redef])] (grow 2))]))
"#;
    let (stdout, stderr, code, _) = build_mode_and_run("owned-vector-loops", source, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (
            "[[0 1 2 3 4] [0 1 2 3 4] [] [9 9 9] [9 9 9] [[7 1]] [7 8 9] {:tag :owned} [:redef] [0 1]]\n",
            "",
            0
        )
    );
}

/// The interpreter's `pr-str` of `expr` after `defs`: the oracle for the owned
/// loop tests below.
fn interp_pr(defs: &str, expr: &str) -> String {
    let mut eval = clj_eval::boot();
    let values = eval
        .eval_source(&format!("{defs}\n(pr-str {expr})"))
        .expect("interpreter runs");
    eval.join_drainers();
    match values.last() {
        Some(Value::Str(s)) => s.to_string(),
        other => panic!("interpreter returned {other:?}, not a string"),
    }
}

/// The IR of `source`, emitted without linking.
fn emit_owned_ir(name: &str, source: &str) -> String {
    let dir = tmp(&format!("{name}-ir"));
    std::fs::create_dir_all(&dir).expect("tmp dir");
    let ir = dir.join("f.ll");
    clj_aot::build_str(
        source,
        "f.clj",
        &dir.join("prog"),
        &EmitOptions {
            emit_ir: Some(ir.clone()),
            emit_obj: None,
        },
        &LinkOptions {
            runtime_archive: None,
            exe_dir: dir.clone(),
            linker: Some("clj-aot-owned-no-linker".to_owned()),
            keep_symbols: false,
            portable: false,
        },
        clj_aot::BuildMode::Mixed,
    )
    .expect("emit ir");
    let text = std::fs::read_to_string(&ir).expect("read ir");
    std::fs::remove_dir_all(&dir).expect("cleanup");
    text
}

/// Builds `defs` with `(println expr)` appended, and checks the binary's stdout,
/// stderr, and exit code against the interpreter's `pr-str` of `expr`. The build
/// must be native, and its IR must carry an owned entry (`sc_owned_enter`).
fn assert_owned_route(name: &str, defs: &str, expr: &str) {
    let source = format!("{defs}\n(println {expr})\n");
    let (stdout, stderr, code, report) = build_mode_and_run(name, &source, &[]);
    assert!(!report.contains("(native:"), "{report}");
    let want = format!("{}\n", interp_pr(defs, expr));
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (want.as_str(), "", 0),
        "{source}"
    );
    let ir = emit_owned_ir(name, &source);
    assert!(
        ir.contains("sc_owned_enter"),
        "no owned entry emitted for:\n{source}"
    );
}

/// The restart route. `shared` declines at entry (it holds the caller's
/// transient), so the restart persists `fresh` and hands it to the boxed loop,
/// whose body stores `t` into `fresh`. The loop then exits normally, and the
/// exit must leave `t` alone. The first branch never runs: its recur gives
/// `fresh` and `shared` their owned marks, and its one-key `assoc-in` cannot
/// lower. `identity` keeps the operand from marking `fresh` as a scalar.
const OWNED_RESTART_STORE: &str = r#"
(defn go []
  (let [t (transient [1 2 3])
        r (loop [i 0 fresh (vec (repeat 2 0)) shared t w [0 0]]
            (if (< i 0)
              (recur (inc i) (conj fresh i) (assoc shared 0 9) (assoc-in w [i] 1))
              (if (< i 0)
                (recur (inc i) fresh shared w)
                (if (< i 2)
                  (recur (inc i) (identity t) shared (assoc-in w [i] 1))
                  i))))]
    (conj! t 4)
    (persistent! t)))
"#;

/// The deopt route. `fresh` converts at entry, and the first live iteration's
/// recur (`identity` of the caller's `t`) deoptimizes, so the deopt persists
/// `fresh` and the boxed loop runs the rest. Its body stores `t` into `fresh`,
/// and the loop exits normally. The first branch's one-key `assoc-in` cannot
/// lower, so its recur is a deopt that drops its effects, and `fresh` keeps its
/// owned mark. The second branch keeps a lowerable recur.
const OWNED_DEOPT_STORE: &str = r#"
(defn go []
  (let [t (transient [1 2 3])
        r (loop [i 0 fresh (vec (repeat 2 0)) w [0 0]]
            (if (< i 0)
              (recur (inc i) (conj fresh i) (assoc-in w [i] 1))
              (if (< i 0)
                (recur (inc i) fresh w)
                (if (< i 2)
                  (recur (inc i) (identity t) (assoc-in w [i] 1))
                  i))))]
    (conj! t 4)
    (persistent! t)))
"#;

/// [`OWNED_DEOPT_STORE`], but the loop returns `fresh`, so the boxed body's `t`
/// is the loop's value. The caller then `conj!`s `t` and the loop's value, which
/// is the same transient. This is a labelled guard only: it does not
/// discriminate, and it counts for nothing toward the flag clear. The tail
/// `fresh` is a last use, so `move_v` (native.rs:1212-1220) moves it out
/// before exit. The slot is empty at exit, so no persist runs whether or
/// not the flag is cleared.
const OWNED_DEOPT_RETURN: &str = r#"
(defn go []
  (let [t (transient [1 2 3])
        r (loop [i 0 fresh (vec (repeat 2 0)) w [0 0]]
            (if (< i 0)
              (recur (inc i) (conj fresh i) (assoc-in w [i] 1))
              (if (< i 0)
                (recur (inc i) fresh w)
                (if (< i 2)
                  (recur (inc i) (identity t) (assoc-in w [i] 1))
                  fresh))))]
    (conj! t 4)
    (persistent! (conj! r 5))))
"#;

#[test]
fn native_owned_restart_hands_caller_transient_to_boxed_loop() {
    assert_owned_route("owned-restart-store", OWNED_RESTART_STORE, "(go)");
}

/// Deopt route: the first live iteration deoptimizes, so the deopt persists
/// `fresh`, and the boxed body's store of `t` must not be persisted at exit.
/// This test fails when the deopt-site clear is removed. The return guard
/// does not.
///
/// Lowering depends on a dead owned mark. The owned mark on `fresh` comes only
/// from the dead branch's `(conj fresh i)`. Its one-key `assoc-in` makes that
/// recur a deopt that drops the effect, but the owned mark survives the drop
/// (clj-eval `vm_scalar.rs`). A static deopt and an owned slot coexist in a
/// lowered loop only through such a dropped effect, so the dependency is
/// structural. A quirk-free shape would need a runtime guard, which has not
/// been built. `sc_owned_enter` makes the test fail if the mark goes.
#[test]
fn native_owned_deopt_hands_caller_transient_to_boxed_loop() {
    assert_owned_route("owned-deopt-store", OWNED_DEOPT_STORE, "(go)");
}

#[test]
fn native_owned_deopt_returns_caller_transient_from_boxed_loop() {
    assert_owned_route("owned-deopt-return", OWNED_DEOPT_RETURN, "(go)");
}

#[test]
fn native_loop_destructuring_miss_after_effect_does_not_replay_it() {
    // A destructuring read is an `nth2` whose miss deoptimizes the iteration.
    // The `conj!` before it must be undone, not replayed by the boxed restart.
    let src = r#"(defn probe [t rows]
                   (loop [i 0]
                     (if (< i 2)
                       (do (conj! t i)
                           (let [[a b] (nth rows i)]
                             (recur (inc i))))
                       i)))
                 (let [t (transient [])]
                   (println (probe t [[1] [2 3]]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("destructure-after-effect", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("2 [0 1]\n", "", 0)
    );
}

#[test]
fn native_loop_overflow_after_effect_throws_without_replaying_it() {
    // A checked `inc` that overflows raises its exception from the boxed op.
    // A restart would replay the `conj!` of the same iteration.
    let src = r#"(defn probe [t]
                   (loop [i 9223372036854775806 k 0]
                     (if (< k 2)
                       (do (conj! t k)
                           (recur (inc i) (inc k)))
                       k)))
                 (let [t (transient [])]
                   (println (try (probe t) (catch ArithmeticException _ :overflow))
                            (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("overflow-after-effect", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":overflow [0 1]\n", "", 0)
    );
}

#[test]
fn native_loop_division_after_effect_does_not_replay_it() {
    // Integer division deoptimizes on a zero divisor. The `conj!` before it
    // must be undone before the boxed restart throws.
    let src = r#"(defn probe [t]
                   (loop [i 0]
                     (if (< i 2)
                       (do (conj! t i)
                           (let [q (quot 10 (- 1 i))]
                             (recur (inc i))))
                       i)))
                 (let [t (transient [])]
                   (println (try (probe t) (catch ArithmeticException _ :div-zero))
                            (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("division-after-effect", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":div-zero [0 1]\n", "", 0)
    );
}

#[test]
fn native_loop_replay_free_index_read_after_assoc_matches_boxed() {
    // An `nth` of the transient after an `assoc!` of it: the insertion-sort
    // shape, which needs no undo log because nothing can restart it.
    let src = r#"(defn probe [a]
                   (loop [i 0]
                     (if (< i 3)
                       (do (assoc! a i (+ i 10))
                           (let [v (nth a i)]
                             (recur (inc i))))
                       i)))
                 (let [a (transient [0 0 0])]
                   (println (probe a) (persistent! a)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("replay-free-read-after-assoc", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("3 [10 11 12]\n", "", 0)
    );
}

#[test]
fn native_loop_replay_free_nth_miss_after_assoc_throws_once() {
    // An out-of-range `nth` raises from the boxed call. The `assoc!` before it
    // stands, as it does in the boxed body.
    let src = r#"(defn probe [a]
                   (loop [i 0]
                     (if (< i 3)
                       (do (assoc! a i (+ i 7))
                           (let [v (nth a (+ i 5))]
                             (recur (inc i))))
                       i)))
                 (let [a (transient [0 0])]
                   (println (try (probe a) (catch IndexOutOfBoundsException _ :oob))
                            (persistent! a)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("replay-free-nth-miss", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":oob [7 0]\n", "", 0)
    );
}

#[test]
fn native_loop_replay_free_overflow_throws_after_its_writes() {
    // The overflow of the second `inc` follows the second `assoc!`: both
    // writes stand, and no write repeats.
    let src = r#"(defn probe [a]
                   (loop [i 9223372036854775806 k 0]
                     (if (< k 2)
                       (do (assoc! a k (+ k 1))
                           (let [v (nth a k)]
                             (recur (inc i) (inc k))))
                       k)))
                 (let [a (transient [0 0 0])]
                   (println (try (probe a) (catch ArithmeticException _ :overflow))
                            (persistent! a)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("replay-free-overflow", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":overflow [1 2 0]\n", "", 0)
    );
}

#[test]
fn native_loop_insertion_sort_matches_sort_without_undo() {
    // Insertion sort reads the transient after writing it. Its output must
    // equal `sort` over the same deterministic input.
    let src = r#"(defn isort [xs]
                   (let [v (vec xs) n (count v)]
                     (if (<= n 1)
                       v
                       (let [a (transient v)]
                         (loop [i 1]
                           (when (< i n)
                             (let [key (nth a i)
                                   prev (nth a (dec i))]
                               (when (> prev key)
                                 (assoc! a i prev)
                                 (loop [j (- i 2)]
                                   (if (>= j 0)
                                     (let [aj (nth a j)]
                                       (if (> aj key)
                                         (do (assoc! a (inc j) aj)
                                             (recur (dec j)))
                                         (assoc! a (inc j) key)))
                                     (assoc! a 0 key)))))
                             (recur (inc i))))
                         (persistent! a)))))
                 (let [xs (loop [k 0 s 12345 acc []]
                            (if (< k 300)
                              (let [s2 (mod (+ (* s 1103515245) 12345) 2147483648)]
                                (recur (inc k) s2 (conj acc (mod s2 1000))))
                              acc))]
                   (println (= (sort xs) (isort xs))))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("insertion-sort-matches-sort", src, &[]);
    assert_eq!((stdout.as_str(), stderr.as_str(), code), ("true\n", "", 0));
}

#[test]
fn native_loop_checked_negate_and_multiply_after_effect_throw_once() {
    // Negating the minimum long overflows in the boxed `-`, and so must the
    // native negation. The `conj!` before it stands once.
    let src = r#"(defn probe [t]
                   (loop [k 0 x -9223372036854775807]
                     (if (< k 2)
                       (do (conj! t k)
                           (let [m (* 1 (- x))]
                             (recur (inc k) (dec x))))
                       k)))
                 (let [t (transient [])]
                   (println (try (probe t) (catch ArithmeticException _ :overflow))
                            (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("checked-negate-after-effect", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":overflow [0 1]\n", "", 0)
    );
}

#[test]
fn native_loop_int_cast_out_of_range_after_effect_does_not_replay_it() {
    // `int` of an out-of-range long deoptimizes. The `conj!` before it must be
    // undone, not replayed, before the boxed `int` throws.
    let src = r#"(defn probe [t]
                   (loop [i 0 big 3000000000]
                     (if (< i 2)
                       (do (conj! t i)
                           (let [n (int big)]
                             (recur (inc i) big)))
                       i)))
                 (let [t (transient [])]
                   (println (try (probe t) (catch Exception _ :overflow))
                            (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("int-cast-after-effect", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":overflow [0]\n", "", 0)
    );
}

#[test]
fn native_loop_char_loop_variable_falls_back_to_the_boxed_loop() {
    // A char loop variable is not an int, so the replay-free entry check
    // sends the whole loop to the boxed body before any effect.
    let src = r#"(defn probe [t c]
                   (loop [i 0 x c]
                     (if (< i 2)
                       (do (assoc! t i 1)
                           (let [v (nth t i)]
                             (recur (inc i) x)))
                       i)))
                 (let [t (transient [0 0])]
                   (println (probe t \a) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("char-loop-variable", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("2 [1 1]\n", "", 0)
    );
}

#[test]
fn native_loop_empty_transient_append_then_read_matches_boxed() {
    // The first `assoc!` appends to an empty transient, which is never locked
    // as packed ints. The loop then reads what it appended.
    let src = r#"(defn probe [t n]
                   (loop [i 0 acc 0]
                     (if (< i n)
                       (do (assoc! t i (+ i 1))
                           (let [v (nth t i)]
                             (recur (inc i) (+ acc v))))
                       acc)))
                 (let [t (transient [])]
                   (println (probe t 4) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("empty-transient-append", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("10 [1 2 3 4]\n", "", 0)
    );
}

#[test]
fn native_loop_append_then_reread_keeps_the_packed_buffer() {
    // Each iteration appends to a packed transient and reads its first
    // element, so the read follows any growth of the buffer.
    let src = r#"(defn probe [t n]
                   (loop [i 0 acc 0]
                     (if (< i n)
                       (do (assoc! t i i)
                           (let [v (nth t 0)]
                             (recur (inc i) (+ acc v))))
                       acc)))
                 (let [t (transient [7])]
                   (println (probe t 3000) (count (persistent! t))))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("append-then-reread", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("0 3000\n", "", 0)
    );
}

#[test]
fn native_loop_string_chars_compare_after_assoc() {
    // `nth` reads of an invariant string feed only `=`, so a restart after
    // the `assoc!` could not change their value.
    let src = r#"(defn probe [t s]
                   (loop [i 0 hits 0]
                     (if (< i (count s))
                       (do (assoc! t i (if (= (nth s i) (nth s 1)) 1 0))
                           (recur (inc i) (+ hits (nth t i))))
                       hits)))
                 (let [t (transient [0 0 0])]
                   (println (probe t "abc") (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("string-char-eq", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("1 [0 1 0]\n", "", 0)
    );
}

#[test]
fn native_loop_string_miss_after_assoc_throws_once() {
    // The out-of-range `nth` of an invariant string, after an `assoc!`, is a
    // boxed call that throws. The writes before it stand once.
    let src = r#"(defn probe [t s]
                   (loop [i 0]
                     (if (< i 4)
                       (do (assoc! t i i)
                           (if (= (nth s i) (nth s 0)) (recur (inc i)) (recur (inc i))))
                       i)))
                 (let [t (transient [0 0 0 0 0])]
                   (println (try (probe t "abc") (catch Exception _ :oob))
                            (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("string-miss-throws", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":oob [0 1 2 3 0]\n", "", 0)
    );
}

#[test]
fn native_loop_invariant_non_scalar_coll_matches_boxed() {
    // Keywords are not scalars, so the entry check sends the loop to the
    // boxed body before its first effect.
    let src = r#"(defn probe [t v]
                   (loop [i 0 same 0]
                     (if (< i 2)
                       (do (assoc! t i 1)
                           (recur (inc i) (if (= (nth v i) (nth v 0)) (inc same) same)))
                       same)))
                 (let [t (transient [0 0])]
                   (println (probe t [:a :b]) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("non-scalar-coll", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("1 [1 1]\n", "", 0)
    );
}

#[test]
fn native_loop_non_ascii_string_matches_boxed() {
    // A non-ASCII string has no byte fast path, so the entry check sends the
    // loop to the boxed body.
    let src = r#"(defn probe [t s]
                   (loop [i 0 hits 0]
                     (if (< i (count s))
                       (do (assoc! t i (if (= (nth s i) (nth s 0)) 1 0))
                           (recur (inc i) (+ hits (nth t i))))
                       hits)))
                 (let [t (transient [0 0 0 0 0])]
                   (println (probe t "héllo") (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("non-ascii-string", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("1 [1 0 0 0 0]\n", "", 0)
    );
}

#[test]
fn native_loop_char_loop_variable_matches_boxed() {
    // A `char` carried by `recur` is not an equality operand, so the loop
    // must keep its effects restartable.
    let src = r#"(defn probe [t s]
                   (loop [i 0 last 0]
                     (if (< i 3)
                       (do (assoc! t i i)
                           (recur (inc i) (nth s i)))
                       last)))
                 (let [t (transient [0 0 0])]
                   (println (probe t "abc") (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("char-loop-variable", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("c [0 1 2]\n", "", 0)
    );
}

#[test]
fn native_loop_let_bound_string_char_in_eq_matches_boxed() {
    // An edit-distance row: a `let`-bound `char` is used only by `=`.
    let src = r#"(defn probe [t s u]
                   (loop [i 0 acc 0]
                     (if (< i (count u))
                       (let [bi (nth u i)]
                         (assoc! t i (if (= (nth s i) bi) 1 0))
                         (recur (inc i) (+ acc (nth t i))))
                       acc)))
                 (let [t (transient [0 0 0 0])]
                   (println (probe t "abcd" "axcz") (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("let-bound-char-eq", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("2 [1 0 1 0]\n", "", 0)
    );
}

#[test]
fn native_loop_conj_and_assoc_undo_restart_matches_boxed() {
    // `conj!` and `assoc!` on one transient make it grow, so its `assoc!` is
    // undo-logged without the raw lock. The division after the effects
    // restarts the last iteration, and the boxed restart must see the
    // rolled-back transient, not a second copy of its effects.
    let src = r#"(defn probe [t]
                   (loop [i 0 acc 0]
                     (if (< i 3)
                       (do (conj! t i)
                           (assoc! t 0 (+ i 10))
                           (recur (inc i) (+ acc (quot 12 (- 2 i)))))
                       acc)))
                 (let [t (transient [0])]
                   (println (try (probe t) (catch Exception _ :div0)) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("conj-assoc-undo", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        (":div0 [12 0 1 2]\n", "", 0)
    );
}

#[test]
fn native_loop_replay_free_global_limit_matches_boxed() {
    // The loop reads a `def`'d int. Its `nth` of the mutated transient follows
    // an `assoc!`, so no iteration restarts after an effect and the loop runs
    // replay-free, with the global's entry check before the first iteration.
    let src = r#"(def limit 3)
                 (defn probe [t]
                   (loop [i 0 acc 0]
                     (if (< i limit)
                       (do (assoc! t i (* i 2))
                           (recur (inc i) (+ acc (nth t i))))
                       acc)))
                 (let [t (transient [0 0 0])]
                   (println (probe t) (persistent! t)))"#;
    let (stdout, stderr, code, _) = build_mode_and_run("replay-free-global", src, &[]);
    assert_eq!(
        (stdout.as_str(), stderr.as_str(), code),
        ("6 [0 2 4]\n", "", 0)
    );
}
