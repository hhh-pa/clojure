// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Issue #60 (S16) class-emulation tests: every feasible pin in
//! `docs/spec/zero-oos-s16-classemu/probes/*.out` reproduced against the
//! port, plus the documented divergences. Test names follow the
//! spec's §1.15 plan (`ns_imports_*`, `instance_*`, `type_*`,
//! `class_*`, `bases_*`, `supers_*`, `import_*`, `dotdot_*`,
//! `identical_*`, `printwriter_*`, `bean_*`, `cast_*`, `classq_*`,
//! `memfn_*`); each assertion cites its oracle row, and every
//! JVM-only row is skip-commented with its cause.
//!
//! Oracle command (see the spec's §2.6):
//! `CP=.../clojure-1.13.0-alpha10.jar:... java -Duser.language=en
//! -Duser.country=US -Duser.timezone=UTC -cp $CP clojure.main
//! docs/spec/zero-oos-s16-classemu/probes/<probe>.clj`.

use clj_eval::{Evaluator, SourceError, boot};
use clj_value::{PrintOpts, Value, pr_to_string};

fn pr(v: &Value) -> String {
    pr_to_string(v, &PrintOpts::pr())
}

/// Evaluate and return the pr-string of the LAST top-level form.
fn run(eval: &mut Evaluator, src: &str) -> String {
    eval.eval_source(src)
        .unwrap()
        .iter()
        .map(|v| match eval.realize_deep(v) {
            Ok(r) => pr(&r),
            Err(e) => panic!("realize failed: {e:?}"),
        })
        .last()
        .unwrap()
}

/// The `Class | message` of an uncaught throw (macroexpansion-time
/// throws surface as `Compile`, so both are accepted).
fn uncaught(eval: &mut Evaluator, src: &str) -> String {
    match eval.eval_source(src) {
        Err(SourceError::Uncaught(t)) => format!(
            "{} | {}",
            t.class.jvm_name(),
            t.message.as_deref().unwrap_or("")
        ),
        Err(SourceError::Compile(e)) => format!("{} | {}", e.class, e.message),
        Err(other) => panic!("expected an uncaught throw, got {other:?}"),
        Ok(vs) => panic!("expected a throw, got values: {vs:?}"),
    }
}

/// A compile error's `Class | message` (panics unless the failure
/// phase is compile).
fn compile_err(eval: &mut Evaluator, src: &str) -> String {
    match eval.eval_source(src) {
        Err(SourceError::Compile(e)) => format!("{} | {}", e.class, e.message),
        Err(other) => panic!("expected a compile error, got {other:?}"),
        Ok(vs) => panic!("expected a compile error, got values: {vs:?}"),
    }
}

/// Whether the failure is a bare compile error (no wrapper).
fn compile_is_bare(eval: &mut Evaluator, src: &str) -> bool {
    match eval.eval_source(src) {
        Err(SourceError::Compile(e)) => e.bare,
        Err(other) => panic!("expected a compile error, got {other:?}"),
        Ok(vs) => panic!("expected a compile error, got values: {vs:?}"),
    }
}

// Both sides bootstrap-loaded: one shared `java.base` clause (the
// port's `cce_message` matches the JVM here).
fn cce_bootstrap(from: &str, to: &str) -> String {
    format!(
        "java.lang.ClassCastException | class {from} cannot be cast to class {to} ({from} and {to} are in module java.base of loader 'bootstrap')"
    )
}

// A host-side name against a bootstrap target: the cross-loader
// clause (host descriptors in class position).
fn cce_cross(from: &str, to: &str) -> String {
    format!(
        "java.lang.ClassCastException | class {from} cannot be cast to class {to} ({from} is in unnamed module of loader 'app'; {to} is in module java.base of loader 'bootstrap')"
    )
}

// The oracle's `normctr`: scrub the eval/fn counters so closure
// displays compare (`user$eval103$fn__148` → `user$evalN$fn__N`).
fn normctr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == 'l' && out.ends_with("eva") && chars.peek().is_some_and(|d| d.is_ascii_digit()) {
            out.push('l');
            out.push('N');
            while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                chars.next();
            }
        } else if c == '_' && chars.peek() == Some(&'_') {
            let mut lookahead = chars.clone();
            lookahead.next();
            if lookahead.peek().is_some_and(|d| d.is_ascii_digit()) {
                out.push_str("__N");
                chars.next();
                while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                    chars.next();
                }
            } else {
                out.push(c);
            }
        } else {
            out.push(c);
        }
    }
    out
}

// ---- smoke ----

#[test]
fn smoke_import_and_class() {
    let mut eval = boot();
    assert_eq!(
        run(&mut eval, "(import 'java.lang.String)"),
        "java.lang.String"
    );
    assert_eq!(run(&mut eval, "(class \"a\")"), "java.lang.String");
    assert_eq!(
        run(&mut eval, "(str (class \"a\"))"),
        "\"class java.lang.String\""
    );
    assert_eq!(run(&mut eval, "(instance? String \"a\")"), "true");
}

// ---- import ----

#[test]
fn import_expansions() {
    let mut eval = boot();
    // i-expand-quote/bare: the port fans out to the hidden `__import*`
    // (the JVM emits `clojure.core/import*`).
    assert_eq!(
        run(&mut eval, "(macroexpand-1 '(import 'java.util.Date))"),
        "(do (clojure.core/__import* \"java.util.Date\"))"
    );
    assert_eq!(
        run(&mut eval, "(macroexpand-1 '(import java.util.Date))"),
        "(do (clojure.core/__import* \"java.util.Date\"))"
    );
    // i-expand-list/list-bare: package lists fan out per class.
    assert_eq!(
        run(
            &mut eval,
            "(macroexpand-1 '(import '(java.util Date Calendar)))"
        ),
        "(do (clojure.core/__import* \"java.util.Date\") (clojure.core/__import* \"java.util.Calendar\"))"
    );
    assert_eq!(
        run(&mut eval, "(macroexpand-1 '(import (java.util Date)))"),
        "(do (clojure.core/__import* \"java.util.Date\"))"
    );
    // i-expand-multi: specs concatenate in order.
    assert_eq!(
        run(
            &mut eval,
            "(macroexpand-1 '(import 'java.lang.Long '(java.util Date Calendar)))"
        ),
        "(do (clojure.core/__import* \"java.lang.Long\") (clojure.core/__import* \"java.util.Date\") (clojure.core/__import* \"java.util.Calendar\"))"
    );
}

#[test]
fn import_pred_and_ret() {
    let mut eval = boot();
    // `import` is a macro (the port has no `macro?`, so the
    // `:macro` meta flag proves it).
    assert_eq!(
        run(&mut eval, "(:macro (meta #'clojure.core/import))"),
        "true"
    );
    // i-ret: `import` returns the last class.
    assert_eq!(run(&mut eval, "(import 'java.util.Date)"), "java.util.Date");
    // i-import-multi-ret: the last class of a multi-spec import.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impmulti) (clojure.core/refer-clojure) (import 'java.util.Date '(java.util Calendar)))"
        ),
        "java.util.Calendar"
    );
}

#[test]
fn import_validation() {
    let mut eval = boot();
    // Every malformed spec is the spec error at expansion (cause
    // level): i-import-nil/empty/slash/num/badlist/lonely/qual-pkg/
    // qual-cls/list-str.
    let msg = "Call to clojure.core/import did not conform to spec.";
    for src in [
        "(import nil)",
        "(import '())",
        "(import 'java.util/Date)",
        "(import 5)",
        "(import '((a) B))",
        "(import '(java.util))",
        "(import '(a/b C))",
        "(import '(p a/b))",
        "(import '(p \"C\"))",
        "(import :kw)",
    ] {
        let err = uncaught(&mut eval, src);
        assert!(
            err == format!("clojure.lang.ExceptionInfo | {msg}"),
            "{src}: {err}"
        );
    }
    // i-expand-str: the expansion is lazy (the `mapcat` tail), so
    // `macroexpand-1` alone answers the unforced `(do ...)`; forcing
    // it (the oracle's `pr-str`) throws the bare spec error — the
    // JVM behaves the same way (its `mapcat` is lazy too).
    assert_eq!(
        uncaught(&mut eval, "(pr-str (macroexpand-1 '(import \"x\")))"),
        format!("clojure.lang.ExceptionInfo | {msg}")
    );
    // i-import-exdata: the oracle source verbatim — the message
    // matches and the port carries nil data (the JVM's spec
    // internals are unportable by design).
    assert_eq!(
        run(
            &mut eval,
            "(in-ns 'impexd) (clojure.core/refer-clojure) (try (eval '(clojure.core/import 5)) (catch Throwable t (let [c (loop [x t] (let [n (ex-cause x)] (if n (recur n) x)))] [(ex-message c) (sort (map str (keys (ex-data c))))])))"
        ),
        format!("[\"{msg}\" ()]")
    );
}

#[test]
fn import_hidden_native() {
    let mut eval = boot();
    // i-import*-resolve/import*-resolve-q: the JVM's `import*` is
    // compiler magic and resolves to nil — the port has no such var
    // either.
    assert_eq!(run(&mut eval, "(resolve 'import*)"), "nil");
    assert_eq!(run(&mut eval, "(resolve 'clojure.core/import*)"), "nil");
    // The port's `__import*` stands like `__new*`: a real public
    // var (referred, callable cross-namespace so the `import` macro
    // analyzes, unlisted in the matrix).
    assert_eq!(
        run(
            &mut eval,
            "[(resolve '__import*) (resolve 'clojure.core/__import*) (resolve '__new*)]"
        ),
        "[#'clojure.core/__import* #'clojure.core/__import* #'clojure.core/__new*]"
    );
    // A non-string arg fails the `String` cast (the macro only ever
    // emits strings, so this is direct-call misuse).
    assert_eq!(
        uncaught(&mut eval, "(clojure.core/__import* 5)"),
        cce_bootstrap("java.lang.Long", "java.lang.String")
    );
}

#[test]
fn import_unknown() {
    let mut eval = boot();
    // i-unknown/unknown-list/import-package: ClassNotFoundException
    // with the bare name (packages are not classes either).
    assert_eq!(
        uncaught(&mut eval, "(import 'foo.bar.Baz)"),
        "java.lang.ClassNotFoundException | foo.bar.Baz"
    );
    assert_eq!(
        uncaught(&mut eval, "(import '(foo.bar Baz))"),
        "java.lang.ClassNotFoundException | foo.bar.Baz"
    );
    assert_eq!(
        uncaught(&mut eval, "(import 'java.util)"),
        "java.lang.ClassNotFoundException | java.util"
    );
    // Dotless names never resolve (the JVM's `Class.forName`
    // likewise rejects them).
    assert_eq!(
        uncaught(&mut eval, "(import 'Point)"),
        "java.lang.ClassNotFoundException | Point"
    );
}

#[test]
fn import_dup_and_conflicts() {
    let mut eval = boot();
    // i-dup: the same class re-imports as a no-op returning it.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impdup) (clojure.core/refer-clojure) (import 'java.util.Date) (import 'java.util.Date))"
        ),
        "java.util.Date"
    );
    // i-conflict-class: a different class under the same simple name
    // is the `already refers to` state error.
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impcc) (clojure.core/refer-clojure) (import 'java.util.Date) (import 'java.sql.Date))"
        ),
        "java.lang.IllegalStateException | Date already refers to: class java.util.Date in namespace: impcc"
    );
    // i-conflict-def: over a var mapping is the module-shape
    // Var → Class cast failure (byte-equal to the oracle).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impcdef) (clojure.core/refer-clojure) (def Date 1) (import 'java.util.Date))"
        ),
        "java.lang.ClassCastException | class clojure.lang.Var cannot be cast to class java.lang.Class (clojure.lang.Var is in unnamed module of loader 'app'; java.lang.Class is in module java.base of loader 'bootstrap')"
    );
    // i-import-over-refer: over a referred var is the same failure.
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impa) (clojure.core/refer-clojure) (def Date 1) (in-ns 'impovr) (clojure.core/refer-clojure) (clojure.core/refer 'impa :only '[Date]) (import 'java.util.Date))"
        ),
        "java.lang.ClassCastException | class clojure.lang.Var cannot be cast to class java.lang.Class (clojure.lang.Var is in unnamed module of loader 'app'; java.lang.Class is in module java.base of loader 'bootstrap')"
    );
    // Over a var holding an instance (not the same-name descriptor):
    // the same `Var` → `Class` cast failure.
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impinst) (clojure.core/refer-clojure) (deftype IDate [x]) (def Date (IDate. 1)) (import 'java.util.Date))"
        ),
        "java.lang.ClassCastException | class clojure.lang.Var cannot be cast to class java.lang.Class (clojure.lang.Var is in unnamed module of loader 'app'; java.lang.Class is in module java.base of loader 'bootstrap')"
    );
}

#[test]
fn import_same_def_leniency() {
    let mut eval = boot();
    // A var holding the `HostVal::Def` of the same qualified name
    // imports as a no-op success (importing a type in its defining
    // namespace must not conflict when the JVM no-ops).
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype LenPoint [x]) (import 'user.LenPoint))"
        ),
        "user.LenPoint"
    );
    // ... but no import is recorded (the var still resolves).
    assert_eq!(run(&mut eval, "(class? (resolve 'LenPoint))"), "false");
    // A var holding any other descriptor still conflicts.
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (deftype LenA [x]) (deftype LenB [x]) (def LenB LenA) (import 'user.LenB))"
        ),
        "java.lang.ClassCastException | class clojure.lang.Var cannot be cast to class java.lang.Class (clojure.lang.Var is in unnamed module of loader 'app'; java.lang.Class is in module java.base of loader 'bootstrap')"
    );
    // A var rebound to an instance leaves no `HostDef` of the
    // name, so the import is unknown (like the JVM's failed load).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (deftype LenC [x]) (def LenC (LenC. 1)) (import 'user.LenC))"
        ),
        "java.lang.ClassNotFoundException | user.LenC"
    );
    // A var holding a plain value is unknown the same way.
    assert_eq!(
        uncaught(&mut eval, "(do (def Namb 1) (import 'user.Namb))"),
        "java.lang.ClassNotFoundException | user.Namb"
    );
}

#[test]
fn import_def_over_import() {
    let mut eval = boot();
    // i-def-over-import: `def` over an imported name is a compile
    // error. Two phases: the import commits, then the `def` fails to
    // analyze (one form cannot do both — analysis precedes runtime).
    run(
        &mut eval,
        "(do (in-ns 'impdef) (clojure.core/refer-clojure) (import 'java.util.Date))",
    );
    assert_eq!(
        compile_err(&mut eval, "(def Date 1)"),
        "java.lang.RuntimeException | Expecting var, but Date is mapped to class java.util.Date"
    );
    // The oracle's `eval` shape: the same cause under the
    // `CompilerException` wrap (cause-walked like `throwcause`).
    assert_eq!(
        run(
            &mut eval,
            "(try (eval '(def Date 1)) (catch Throwable t (let [c (loop [x t] (let [n (ex-cause x)] (if n (recur n) x)))] [(str (class c)) (ex-message c)])))"
        ),
        "[\"class java.lang.RuntimeException\" \"Expecting var, but Date is mapped to class java.util.Date\"]"
    );
    // i-def-over-import-after: the failed `def` leaves no var (the
    // port has no `find-var`, so `ns-interns` proves the absence)
    // and the import resolves.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impdef2) (clojure.core/refer-clojure) (import 'java.util.Date) (try (eval '(def Date 1)) (catch Throwable t nil)) [(resolve 'Date) (contains? (ns-interns 'impdef2) 'Date)])"
        ),
        "[java.util.Date false]"
    );
}

#[test]
fn import_intern_refer_unmap() {
    let mut eval = boot();
    // i-intern-over-import: `intern` silently replaces the import
    // (the port stays silent where the JVM warns on `*err*` —
    // captured through a `PrintWriter-on`).
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impin) (clojure.core/refer-clojure) (import 'java.util.Date) (let [warns (atom []) pw (PrintWriter-on (fn [s] (swap! warns conj s)) nil)] (binding [*err* pw] (intern 'impin 'Date 5)) (.flush pw) [(resolve 'Date) (get (ns-imports 'impin) 'Date) @warns]))"
        ),
        "[#'impin/Date nil []]"
    );
    // i-refer-over-import / i-refer-removes-import: `refer` wins
    // resolution and removes the import.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impc) (clojure.core/refer-clojure) (def Date 1) (in-ns 'imprf) (clojure.core/refer-clojure) (import 'java.util.Date) (clojure.core/refer 'impc :only '[Date]) (resolve 'Date))"
        ),
        "#'impc/Date"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impg) (clojure.core/refer-clojure) (def Date 1) (in-ns 'imph) (clojure.core/refer-clojure) (import 'java.util.Date) (clojure.core/refer 'impg :only '[Date]) [(resolve 'Date) (get (ns-imports 'imph) 'Date)])"
        ),
        "[#'impg/Date nil]"
    );
    // i-refer-warn: the JVM warns; the port stays silent.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impe) (clojure.core/refer-clojure) (def Date 1) (in-ns 'impf) (clojure.core/refer-clojure) (import 'java.util.Date) (let [warns (atom []) pw (PrintWriter-on (fn [s] (swap! warns conj s)) nil)] (binding [*err* pw] (clojure.core/refer 'impe :only '[Date])) (.flush pw) @warns))"
        ),
        "[]"
    );
    // i-unmap: `ns-unmap` drops the import too.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impun) (clojure.core/refer-clojure) (import 'java.util.Date) (ns-unmap 'impun 'Date) [(resolve 'Date) (contains? (ns-imports 'impun) 'Date)])"
        ),
        "[nil false]"
    );
}

#[test]
fn import_into_removed_ns_records_nothing() {
    let mut eval = boot();
    // i-removed-ns: in a removed current namespace, `resolve_in`
    // answers the tombstone target but the live-only `lookup`
    // misses, so the import falls through and records nothing
    // (the live-only write drops) while still answering the
    // class — and nothing resurrects the namespace.
    run(
        &mut eval,
        "(do (in-ns 'impgone) (clojure.core/refer-clojure) (intern 'impgone 'Date 5) (remove-ns 'impgone))",
    );
    assert_eq!(run(&mut eval, "(import 'java.util.Date)"), "java.util.Date");
    assert_eq!(run(&mut eval, "(resolve 'Date)"), "#'impgone/Date");
    assert_eq!(run(&mut eval, "(nil? (find-ns 'impgone))"), "true");
}

#[test]
fn import_deftype_roundtrip() {
    let mut eval = boot();
    // i-deftype-import/construct: host types import by qualified name
    // and construct through the import.
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype ImpPoint [x]) (in-ns 'imp8) (clojure.core/refer-clojure) (import 'user.ImpPoint) (resolve 'ImpPoint))"
        ),
        "user.ImpPoint"
    );
    assert_eq!(
        run(&mut eval, "(.getName ^Class (class (eval '(ImpPoint. 1))))"),
        "\"user.ImpPoint\""
    );
    // i-construct: `(Date. 0)` constructs through the import on the
    // JVM; the port has no `Date` values, so the non-allow-listed
    // class takes the uniform ctor miss (#120 slice 2, spec N4 —
    // at runtime; the JVM rejects the arity at compile time).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impdt) (clojure.core/refer-clojure) (import 'java.util.Date) (eval '(Date. 0)))"
        ),
        "java.lang.IllegalArgumentException | No matching ctor found for class java.util.Date"
    );
}

#[test]
fn construct_via_class_values() {
    // The `__new*` class arm (§1.8): a class value resolves through
    // its name to a `HostDef` and constructs; an emulated name
    // builds (#120 slice 2); any other JDK name is the uniform
    // ctor miss; an interface def is the missing-ctor error.
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype NCV [x]) (let [c (import 'user.NCV)] (class (clojure.core/__new* c 5))))"
        ),
        "user.NCV"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (import 'java.lang.String) (clojure.core/__new* String \"x\"))"
        ),
        "\"x\""
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (definterface NCI (m [x])) (let [c (import 'user.NCI)] (clojure.core/__new* c)))"
        ),
        "java.lang.IllegalArgumentException | No matching ctor found for class user.NCI"
    );
}

#[test]
fn import_struct_name() {
    let mut eval = boot();
    // A struct name resolves (it is a `HostDef`) and carves to the
    // reported `$Def` class.
    assert_eq!(
        run(
            &mut eval,
            "(do (defstruct isq :a) (in-ns 'impst) (clojure.core/refer-clojure) (import 'user.isq) (str (resolve 'isq)))"
        ),
        "\"class clojure.lang.PersistentStructMap$Def\""
    );
}

// i-fqn-eval (#120 slice 1): the JVM evaluates bare
// `java.lang.String` to the class (oracle `val-fq-String`), and
// the port now agrees — `Class.forName` made dotted bare names
// honorable. Missing dotted names are `ClassNotFoundException`
// (oracle `val-fq-missing`).
#[test]
fn import_fqn_resolves() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "java.lang.String"), "java.lang.String");
    assert_eq!(
        run(&mut eval, "(eval 'java.lang.String)"),
        "java.lang.String"
    );
    assert_eq!(
        compile_err(&mut eval, "java.no.Klass"),
        "java.lang.ClassNotFoundException | java.no.Klass"
    );
}

// i-ns-clause: the JVM's `(ns impns2 (:import ...))` imports, and
// the port accepts the `:import` clause too since the recipes
// drop-in (issue #201; `ns_import_clause_201` in `ns_vars.rs`
// pins the prefix-list/quote/error shapes).
#[test]
fn import_ns_clause_accepted_201() {
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(do (ns impns2 (:import java.util.Date)) (str Date))"
        ),
        "\"class java.util.Date\""
    );
}

// i-static-field, i-static-call: no statics surface exists on the
// port (`Integer/MAX_VALUE`, `Integer/parseInt` are follow-ups) —
// JVM-only rows, skip-commented with cause.

// ---- ns-imports ----

// The 106 JVM default-import keys in oracle i-defaults order (#74).
const IMPFRESH_KEYS: &[&str] = &[
    "AbstractMethodError",
    "Appendable",
    "ArithmeticException",
    "ArrayIndexOutOfBoundsException",
    "ArrayStoreException",
    "AssertionError",
    "AutoCloseable",
    "BigDecimal",
    "BigInteger",
    "Boolean",
    "BootstrapMethodError",
    "Byte",
    "Callable",
    "CharSequence",
    "Character",
    "Class",
    "ClassCastException",
    "ClassCircularityError",
    "ClassFormatError",
    "ClassLoader",
    "ClassNotFoundException",
    "ClassValue",
    "CloneNotSupportedException",
    "Cloneable",
    "Comparable",
    "Compiler",
    "Deprecated",
    "Double",
    "Enum",
    "EnumConstantNotPresentException",
    "Error",
    "Exception",
    "ExceptionInInitializerError",
    "ExceptionInfo",
    "Float",
    "IllegalAccessError",
    "IllegalAccessException",
    "IllegalArgumentException",
    "IllegalCallerException",
    "IllegalMonitorStateException",
    "IllegalStateException",
    "IllegalThreadStateException",
    "IncompatibleClassChangeError",
    "IndexOutOfBoundsException",
    "InheritableThreadLocal",
    "InstantiationError",
    "InstantiationException",
    "Integer",
    "InternalError",
    "InterruptedException",
    "Iterable",
    "LayerInstantiationException",
    "LinkageError",
    "Long",
    "Math",
    "ModuleLayer",
    "NegativeArraySizeException",
    "NoClassDefFoundError",
    "NoSuchFieldError",
    "NoSuchFieldException",
    "NoSuchMethodError",
    "NoSuchMethodException",
    "NullPointerException",
    "Number",
    "NumberFormatException",
    "Object",
    "OutOfMemoryError",
    "Override",
    "Package",
    "Process",
    "ProcessBuilder",
    "ProcessHandle",
    "Readable",
    "ReflectiveOperationException",
    "Runnable",
    "Runtime",
    "RuntimeException",
    "RuntimePermission",
    "SecurityException",
    "SecurityManager",
    "Short",
    "StackOverflowError",
    "StackTraceElement",
    "StackWalker",
    "StrictMath",
    "String",
    "StringBuffer",
    "StringBuilder",
    "StringIndexOutOfBoundsException",
    "SuppressWarnings",
    "System",
    "Thread",
    "Thread$State",
    "Thread$UncaughtExceptionHandler",
    "ThreadDeath",
    "ThreadGroup",
    "ThreadLocal",
    "Throwable",
    "TypeNotPresentException",
    "UnknownError",
    "UnsatisfiedLinkError",
    "UnsupportedClassVersionError",
    "UnsupportedOperationException",
    "VerifyError",
    "VirtualMachineError",
    "Void",
];

#[test]
fn ns_imports_table() {
    let mut eval = boot();
    // i-ns-imports: explicit imports are listed alongside the 106
    // JVM defaults (#74); `Date` is not a default, so the explicit
    // import adds the 107th entry — full sorted key list, byte-equal
    // to the oracle i-ns-imports row.
    let mut want_all = IMPFRESH_KEYS.to_vec();
    want_all.push("Date");
    want_all.sort();
    let want_list = format!(
        "({})",
        want_all
            .iter()
            .map(|k| format!("\"{k}\""))
            .collect::<Vec<_>>()
            .join(" ")
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'imp1) (clojure.core/refer-clojure) (import 'java.util.Date) [(count (ns-imports 'imp1)) (get (ns-imports 'imp1) 'Date) (sort (map str (keys (ns-imports 'imp1))))])"
        ),
        format!("[107 java.util.Date {want_list}]")
    );
    // i-ns-imports-nsobj/val: `ns-imports` maps simple names to
    // classes (namespace objects coerce like symbols).
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impni) (clojure.core/refer-clojure) (import 'java.util.Date) (get (ns-imports (the-ns 'impni)) 'Date))"
        ),
        "java.util.Date"
    );
    // i-ns-map: `ns-map` layers imports under refers/interns.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impnm) (clojure.core/refer-clojure) (import 'java.util.Date) (get (ns-map 'impnm) 'Date))"
        ),
        "java.util.Date"
    );
    // i-ns-publics/interns: imports are not vars.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impnp) (clojure.core/refer-clojure) (import 'java.util.Date) [(contains? (ns-publics 'impnp) 'Date) (contains? (ns-interns 'impnp) 'Date)])"
        ),
        "[false false]"
    );
    // i-resolve/ns-resolve/value-pos: resolution answers the class.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'imprs) (clojure.core/refer-clojure) (import 'java.lang.Number) [(resolve 'Number) (ns-resolve 'imprs 'Number) (eval 'Number)])"
        ),
        "[java.lang.Number java.lang.Number java.lang.Number]"
    );
    // i-defaults (#74): a fresh namespace carries the JVM's 106
    // default imports, byte-equal to the oracle key list.
    assert_eq!(IMPFRESH_KEYS.len(), 106);
    let want_keys = format!(
        "({})",
        IMPFRESH_KEYS
            .iter()
            .map(|k| format!("\"{k}\""))
            .collect::<Vec<_>>()
            .join(" ")
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (create-ns 'impfresh) (sort (map str (keys (ns-imports 'impfresh)))))"
        ),
        want_keys
    );
    assert_eq!(
        run(
            &mut eval,
            "[(count (ns-imports 'impfresh)) (get (ns-imports 'impfresh) 'String) (get (ns-imports 'impfresh) 'ExceptionInfo) (get (ns-imports 'impfresh) 'Thread$State) (get (ns-imports 'impfresh) 'Compiler) (get (ns-imports 'impfresh) 'BigDecimal) (get (ns-imports 'impfresh) 'Callable) (get (ns-imports 'impfresh) 'Readable)]"
        ),
        "[106 java.lang.String clojure.lang.ExceptionInfo java.lang.Thread$State clojure.lang.Compiler java.math.BigDecimal java.util.concurrent.Callable java.lang.Readable]"
    );
}

// #74: default-import behaviors beyond the key list — fresh-ns
// class resolution, same-default no-op, and explicit-over-default
// conflict (the JVM throws: `referenceClass` draws no
// default/explicit distinction).
#[test]
fn default_imports() {
    let mut eval = boot();
    // Fresh-ns `(instance? String 1)` is runtime `false` (was the
    // §1.5 compile error before #74).
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impd1) (clojure.core/refer-clojure) (clojure.core/instance? String 1))"
        ),
        "false"
    );
    // Same-as-default explicit import is a no-op success.
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impd2) (clojure.core/refer-clojure) (import 'java.lang.String) [(count (ns-imports 'impd2)) (resolve 'String)])"
        ),
        "[106 java.lang.String]"
    );
    // Explicit-over-different-default throws `already refers to`
    // (explicit does NOT silently win over defaults): a host type
    // whose simple name hits a default. (`String` is unmapped in
    // `box` first: defining over a default is the def-over-import
    // compile error on the port, while the JVM defines the class and
    // then throws `already refers to` from the macro's trailing
    // import — phase, error, and side effects all diverge, §1.8.)
    run(
        &mut eval,
        "(do (create-ns 'box) (in-ns 'box) (clojure.core/refer-clojure) (ns-unmap 'box 'String) (deftype String [x]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        compile_err(
            &mut eval,
            "(do (in-ns 'impdd) (clojure.core/refer-clojure) (deftype String [x]))"
        ),
        "java.lang.RuntimeException | Expecting var, but String is mapped to class java.lang.String"
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impd3) (clojure.core/refer-clojure) (import 'box.String))"
        ),
        "java.lang.IllegalStateException | String already refers to: class java.lang.String in namespace: impd3"
    );
    // The failed conflict installs nothing.
    assert_eq!(run(&mut eval, "(count (ns-imports 'impd3))"), "106");
    // `java.lang.Compiler` was removed in JDK 21: no row, so the
    // import is CNFE (guards the B2 fix against row resurrection).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impd4) (clojure.core/refer-clojure) (import 'java.lang.Compiler))"
        ),
        "java.lang.ClassNotFoundException | java.lang.Compiler"
    );
    // `def` over a default is the same def-over-import compile error.
    assert_eq!(
        compile_err(
            &mut eval,
            "(do (in-ns 'impd5) (clojure.core/refer-clojure) (def String 1))"
        ),
        "java.lang.RuntimeException | Expecting var, but String is mapped to class java.lang.String"
    );
    // `intern` over a default replaces it (removal, not shadow — the
    // JVM additionally warns, §2.4).
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impd6) (clojure.core/refer-clojure) (intern 'impd6 'String 1) [(resolve 'String) (contains? (ns-imports 'impd6) 'String)])"
        ),
        "[#'impd6/String false]"
    );
    // `refer` over a default replaces it likewise.
    run(
        &mut eval,
        "(do (create-ns 'box2) (in-ns 'box2) (clojure.core/refer-clojure) (ns-unmap 'box2 'String) (def String 1) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (in-ns 'impd7) (clojure.core/refer-clojure) (refer 'box2 :only '[String]) [(resolve 'String) (contains? (ns-imports 'impd7) 'String)])"
        ),
        "[#'box2/String false]"
    );
    // Var-backed host imports (§1.8 limitation): unmapping the
    // defining var breaks later imports (CNFE), where the JVM's
    // loaded class persists. Last: `impd3` needed `box.String`
    // resolvable above.
    run(&mut eval, "(ns-unmap 'box 'String)");
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (in-ns 'impd8) (clojure.core/refer-clojure) (import 'box.String))"
        ),
        "java.lang.ClassNotFoundException | box.String"
    );
}

#[test]
fn ns_imports_coercions() {
    let mut eval = boot();
    // i-ns-imports-str: a string arg is the short-shape `String` →
    // `Symbol` cast failure (the oracle shows the module shape).
    assert_eq!(
        uncaught(&mut eval, "(ns-imports \"x\")"),
        "java.lang.ClassCastException | Cannot cast java.lang.String to clojure.lang.Symbol"
    );
    // i-ns-imports-nil: nil is the missing-key NPE (byte-equal to
    // the oracle through the shared helper).
    assert_eq!(
        uncaught(&mut eval, "(ns-imports nil)"),
        "java.lang.NullPointerException | Cannot invoke \"Object.hashCode()\" because \"key\" is null"
    );
    // i-ns-imports-missing: unknown namespaces error.
    assert_eq!(
        uncaught(&mut eval, "(ns-imports 'nosuchnsxyz)"),
        "java.lang.Exception | No namespace: nosuchnsxyz found"
    );
}

// ---- instance? ----
//
// The oracle sources use short names (`String`, `Object`, ...) via
// the JVM's default imports. The port has none (§1.7), so each test
// imports what its rows name; the pinned VALUES are byte-equal.

// c-inst-basic-t/basic-f, c-inst-object/object-nil/nil-x, c-inst-num,
// c-inst-class, c-inst-ho, c-inst-order,
// c-inst-iface/serial/comparable: membership through the lattice
// (FQNs import first — bare dotted names stay unresolvable, §1.8).
#[test]
fn instance_basics() {
    let mut eval = boot();
    run(
        &mut eval,
        "(import 'java.lang.String 'java.lang.Long 'java.lang.Object 'java.lang.Number 'java.lang.Comparable 'java.lang.Class 'java.io.Serializable 'clojure.lang.IPersistentVector)",
    );
    assert_eq!(run(&mut eval, "(instance? String \"a\")"), "true");
    assert_eq!(run(&mut eval, "(instance? String 1)"), "false");
    assert_eq!(run(&mut eval, "(instance? Object \"a\")"), "true");
    assert_eq!(run(&mut eval, "(instance? Object nil)"), "false");
    assert_eq!(run(&mut eval, "(instance? String nil)"), "false");
    assert_eq!(run(&mut eval, "(instance? Number 1)"), "true");
    assert_eq!(run(&mut eval, "(instance? Class String)"), "true");
    assert_eq!(run(&mut eval, "(instance? IPersistentVector [1])"), "true");
    assert_eq!(run(&mut eval, "(instance? Serializable \"a\")"), "true");
    assert_eq!(run(&mut eval, "(instance? Comparable 1)"), "true");
    // c-inst-ho: higher-order through the var.
    assert_eq!(
        run(&mut eval, "(map instance? [String Long] [\"a\" 1])"),
        "(true true)"
    );
    // c-inst-order: the class position evaluates first.
    assert_eq!(
        run(
            &mut eval,
            "(let [a (atom [])] [(instance? (do (swap! a conj :c) String) (do (swap! a conj :x) \"a\")) @a])"
        ),
        "[true [:c :x]]"
    );
}

// c-inst-iseq-t/f: the `ISeq` shape agrees with the `seq?` rewrite.
#[test]
fn instance_seq_rewrite() {
    let mut eval = boot();
    run(&mut eval, "(import 'clojure.lang.ISeq)");
    assert_eq!(run(&mut eval, "(instance? ISeq '())"), "true");
    assert_eq!(run(&mut eval, "(instance? ISeq [])"), "false");
    // A direct qualified 2-arg call falls through to the var.
    assert_eq!(run(&mut eval, "(clojure.core/instance? ISeq '())"), "true");
    // c-inst-macroexpand/resolve: no macro; a real var.
    assert_eq!(
        run(&mut eval, "(macroexpand '(instance? String \"a\"))"),
        "(instance? String \"a\")"
    );
    assert_eq!(
        run(&mut eval, "(resolve 'instance?)"),
        "#'clojure.core/instance?"
    );
}

// c-inst-var-apply/var-apply-f/var-arity: first-class use through the var.
#[test]
fn instance_var_calls() {
    let mut eval = boot();
    run(&mut eval, "(import 'java.lang.String)");
    assert_eq!(
        run(
            &mut eval,
            "(apply @#'clojure.core/instance? [String \"a\"])"
        ),
        "true"
    );
    assert_eq!(
        run(&mut eval, "(apply @#'clojure.core/instance? [String 1])"),
        "false"
    );
    assert_eq!(
        uncaught(&mut eval, "(apply @#'clojure.core/instance? [String])"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/instance?"
    );
    // c-inst-var-class: the root is a counter-free native (the JVM
    // reports its `instance_QMARK__` fn with a build counter).
    assert_eq!(
        normctr(&run(
            &mut eval,
            "(.getName ^Class (class @#'clojure.core/instance?))"
        )),
        "\"clojure.core$instance_QMARK_\""
    );
}

// c-inst-arity1/3: unqualified wrong arities fail at runtime (minus
// the JVM's `--N` defn suffix); direct qualified calls reject at
// compile time instead (same text — §2.4 phase divergence).
#[test]
fn instance_arities() {
    let mut eval = boot();
    run(&mut eval, "(import 'java.lang.String)");
    assert_eq!(
        uncaught(&mut eval, "(instance? String)"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/instance?"
    );
    assert_eq!(
        uncaught(&mut eval, "(instance? String \"a\" \"b\")"),
        "clojure.lang.ArityException | Wrong number of args (3) passed to: clojure.core/instance?"
    );
    assert_eq!(
        compile_err(&mut eval, "(clojure.core/instance? String)"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/instance?"
    );
    assert!(!compile_is_bare(
        &mut eval,
        "(clojure.core/instance? String)"
    ));
    assert_eq!(
        compile_err(&mut eval, "(clojure.core/instance? String \"a\" \"b\")"),
        "clojure.lang.ArityException | Wrong number of args (3) passed to: clojure.core/instance?"
    );
    assert!(!compile_is_bare(
        &mut eval,
        "(clojure.core/instance? String \"a\" \"b\")"
    ));
}

// c-inst-nil-class/nonclass: nil is the JVM-exact NPE, a non-class
// the module-shape cast failure.
#[test]
fn instance_errors() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(instance? nil \"a\")"),
        "java.lang.NullPointerException | Cannot invoke \"java.lang.Class.isInstance(Object)\" because \"c\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(instance? 1 \"a\")"),
        cce_bootstrap("java.lang.Long", "java.lang.Class")
    );
}

// Class-position descriptors fold through the registry (records,
// deftypes, interfaces); instances, struct descriptors, and folded
// names with no entry are the cross-loader cast failure (§1.5).
#[test]
fn instance_descriptors() {
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(do (defrecord IQRec [x]) (def IQI (IQRec. 1)) [(instance? IQRec IQI) (instance? IQRec {:x 1})])"
        ),
        "[true false]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype IQDet [x]) (def IQD (IQDet. 1)) (instance? IQDet IQD))"
        ),
        "true"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface IQIfc (m [x])) (instance? IQIfc (reify IQIfc (m [t x] x))))"
        ),
        "true"
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (defrecord IQRec2 [x]) (instance? (IQRec2. 1) {:x 1}))"
        ),
        cce_cross("user.IQRec2", "java.lang.Class")
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (defstruct iqs :a) (instance? iqs (struct iqs 1)))"
        ),
        cce_cross("clojure.lang.PersistentStructMap$Def", "java.lang.Class")
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (deftype IQGone [x]) (def IQG IQGone) (ns-unmap *ns* 'IQGone) (instance? IQG 1))"
        ),
        cce_cross("user.IQGone", "java.lang.Class")
    );
}

// ---- type ----

// c-type-plain/nil/nometa/class/meta/meta-str/meta-nil/meta-false/
// sym-meta + c-type-arity0/2: `(or (:type (meta x)) (class x))`.
#[test]
fn type_queries() {
    let mut eval = boot();
    run(&mut eval, "(import 'java.lang.String)");
    assert_eq!(run(&mut eval, "(type \"a\")"), "java.lang.String");
    assert_eq!(run(&mut eval, "(type nil)"), "nil");
    assert_eq!(run(&mut eval, "(type 1)"), "java.lang.Long");
    assert_eq!(run(&mut eval, "(type String)"), "java.lang.Class");
    assert_eq!(
        run(&mut eval, "(type (with-meta [1] {:type :foo}))"),
        ":foo"
    );
    assert_eq!(
        run(&mut eval, "(type (with-meta [1] {:type \"bar\"}))"),
        "\"bar\""
    );
    assert_eq!(
        run(&mut eval, "(type (with-meta [1] {:type nil}))"),
        "clojure.lang.PersistentVector"
    );
    assert_eq!(
        run(&mut eval, "(type (with-meta [1] {:type false}))"),
        "clojure.lang.PersistentVector"
    );
    assert_eq!(run(&mut eval, "(type (with-meta 's {:type :t}))"), ":t");
    assert_eq!(
        uncaught(&mut eval, "(type)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/type"
    );
    assert_eq!(
        uncaught(&mut eval, "(type 1 2)"),
        "clojure.lang.ArityException | Wrong number of args (2) passed to: clojure.core/type"
    );
}

// ---- class ----

// c-class-str/nil/int/bool/char/kw/sym/vec/map/set/list/var/regex/
// ns/bigint/bigdec/ratio/double/lazy/cons-nil/cons/range/subvec/entry/
// delay/atom/agent/volatile/exinfo/out/err/class/multifn/sortedmap/
// sortedset/emptylist + c-class-arity0/2: one class per kind.
#[test]
fn class_queries() {
    let mut eval = boot();
    run(&mut eval, "(import 'java.lang.String)");
    let cases = [
        ("(class \"a\")", "java.lang.String"),
        ("(class nil)", "nil"),
        ("(class 1)", "java.lang.Long"),
        ("(class true)", "java.lang.Boolean"),
        ("(class \\a)", "java.lang.Character"),
        ("(class :a)", "clojure.lang.Keyword"),
        ("(class 'a)", "clojure.lang.Symbol"),
        ("(class [1])", "clojure.lang.PersistentVector"),
        ("(class {:a 1})", "clojure.lang.PersistentArrayMap"),
        ("(class #{1})", "clojure.lang.PersistentHashSet"),
        ("(class '(1))", "clojure.lang.PersistentList"),
        ("(class #'map)", "clojure.lang.Var"),
        ("(class #\"x\")", "java.util.regex.Pattern"),
        ("(class *ns*)", "clojure.lang.Namespace"),
        ("(class (bigint 5))", "clojure.lang.BigInt"),
        ("(class 1.5M)", "java.math.BigDecimal"),
        ("(class 1/3)", "clojure.lang.Ratio"),
        ("(class 1.5)", "java.lang.Double"),
        ("(class (map inc [1]))", "clojure.lang.LazySeq"),
        ("(class (cons 1 nil))", "clojure.lang.PersistentList"),
        ("(class (cons 1 '(2)))", "clojure.lang.Cons"),
        ("(class (range 3))", "clojure.lang.LongRange"),
        (
            "(class (subvec [1 2] 0 1))",
            "clojure.lang.APersistentVector$SubVector",
        ),
        ("(class (first {:a 1}))", "clojure.lang.MapEntry"),
        ("(class (delay 1))", "clojure.lang.Delay"),
        ("(class (atom 1))", "clojure.lang.Atom"),
        ("(class (agent 1))", "clojure.lang.Agent"),
        ("(class (volatile! 1))", "clojure.lang.Volatile"),
        ("(class (ex-info \"x\" {}))", "clojure.lang.ExceptionInfo"),
        ("(class *out*)", "java.io.OutputStreamWriter"),
        ("(class *err*)", "java.io.PrintWriter"),
        ("(class String)", "java.lang.Class"),
        ("(do (defmulti cm :k) (class cm))", "clojure.lang.MultiFn"),
        (
            "(class (sorted-map :a 1))",
            "clojure.lang.PersistentTreeMap",
        ),
        ("(class (sorted-set 1))", "clojure.lang.PersistentTreeSet"),
        ("(class '())", "clojure.lang.PersistentList$EmptyList"),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
    // c-class-fn: the closure display, counters scrubbed (byte-equal
    // to the oracle after `normctr`).
    assert_eq!(
        normctr(&run(&mut eval, "(.getName ^Class (class (fn [x] x)))")),
        "\"user$evalN$fn__N\""
    );
    // c-class-arith: the oracle constructs `(ArithmeticException.
    // "x")`; the port has no JDK construction (§1.8), so the same
    // class arrives via a caught divide-by-zero.
    assert_eq!(
        run(
            &mut eval,
            "(try (/ 1 0) (catch ArithmeticException t (class t)))"
        ),
        "java.lang.ArithmeticException"
    );
    // c-class-object: `(Object.)` constructs a bare `Object`
    // (#120 slice 2, oracle `ctor-obj-class`).
    assert_eq!(
        run(
            &mut eval,
            "(do (import 'java.lang.Object) (class (Object.)))"
        ),
        "java.lang.Object"
    );
    // c-class-tagged: `tagged-literal` has no port constructor and no
    // bare tagged value is surface-reachable — JVM-only row.
    // c-class-readercond: the constructor is out of scope; the same
    // class arrives through the preserving reader.
    assert_eq!(
        run(
            &mut eval,
            "(class (read-string {:read-cond :preserve} \"#?(1)\"))"
        ),
        "clojure.lang.ReaderConditional"
    );
    // c-class-arity0/2.
    assert_eq!(
        uncaught(&mut eval, "(class)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/class"
    );
    assert_eq!(
        uncaught(&mut eval, "(class 1 2)"),
        "clojure.lang.ArityException | Wrong number of args (2) passed to: clojure.core/class"
    );
}

// c-name-eduction/reduced/future/promise/iteration/reader/chunk/
// chunkbuf/matcher/struct/thash/tvec/tarr/tset/seq-smallmap/seq-set/
// seq-sortedset/keys/keys-big/vals/rseq/subvec-seq/sort/str-seq/
// vec-seq/native/native-fixed: port-reported names verified against
// the oracle (counters scrubbed where the JVM counts).
#[test]
fn class_names() {
    let mut eval = boot();
    let cases = [
        (
            "(.getName ^Class (class (eduction (map inc) [1])))",
            "\"clojure.core.Eduction\"",
        ),
        (
            "(.getName ^Class (class (reduced 1)))",
            "\"clojure.lang.Reduced\"",
        ),
        (
            "(.getName ^Class (class *in*))",
            "\"clojure.lang.LineNumberingPushbackReader\"",
        ),
        (
            "(let [b (chunk-buffer 2)] (chunk-append b 1) (.getName ^Class (class (chunk b))))",
            "\"clojure.lang.ArrayChunk\"",
        ),
        (
            "(.getName ^Class (class (chunk-buffer 2)))",
            "\"clojure.lang.ChunkBuffer\"",
        ),
        (
            "(.getName ^Class (class (re-matcher #\"x\" \"x\")))",
            "\"java.util.regex.Matcher\"",
        ),
        (
            "(do (defstruct cs :a) [(.getName ^Class (class (struct cs 1))) (.getName ^Class (class cs)) (.getName ^Class (class (accessor cs :a)))])",
            "[\"clojure.lang.PersistentStructMap\" \"clojure.lang.PersistentStructMap$Def\" \"clojure.lang.PersistentStructMap$1\"]",
        ),
        (
            "(.getName ^Class (class (transient (into {} (map (fn [i] [i i]) (range 20))))))",
            "\"clojure.lang.PersistentHashMap$TransientHashMap\"",
        ),
        (
            "(.getName ^Class (class (transient [1])))",
            "\"clojure.lang.PersistentVector$TransientVector\"",
        ),
        (
            "(.getName ^Class (class (transient {:a 1})))",
            "\"clojure.lang.PersistentArrayMap$TransientArrayMap\"",
        ),
        (
            "(.getName ^Class (class (transient #{1})))",
            "\"clojure.lang.PersistentHashSet$TransientHashSet\"",
        ),
        (
            "(.getName ^Class (class (seq {:a 1})))",
            "\"clojure.lang.PersistentArrayMap$Seq\"",
        ),
        (
            "(.getName ^Class (class (seq #{1 2})))",
            "\"clojure.lang.APersistentMap$KeySeq\"",
        ),
        (
            "(.getName ^Class (class (seq (sorted-set 1 2))))",
            "\"clojure.lang.APersistentMap$KeySeq\"",
        ),
        (
            "(.getName ^Class (class (keys {:a 1})))",
            "\"clojure.lang.APersistentMap$KeySeq\"",
        ),
        (
            "(.getName ^Class (class (keys (into {} (map (fn [i] [i i]) (range 30))))))",
            "\"clojure.lang.APersistentMap$KeySeq\"",
        ),
        (
            "(.getName ^Class (class (vals {:a 1})))",
            "\"clojure.lang.APersistentMap$ValSeq\"",
        ),
        (
            "(.getName ^Class (class (rseq [1 2])))",
            "\"clojure.lang.APersistentVector$RSeq\"",
        ),
        (
            "(.getName ^Class (class (seq (subvec [1 2 3] 0 2))))",
            "\"clojure.lang.APersistentVector$Seq\"",
        ),
        (
            "(.getName ^Class (class (sort [2 1])))",
            "\"clojure.lang.ArraySeq\"",
        ),
        (
            "(.getName ^Class (class (seq \"ab\")))",
            "\"clojure.lang.StringSeq\"",
        ),
        (
            "(.getName ^Class (class (seq [1 2])))",
            "\"clojure.lang.PersistentVector$ChunkedSeq\"",
        ),
        ("(.getName ^Class (class map))", "\"clojure.core$map\""),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
    // c-name-future/promise/iteration: the port reports the stable
    // counter-free names (the JVM mints per-call-site reify classes).
    assert_eq!(
        run(&mut eval, "(.getName ^Class (class (future 1)))"),
        "\"clojure.core$future_call$reify\""
    );
    assert_eq!(
        run(&mut eval, "(.getName ^Class (class (promise)))"),
        "\"clojure.core$promise$reify\""
    );
    assert_eq!(
        run(
            &mut eval,
            "(.getName ^Class (class (iteration (fn [x] (when (< x 3) [:a (inc x)])) :initk 0)))"
        ),
        "\"clojure.core$iteration\""
    );
    // c-name-native-fixed: the port's natives are counter-free (the
    // JVM's `:static` natives carry a build counter).
    assert_eq!(
        run(&mut eval, "(.getName ^Class (class first))"),
        "\"clojure.core$first\""
    );
    // c-name-seq-bigmap-oo/seq-sortedmap-oo: the two divergent seq
    // simplifications (§1.4) — the port names rule here.
    assert_eq!(
        run(
            &mut eval,
            "(.getName ^Class (class (seq (into {} (map (fn [i] [i i]) (range 30))))))"
        ),
        "\"clojure.lang.APersistentMap$KeySeq\""
    );
    assert_eq!(
        run(
            &mut eval,
            "(.getName ^Class (class (seq (sorted-map :a 1 :b 2))))"
        ),
        "\"clojure.lang.PersistentArrayMap$Seq\""
    );
}

// ---- class? ----

// c-class?-t/f-str/f-nil/f-iface + c-class?-arity0/2: `(instance?
// Class x)` — interfaces are classes too.
#[test]
fn classq_queries() {
    let mut eval = boot();
    run(
        &mut eval,
        "(import 'java.lang.String 'java.lang.Long 'java.lang.Comparable)",
    );
    assert_eq!(run(&mut eval, "(class? String)"), "true");
    assert_eq!(run(&mut eval, "(class? \"a\")"), "false");
    assert_eq!(run(&mut eval, "(class? nil)"), "false");
    assert_eq!(run(&mut eval, "(class? Comparable)"), "true");
    assert_eq!(
        uncaught(&mut eval, "(class?)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/class?"
    );
    assert_eq!(
        uncaught(&mut eval, "(class? String Long)"),
        "clojure.lang.ArityException | Wrong number of args (2) passed to: clojure.core/class?"
    );
}

// ---- cast ----

// c-cast-ok/nil-x/miss/nil-c/nonclass-c/iface/class/arity1/order.
#[test]
fn cast_queries() {
    let mut eval = boot();
    run(
        &mut eval,
        "(import 'java.lang.String 'java.lang.Long 'java.lang.Number 'java.lang.Class)",
    );
    assert_eq!(run(&mut eval, "(cast String \"a\")"), "\"a\"");
    assert_eq!(run(&mut eval, "(cast String nil)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(cast String 1)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to java.lang.String"
    );
    assert_eq!(
        uncaught(&mut eval, "(cast nil \"a\")"),
        "java.lang.NullPointerException | Cannot invoke \"java.lang.Class.cast(Object)\" because \"c\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(cast \"x\" \"a\")"),
        cce_bootstrap("java.lang.String", "java.lang.Class")
    );
    assert_eq!(run(&mut eval, "(cast Number 1)"), "1");
    assert_eq!(run(&mut eval, "(cast Class String)"), "java.lang.String");
    assert_eq!(
        uncaught(&mut eval, "(cast String)"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/cast"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [a (atom [])] [(cast (do (swap! a conj :c) String) (do (swap! a conj :x) \"a\")) @a])"
        ),
        "[\"a\" [:c :x]]"
    );
}

// ---- class value semantics ----

// c-pr-str/print-str/str-class/tostring/print-iface/str-iface/
// tostring-iface/with-out-str/eq-tt/eq-tf/meta/with-meta/seq-err/
// ifn?/fn?: classes print bare, `str`/`toString` debug-prefix,
// equality is by name, and classes take no meta/seq.
#[test]
fn class_value_semantics() {
    let mut eval = boot();
    run(
        &mut eval,
        "(import 'java.lang.String 'java.lang.Long 'java.lang.Comparable)",
    );
    assert_eq!(run(&mut eval, "(pr-str String)"), "\"java.lang.String\"");
    assert_eq!(run(&mut eval, "(print-str String)"), "\"java.lang.String\"");
    assert_eq!(run(&mut eval, "(str String)"), "\"class java.lang.String\"");
    assert_eq!(
        run(&mut eval, "(.toString ^Class String)"),
        "\"class java.lang.String\""
    );
    assert_eq!(
        run(&mut eval, "(pr-str Comparable)"),
        "\"java.lang.Comparable\""
    );
    assert_eq!(
        run(&mut eval, "(str Comparable)"),
        "\"interface java.lang.Comparable\""
    );
    assert_eq!(
        run(&mut eval, "(.toString ^Class Comparable)"),
        "\"interface java.lang.Comparable\""
    );
    assert_eq!(
        run(&mut eval, "(with-out-str (print String))"),
        "\"java.lang.String\""
    );
    assert_eq!(run(&mut eval, "(= String String)"), "true");
    assert_eq!(run(&mut eval, "(= String Long)"), "false");
    assert_eq!(run(&mut eval, "(meta String)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(with-meta String {:a 1})"),
        "java.lang.ClassCastException | class java.lang.Class cannot be cast to class clojure.lang.IObj (java.lang.Class is in module java.base of loader 'bootstrap'; clojure.lang.IObj is in unnamed module of loader 'app')"
    );
    assert_eq!(
        uncaught(&mut eval, "(seq String)"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.lang.Class"
    );
    assert_eq!(run(&mut eval, "(ifn? String)"), "false");
    assert_eq!(run(&mut eval, "(fn? String)"), "false");
    // The port's `compare`/`sort` cast through `Comparable`
    // (the value-level `Class`/`Class` mismatch lives in
    // `clj-value`'s unit tests).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (import 'java.util.Date) (compare String Date))"
        ),
        "java.lang.ClassCastException | class java.lang.Class cannot be cast to class java.lang.Comparable (java.lang.Class and java.lang.Comparable are in module java.base of loader 'bootstrap')"
    );
    // `print-dup` writes the `#=` name shape.
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (print-dup String pw) (.flush ^java.io.Writer pw) @acc)"
        ),
        "[\"#=java.lang.String\"]"
    );
    // Classes hash by name (deterministic stand-in for identity).
    assert_eq!(
        run(
            &mut eval,
            "(= (.. (class \"a\") (hashCode)) (.. \"java.lang.String\" (hashCode)))"
        ),
        "true"
    );
    // `*print-dup*` printing takes the same `#=` shape.
    assert_eq!(
        run(&mut eval, "(binding [*print-dup* true] (pr-str String))"),
        "\"#=java.lang.String\""
    );
    // `hash` is by name too (`=`-equal classes share buckets;
    // the literal is `hash_int` over the Java string hash —
    // deterministic, like `hash-code`'s spots).
    assert_eq!(
        run(&mut eval, "(= (hash String) (hash (class \"a\")))"),
        "true"
    );
    assert_eq!(run(&mut eval, "(hash String)"), "-1890889484");
}

// ---- bases/supers ----

// c-bases-nil/nonclass/shape/object/iface/arity0/2,
// c-supers-nil/nonclass/shape/object/iface/arity0: nil and empty
// ancestry answer nil, else a seq (bases) or set (supers) in
// lattice order; non-classes are the module-shape CCE.
#[test]
fn bases_supers_queries() {
    let mut eval = boot();
    run(
        &mut eval,
        "(import 'java.lang.String 'java.lang.Object 'java.lang.Comparable)",
    );
    assert_eq!(run(&mut eval, "(bases nil)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(bases \"a\")"),
        cce_bootstrap("java.lang.String", "java.lang.Class")
    );
    assert_eq!(run(&mut eval, "(supers nil)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(supers 1)"),
        cce_bootstrap("java.lang.Long", "java.lang.Class")
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [b (bases String)] [(seq? b) (count b) (map #(.getName ^Class %) b)])"
        ),
        "[true 6 (\"java.lang.Object\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.CharSequence\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\")]"
    );
    assert_eq!(
        run(&mut eval, "(let [s (supers String)] [(set? s) (count s)])"),
        "[true 6]"
    );
    assert_eq!(run(&mut eval, "(bases Object)"), "nil");
    assert_eq!(run(&mut eval, "(supers Object)"), "nil");
    assert_eq!(run(&mut eval, "(bases Comparable)"), "nil");
    assert_eq!(run(&mut eval, "(supers Comparable)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(bases)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/bases"
    );
    assert_eq!(
        uncaught(&mut eval, "(bases String Object)"),
        "clojure.lang.ArityException | Wrong number of args (2) passed to: clojure.core/bases"
    );
    assert_eq!(
        uncaught(&mut eval, "(supers)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/supers"
    );
}

// Descriptors fold at the `bases`/`supers` boundary like in class
// position (§1.3); struct descriptors do not.
#[test]
fn bases_supers_descriptors() {
    let mut eval = boot();
    assert_eq!(
        run(&mut eval, "(do (deftype QB [x]) (map str (bases QB)))"),
        "(\"class java.lang.Object\" \"interface clojure.lang.IType\")"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype QS [x]) (sort (map str (supers QS))))"
        ),
        "(\"class java.lang.Object\" \"interface clojure.lang.IType\")"
    );
    assert_eq!(
        uncaught(&mut eval, "(do (defstruct qbs :a) (bases qbs))"),
        cce_cross("clojure.lang.PersistentStructMap$Def", "java.lang.Class")
    );
}

#[test]
fn executor_ancestry_rows() {
    // Fence 3c: `(executor)` values report the classic delegated
    // service (ancestry probed from `newSingleThreadExecutor`).
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(let [c (class (executor))] (map #(.getName ^Class %) (bases c)))"
        ),
        "(\"java.util.concurrent.Executors$DelegatedExecutorService\")"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [c (class (executor))] (sort (map #(.getName ^Class %) (supers c))))"
        ),
        "(\"java.lang.Object\" \"java.util.concurrent.Executor\" \"java.util.concurrent.ExecutorService\" \"java.util.concurrent.Executors$DelegatedExecutorService\")"
    );
}

// c-rec-bases/supers/claimed, c-det-bases/claimed: record/deftype
// implicit interfaces and claimed-first order. The oracle claims
// the JDK `ISeq` in `c-det-claimed`; the port's interface position
// only resolves port interfaces (§1.8 — a JDK claim is the
// `Not an interface` miss pinned below), so the claimed-first
// order transcribes with a port interface.
#[test]
fn hostdef_bases() {
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(do (defrecord QXR [x]) (vec (map #(.getName ^Class %) (bases QXR))))"
        ),
        "[\"java.lang.Object\" \"clojure.lang.IRecord\" \"clojure.lang.IHashEq\" \"clojure.lang.IObj\" \"clojure.lang.ILookup\" \"clojure.lang.IKeywordLookup\" \"clojure.lang.IPersistentMap\" \"java.util.Map\" \"java.io.Serializable\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (defrecord QXS [x]) (vec (sort (map #(.getName ^Class %) (supers QXS)))))"
        ),
        "[\"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IHashEq\" \"clojure.lang.IKeywordLookup\" \"clojure.lang.ILookup\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentMap\" \"clojure.lang.IRecord\" \"clojure.lang.Seqable\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Map\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (defrecord QXW [x] java.io.Closeable (close [t] nil)) (vec (map #(.getName ^Class %) (bases QXW))))"
        ),
        "[\"java.lang.Object\" \"java.io.Closeable\" \"clojure.lang.IRecord\" \"clojure.lang.IHashEq\" \"clojure.lang.IObj\" \"clojure.lang.ILookup\" \"clojure.lang.IKeywordLookup\" \"clojure.lang.IPersistentMap\" \"java.util.Map\" \"java.io.Serializable\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype QXD [x]) (vec (map #(.getName ^Class %) (bases QXD))))"
        ),
        "[\"java.lang.Object\" \"clojure.lang.IType\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface QIfc (m [x])) (deftype QXY [x] QIfc (m [t x] x)) (vec (map #(.getName ^Class %) (bases QXY))))"
        ),
        "[\"java.lang.Object\" \"user.QIfc\" \"clojure.lang.IType\"]"
    );
    // A claimed JDK interface misses (the oracle's `c-det-claimed`
    // source shape, with the import the port needs to name it).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (import 'clojure.lang.ISeq) (deftype QXY2 [x] ISeq (first [t] 1) (more [t] nil) (next [t] nil) (seq [t] t)))"
        ),
        "java.lang.IllegalArgumentException | Not an interface: ISeq"
    );
    // Redefinition leniency: a claimed name redefined as a struct
    // resolves through the struct carve-out (the walk answers for
    // the live definition, like `import` does).
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface RI1564 (m [x])) (deftype RT1564 [x] RI1564 (m [t x] x)) (defstruct RI1564 :a) (contains? (supers (class (RT1564. 1))) (class RI1564)))"
        ),
        "true"
    );
}

// ---- lattice ----

// The 214 static lattice rows, verbatim from `lattice.out`
// (`[interface? ordered-bases-or-nil sorted-supers-or-nil]`
// per binary name — generated, do not hand-edit).
const LATTICE_STATIC: &[(&str, &str)] = &[
    (
        "clojure.core.Eduction",
        "[false [\"java.lang.Object\" \"java.lang.Iterable\" \"clojure.lang.IReduceInit\" \"clojure.lang.Sequential\" \"clojure.lang.IType\"] [\"clojure.lang.IReduceInit\" \"clojure.lang.IType\" \"clojure.lang.Sequential\" \"java.lang.Iterable\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.AFn",
        "[false [\"java.lang.Object\" \"clojure.lang.IFn\"] [\"clojure.lang.IFn\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.AFunction",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.IObj\" \"java.util.Comparator\" \"clojure.lang.Fn\" \"java.io.Serializable\"] [\"clojure.lang.AFn\" \"clojure.lang.Fn\" \"clojure.lang.IFn\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"java.io.Serializable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Comparator\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.AMapEntry",
        "[false [\"clojure.lang.APersistentVector\" \"clojure.lang.IMapEntry\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentVector\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IMapEntry\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentStack\" \"clojure.lang.IPersistentVector\" \"clojure.lang.Indexed\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.List\" \"java.util.Map$Entry\" \"java.util.RandomAccess\" \"java.util.SequencedCollection\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.APersistentMap",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.IPersistentMap\" \"java.util.Map\" \"java.lang.Iterable\" \"java.io.Serializable\" \"clojure.lang.MapEquivalence\" \"clojure.lang.IHashEq\"] [\"clojure.lang.AFn\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentMap\" \"clojure.lang.MapEquivalence\" \"clojure.lang.Seqable\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Map\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.APersistentMap$KeySeq",
        "[false [\"clojure.lang.ASeq\"] [\"clojure.lang.ASeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.APersistentMap$ValSeq",
        "[false [\"clojure.lang.ASeq\"] [\"clojure.lang.ASeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.APersistentSet",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.IPersistentSet\" \"java.util.Collection\" \"java.util.Set\" \"java.io.Serializable\" \"clojure.lang.IHashEq\"] [\"clojure.lang.AFn\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentSet\" \"clojure.lang.Seqable\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.Set\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.APersistentVector",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.IPersistentVector\" \"java.lang.Iterable\" \"java.util.List\" \"java.util.RandomAccess\" \"java.lang.Comparable\" \"java.io.Serializable\" \"clojure.lang.IHashEq\"] [\"clojure.lang.AFn\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentStack\" \"clojure.lang.IPersistentVector\" \"clojure.lang.Indexed\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.List\" \"java.util.RandomAccess\" \"java.util.SequencedCollection\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.APersistentVector$RSeq",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.Counted\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.APersistentVector$Seq",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.IReduce\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.APersistentVector$SubVector",
        "[false [\"clojure.lang.APersistentVector\" \"clojure.lang.IObj\" \"clojure.lang.IKVReduce\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentVector\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.IKVReduce\" \"clojure.lang.ILookup\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentStack\" \"clojure.lang.IPersistentVector\" \"clojure.lang.Indexed\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.List\" \"java.util.RandomAccess\" \"java.util.SequencedCollection\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.ARef",
        "[false [\"clojure.lang.AReference\" \"clojure.lang.IRef\"] [\"clojure.lang.AReference\" \"clojure.lang.IDeref\" \"clojure.lang.IMeta\" \"clojure.lang.IRef\" \"clojure.lang.IReference\" \"java.lang.Object\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "clojure.lang.AReference",
        "[false [\"java.lang.Object\" \"clojure.lang.IReference\"] [\"clojure.lang.IMeta\" \"clojure.lang.IReference\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.ASeq",
        "[false [\"clojure.lang.Obj\" \"clojure.lang.ISeq\" \"clojure.lang.Sequential\" \"java.util.List\" \"java.io.Serializable\" \"clojure.lang.IHashEq\"] [\"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.ATransientMap",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.ITransientMap\" \"clojure.lang.ITransientAssociative2\"] [\"clojure.lang.AFn\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientAssociative\" \"clojure.lang.ITransientAssociative2\" \"clojure.lang.ITransientCollection\" \"clojure.lang.ITransientMap\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.ATransientSet",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.ITransientSet\"] [\"clojure.lang.AFn\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientCollection\" \"clojure.lang.ITransientSet\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.Agent",
        "[false [\"clojure.lang.ARef\"] [\"clojure.lang.ARef\" \"clojure.lang.AReference\" \"clojure.lang.IDeref\" \"clojure.lang.IMeta\" \"clojure.lang.IRef\" \"clojure.lang.IReference\" \"java.lang.Object\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "clojure.lang.ArityException",
        "[false [\"java.lang.IllegalArgumentException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "clojure.lang.ArrayChunk",
        "[false [\"java.lang.Object\" \"clojure.lang.IChunk\" \"java.io.Serializable\"] [\"clojure.lang.Counted\" \"clojure.lang.IChunk\" \"clojure.lang.Indexed\" \"java.io.Serializable\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.ArraySeq",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.IReduce\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.Associative",
        "[true [\"clojure.lang.IPersistentCollection\" \"clojure.lang.ILookup\"] [\"clojure.lang.ILookup\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.Seqable\"]]",
    ),
    (
        "clojure.lang.Atom",
        "[false [\"clojure.lang.ARef\" \"clojure.lang.IAtom2\"] [\"clojure.lang.ARef\" \"clojure.lang.AReference\" \"clojure.lang.IAtom\" \"clojure.lang.IAtom2\" \"clojure.lang.IDeref\" \"clojure.lang.IMeta\" \"clojure.lang.IRef\" \"clojure.lang.IReference\" \"java.lang.Object\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "clojure.lang.BigInt",
        "[false [\"java.lang.Number\" \"clojure.lang.IHashEq\"] [\"clojure.lang.IHashEq\" \"java.io.Serializable\" \"java.lang.Number\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.ChunkBuffer",
        "[false [\"java.lang.Object\" \"clojure.lang.Counted\"] [\"clojure.lang.Counted\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.ChunkedCons",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IChunkedSeq\"] [\"clojure.lang.ASeq\" \"clojure.lang.IChunkedSeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.Compiler$CompilerException",
        "[false [\"java.lang.RuntimeException\" \"clojure.lang.IExceptionInfo\"] [\"clojure.lang.IExceptionInfo\" \"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "clojure.lang.Cons",
        "[false [\"clojure.lang.ASeq\" \"java.io.Serializable\"] [\"clojure.lang.ASeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    ("clojure.lang.Counted", "[true nil nil]"),
    (
        "clojure.lang.Cycle",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IReduce\" \"clojure.lang.IPending\"] [\"clojure.lang.ASeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPending\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.Delay",
        "[false [\"java.lang.Object\" \"clojure.lang.IDeref\" \"clojure.lang.IPending\"] [\"clojure.lang.IDeref\" \"clojure.lang.IPending\" \"java.lang.Object\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "clojure.lang.ExceptionInfo",
        "[false [\"java.lang.RuntimeException\" \"clojure.lang.IExceptionInfo\"] [\"clojure.lang.IExceptionInfo\" \"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    ("clojure.lang.Fn", "[true nil nil]"),
    ("clojure.lang.IAtom", "[true nil nil]"),
    (
        "clojure.lang.IAtom2",
        "[true [\"clojure.lang.IAtom\"] [\"clojure.lang.IAtom\"]]",
    ),
    ("clojure.lang.IBlockingDeref", "[true nil nil]"),
    (
        "clojure.lang.IChunk",
        "[true [\"clojure.lang.Indexed\"] [\"clojure.lang.Counted\" \"clojure.lang.Indexed\"]]",
    ),
    (
        "clojure.lang.IChunkedSeq",
        "[true [\"clojure.lang.ISeq\" \"clojure.lang.Sequential\"] [\"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\"]]",
    ),
    (
        "clojure.lang.IDeref",
        "[true [\"java.util.function.Supplier\" \"java.util.function.BooleanSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.DoubleSupplier\"] [\"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    ("clojure.lang.IDrop", "[true nil nil]"),
    ("clojure.lang.IEditableCollection", "[true nil nil]"),
    ("clojure.lang.IExceptionInfo", "[true nil nil]"),
    (
        "clojure.lang.IFn",
        "[true [\"java.util.concurrent.Callable\" \"java.lang.Runnable\"] [\"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    ("clojure.lang.IHashEq", "[true nil nil]"),
    ("clojure.lang.IKVReduce", "[true nil nil]"),
    ("clojure.lang.IKeywordLookup", "[true nil nil]"),
    ("clojure.lang.ILookup", "[true nil nil]"),
    (
        "clojure.lang.IMapEntry",
        "[true [\"java.util.Map$Entry\"] [\"java.util.Map$Entry\"]]",
    ),
    ("clojure.lang.IMapIterable", "[true nil nil]"),
    ("clojure.lang.IMeta", "[true nil nil]"),
    (
        "clojure.lang.IObj",
        "[true [\"clojure.lang.IMeta\"] [\"clojure.lang.IMeta\"]]",
    ),
    ("clojure.lang.IPending", "[true nil nil]"),
    (
        "clojure.lang.IPersistentCollection",
        "[true [\"clojure.lang.Seqable\"] [\"clojure.lang.Seqable\"]]",
    ),
    (
        "clojure.lang.IPersistentList",
        "[true [\"clojure.lang.Sequential\" \"clojure.lang.IPersistentStack\"] [\"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentStack\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\"]]",
    ),
    (
        "clojure.lang.IPersistentMap",
        "[true [\"java.lang.Iterable\" \"clojure.lang.Associative\" \"clojure.lang.Counted\"] [\"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.ILookup\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.Seqable\" \"java.lang.Iterable\"]]",
    ),
    (
        "clojure.lang.IPersistentSet",
        "[true [\"clojure.lang.IPersistentCollection\" \"clojure.lang.Counted\" \"clojure.lang.ILookup\"] [\"clojure.lang.Counted\" \"clojure.lang.ILookup\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.Seqable\"]]",
    ),
    (
        "clojure.lang.IPersistentStack",
        "[true [\"clojure.lang.IPersistentCollection\"] [\"clojure.lang.IPersistentCollection\" \"clojure.lang.Seqable\"]]",
    ),
    (
        "clojure.lang.IPersistentVector",
        "[true [\"clojure.lang.Associative\" \"clojure.lang.Sequential\" \"clojure.lang.IPersistentStack\" \"clojure.lang.Reversible\" \"clojure.lang.Indexed\"] [\"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.ILookup\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentStack\" \"clojure.lang.Indexed\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\"]]",
    ),
    ("clojure.lang.IRecord", "[true nil nil]"),
    (
        "clojure.lang.IReduce",
        "[true [\"clojure.lang.IReduceInit\"] [\"clojure.lang.IReduceInit\"]]",
    ),
    ("clojure.lang.IReduceInit", "[true nil nil]"),
    (
        "clojure.lang.IRef",
        "[true [\"clojure.lang.IDeref\"] [\"clojure.lang.IDeref\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "clojure.lang.IReference",
        "[true [\"clojure.lang.IMeta\"] [\"clojure.lang.IMeta\"]]",
    ),
    (
        "clojure.lang.ISeq",
        "[true [\"clojure.lang.IPersistentCollection\"] [\"clojure.lang.IPersistentCollection\" \"clojure.lang.Seqable\"]]",
    ),
    (
        "clojure.lang.ITransientAssociative",
        "[true [\"clojure.lang.ITransientCollection\" \"clojure.lang.ILookup\"] [\"clojure.lang.ILookup\" \"clojure.lang.ITransientCollection\"]]",
    ),
    ("clojure.lang.ITransientAssociative2", "[true nil nil]"),
    ("clojure.lang.ITransientCollection", "[true nil nil]"),
    (
        "clojure.lang.ITransientMap",
        "[true [\"clojure.lang.ITransientAssociative\" \"clojure.lang.Counted\"] [\"clojure.lang.Counted\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientAssociative\" \"clojure.lang.ITransientCollection\"]]",
    ),
    (
        "clojure.lang.ITransientSet",
        "[true [\"clojure.lang.ITransientCollection\" \"clojure.lang.Counted\" \"clojure.lang.ILookup\"] [\"clojure.lang.Counted\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientCollection\"]]",
    ),
    (
        "clojure.lang.ITransientVector",
        "[true [\"clojure.lang.ITransientAssociative\" \"clojure.lang.Indexed\"] [\"clojure.lang.Counted\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientAssociative\" \"clojure.lang.ITransientCollection\" \"clojure.lang.Indexed\"]]",
    ),
    ("clojure.lang.IType", "[true nil nil]"),
    (
        "clojure.lang.Indexed",
        "[true [\"clojure.lang.Counted\"] [\"clojure.lang.Counted\"]]",
    ),
    (
        "clojure.lang.IndexedSeq",
        "[true [\"clojure.lang.ISeq\" \"clojure.lang.Sequential\" \"clojure.lang.Counted\"] [\"clojure.lang.Counted\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\"]]",
    ),
    (
        "clojure.lang.Iterate",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IReduce\" \"clojure.lang.IPending\"] [\"clojure.lang.ASeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPending\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.Keyword",
        "[false [\"java.lang.Object\" \"clojure.lang.IFn\" \"java.lang.Comparable\" \"clojure.lang.Named\" \"java.io.Serializable\" \"clojure.lang.IHashEq\"] [\"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.Named\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.LazySeq",
        "[false [\"clojure.lang.Obj\" \"clojure.lang.ISeq\" \"clojure.lang.Sequential\" \"java.util.List\" \"clojure.lang.IPending\" \"clojure.lang.IHashEq\"] [\"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPending\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.LineNumberingPushbackReader",
        "[false [\"java.io.PushbackReader\"] [\"java.io.Closeable\" \"java.io.FilterReader\" \"java.io.PushbackReader\" \"java.io.Reader\" \"java.lang.AutoCloseable\" \"java.lang.Object\" \"java.lang.Readable\"]]",
    ),
    (
        "clojure.lang.LispReader$ReaderException",
        "[false [\"java.lang.RuntimeException\" \"clojure.lang.IExceptionInfo\"] [\"clojure.lang.IExceptionInfo\" \"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "clojure.lang.LongRange",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IChunkedSeq\" \"clojure.lang.IReduce\" \"clojure.lang.IDrop\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IChunkedSeq\" \"clojure.lang.IDrop\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.MapEntry",
        "[false [\"clojure.lang.AMapEntry\"] [\"clojure.lang.AFn\" \"clojure.lang.AMapEntry\" \"clojure.lang.APersistentVector\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IMapEntry\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentStack\" \"clojure.lang.IPersistentVector\" \"clojure.lang.Indexed\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.List\" \"java.util.Map$Entry\" \"java.util.RandomAccess\" \"java.util.SequencedCollection\" \"java.util.concurrent.Callable\"]]",
    ),
    ("clojure.lang.MapEquivalence", "[true nil nil]"),
    (
        "clojure.lang.MultiFn",
        "[false [\"clojure.lang.AFn\"] [\"clojure.lang.AFn\" \"clojure.lang.IFn\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    ("clojure.lang.Named", "[true nil nil]"),
    (
        "clojure.lang.Namespace",
        "[false [\"clojure.lang.AReference\" \"java.io.Serializable\"] [\"clojure.lang.AReference\" \"clojure.lang.IMeta\" \"clojure.lang.IReference\" \"java.io.Serializable\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.Obj",
        "[false [\"java.lang.Object\" \"clojure.lang.IObj\" \"java.io.Serializable\"] [\"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"java.io.Serializable\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.PersistentArrayMap",
        "[false [\"clojure.lang.APersistentMap\" \"clojure.lang.IObj\" \"clojure.lang.IEditableCollection\" \"clojure.lang.IMapIterable\" \"clojure.lang.IKVReduce\" \"clojure.lang.IDrop\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentMap\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IDrop\" \"clojure.lang.IEditableCollection\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.IKVReduce\" \"clojure.lang.ILookup\" \"clojure.lang.IMapIterable\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentMap\" \"clojure.lang.MapEquivalence\" \"clojure.lang.Seqable\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Map\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentArrayMap$Seq",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IReduce\" \"clojure.lang.IDrop\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IDrop\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.PersistentArrayMap$TransientArrayMap",
        "[false [\"clojure.lang.ATransientMap\"] [\"clojure.lang.AFn\" \"clojure.lang.ATransientMap\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientAssociative\" \"clojure.lang.ITransientAssociative2\" \"clojure.lang.ITransientCollection\" \"clojure.lang.ITransientMap\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentHashMap",
        "[false [\"clojure.lang.APersistentMap\" \"clojure.lang.IEditableCollection\" \"clojure.lang.IObj\" \"clojure.lang.IMapIterable\" \"clojure.lang.IKVReduce\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentMap\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IEditableCollection\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.IKVReduce\" \"clojure.lang.ILookup\" \"clojure.lang.IMapIterable\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentMap\" \"clojure.lang.MapEquivalence\" \"clojure.lang.Seqable\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Map\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentHashMap$ArrayNode$Seq",
        "[false [\"clojure.lang.ASeq\"] [\"clojure.lang.ASeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.PersistentHashMap$TransientHashMap",
        "[false [\"clojure.lang.ATransientMap\"] [\"clojure.lang.AFn\" \"clojure.lang.ATransientMap\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientAssociative\" \"clojure.lang.ITransientAssociative2\" \"clojure.lang.ITransientCollection\" \"clojure.lang.ITransientMap\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentHashSet",
        "[false [\"clojure.lang.APersistentSet\" \"clojure.lang.IObj\" \"clojure.lang.IEditableCollection\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentSet\" \"clojure.lang.Counted\" \"clojure.lang.IEditableCollection\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentSet\" \"clojure.lang.Seqable\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.Set\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentHashSet$TransientHashSet",
        "[false [\"clojure.lang.ATransientSet\"] [\"clojure.lang.AFn\" \"clojure.lang.ATransientSet\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientCollection\" \"clojure.lang.ITransientSet\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentList",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IPersistentList\" \"clojure.lang.IReduce\" \"java.util.List\" \"clojure.lang.Counted\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentList\" \"clojure.lang.IPersistentStack\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.PersistentList$EmptyList",
        "[false [\"clojure.lang.Obj\" \"clojure.lang.IPersistentList\" \"java.util.List\" \"clojure.lang.ISeq\" \"clojure.lang.Counted\" \"clojure.lang.IHashEq\"] [\"clojure.lang.Counted\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentList\" \"clojure.lang.IPersistentStack\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.PersistentStructMap",
        "[false [\"clojure.lang.APersistentMap\" \"clojure.lang.IObj\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentMap\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentMap\" \"clojure.lang.MapEquivalence\" \"clojure.lang.Seqable\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Map\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentStructMap$1",
        "[false [\"clojure.lang.AFn\"] [\"clojure.lang.AFn\" \"clojure.lang.IFn\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentStructMap$Def",
        "[false [\"java.lang.Object\" \"java.io.Serializable\"] [\"java.io.Serializable\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.PersistentTreeMap",
        "[false [\"clojure.lang.APersistentMap\" \"clojure.lang.IObj\" \"clojure.lang.Reversible\" \"clojure.lang.Sorted\" \"clojure.lang.IKVReduce\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentMap\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.IKVReduce\" \"clojure.lang.ILookup\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentMap\" \"clojure.lang.MapEquivalence\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sorted\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Map\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentTreeMap$Seq",
        "[false [\"clojure.lang.ASeq\"] [\"clojure.lang.ASeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.PersistentTreeSet",
        "[false [\"clojure.lang.APersistentSet\" \"clojure.lang.IObj\" \"clojure.lang.Reversible\" \"clojure.lang.Sorted\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentSet\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.ILookup\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentSet\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sorted\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.Set\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentVector",
        "[false [\"clojure.lang.APersistentVector\" \"clojure.lang.IObj\" \"clojure.lang.IEditableCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IKVReduce\" \"clojure.lang.IDrop\"] [\"clojure.lang.AFn\" \"clojure.lang.APersistentVector\" \"clojure.lang.Associative\" \"clojure.lang.Counted\" \"clojure.lang.IDrop\" \"clojure.lang.IEditableCollection\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.IKVReduce\" \"clojure.lang.ILookup\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IPersistentStack\" \"clojure.lang.IPersistentVector\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.Indexed\" \"clojure.lang.Reversible\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Collection\" \"java.util.List\" \"java.util.RandomAccess\" \"java.util.SequencedCollection\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.PersistentVector$ChunkedSeq",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IChunkedSeq\" \"clojure.lang.Counted\" \"clojure.lang.IReduce\" \"clojure.lang.IDrop\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IChunkedSeq\" \"clojure.lang.IDrop\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.PersistentVector$TransientVector",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.ITransientVector\" \"clojure.lang.ITransientAssociative2\" \"clojure.lang.Counted\"] [\"clojure.lang.AFn\" \"clojure.lang.Counted\" \"clojure.lang.IFn\" \"clojure.lang.ILookup\" \"clojure.lang.ITransientAssociative\" \"clojure.lang.ITransientAssociative2\" \"clojure.lang.ITransientCollection\" \"clojure.lang.ITransientVector\" \"clojure.lang.Indexed\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.Range",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IChunkedSeq\" \"clojure.lang.IReduce\"] [\"clojure.lang.ASeq\" \"clojure.lang.IChunkedSeq\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.Ratio",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\"] [\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Number\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.ReaderConditional",
        "[false [\"java.lang.Object\" \"clojure.lang.ILookup\"] [\"clojure.lang.ILookup\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.Reduced",
        "[false [\"java.lang.Object\" \"clojure.lang.IDeref\"] [\"clojure.lang.IDeref\" \"java.lang.Object\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "clojure.lang.Repeat",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IReduce\" \"clojure.lang.IDrop\"] [\"clojure.lang.ASeq\" \"clojure.lang.IDrop\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduce\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.RestFn",
        "[false [\"clojure.lang.AFunction\"] [\"clojure.lang.AFn\" \"clojure.lang.AFunction\" \"clojure.lang.Fn\" \"clojure.lang.IFn\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"java.io.Serializable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Comparator\" \"java.util.concurrent.Callable\"]]",
    ),
    ("clojure.lang.Reversible", "[true nil nil]"),
    ("clojure.lang.Seqable", "[true nil nil]"),
    ("clojure.lang.Sequential", "[true nil nil]"),
    ("clojure.lang.Settable", "[true nil nil]"),
    ("clojure.lang.Sorted", "[true nil nil]"),
    (
        "clojure.lang.StringSeq",
        "[false [\"clojure.lang.ASeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.IDrop\" \"clojure.lang.IReduceInit\"] [\"clojure.lang.ASeq\" \"clojure.lang.Counted\" \"clojure.lang.IDrop\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPersistentCollection\" \"clojure.lang.IReduceInit\" \"clojure.lang.ISeq\" \"clojure.lang.IndexedSeq\" \"clojure.lang.Obj\" \"clojure.lang.Seqable\" \"clojure.lang.Sequential\" \"java.io.Serializable\" \"java.lang.Iterable\" \"java.lang.Object\" \"java.util.Collection\" \"java.util.List\" \"java.util.SequencedCollection\"]]",
    ),
    (
        "clojure.lang.Symbol",
        "[false [\"clojure.lang.AFn\" \"clojure.lang.IObj\" \"java.lang.Comparable\" \"clojure.lang.Named\" \"java.io.Serializable\" \"clojure.lang.IHashEq\"] [\"clojure.lang.AFn\" \"clojure.lang.IFn\" \"clojure.lang.IHashEq\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.Named\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.TaggedLiteral",
        "[false [\"java.lang.Object\" \"clojure.lang.ILookup\"] [\"clojure.lang.ILookup\" \"java.lang.Object\"]]",
    ),
    (
        "clojure.lang.Var",
        "[false [\"clojure.lang.ARef\" \"clojure.lang.IFn\" \"clojure.lang.IRef\" \"clojure.lang.Settable\" \"java.io.Serializable\"] [\"clojure.lang.ARef\" \"clojure.lang.AReference\" \"clojure.lang.IDeref\" \"clojure.lang.IFn\" \"clojure.lang.IMeta\" \"clojure.lang.IRef\" \"clojure.lang.IReference\" \"clojure.lang.Settable\" \"java.io.Serializable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "clojure.lang.Var$Unbound",
        "[false [\"clojure.lang.AFn\"] [\"clojure.lang.AFn\" \"clojure.lang.IFn\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\"]]",
    ),
    (
        "clojure.lang.Volatile",
        "[false [\"java.lang.Object\" \"clojure.lang.IDeref\"] [\"clojure.lang.IDeref\" \"java.lang.Object\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]",
    ),
    (
        "java.io.Closeable",
        "[true [\"java.lang.AutoCloseable\"] [\"java.lang.AutoCloseable\"]]",
    ),
    (
        "java.io.FileNotFoundException",
        "[false [\"java.io.IOException\"] [\"java.io.IOException\" \"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.io.FilterReader",
        "[false [\"java.io.Reader\"] [\"java.io.Closeable\" \"java.io.Reader\" \"java.lang.AutoCloseable\" \"java.lang.Object\" \"java.lang.Readable\"]]",
    ),
    ("java.io.Flushable", "[true nil nil]"),
    (
        "java.io.IOException",
        "[false [\"java.lang.Exception\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.io.OutputStreamWriter",
        "[false [\"java.io.Writer\"] [\"java.io.Closeable\" \"java.io.Flushable\" \"java.io.Writer\" \"java.lang.Appendable\" \"java.lang.AutoCloseable\" \"java.lang.Object\"]]",
    ),
    (
        "java.io.PrintWriter",
        "[false [\"java.io.Writer\"] [\"java.io.Closeable\" \"java.io.Flushable\" \"java.io.Writer\" \"java.lang.Appendable\" \"java.lang.AutoCloseable\" \"java.lang.Object\"]]",
    ),
    (
        "java.io.PushbackReader",
        "[false [\"java.io.FilterReader\"] [\"java.io.Closeable\" \"java.io.FilterReader\" \"java.io.Reader\" \"java.lang.AutoCloseable\" \"java.lang.Object\" \"java.lang.Readable\"]]",
    ),
    (
        "java.io.Reader",
        "[false [\"java.lang.Object\" \"java.lang.Readable\" \"java.io.Closeable\"] [\"java.io.Closeable\" \"java.lang.AutoCloseable\" \"java.lang.Object\" \"java.lang.Readable\"]]",
    ),
    ("java.io.Serializable", "[true nil nil]"),
    (
        "java.io.StringWriter",
        "[false [\"java.io.Writer\"] [\"java.io.Closeable\" \"java.io.Flushable\" \"java.io.Writer\" \"java.lang.Appendable\" \"java.lang.AutoCloseable\" \"java.lang.Object\"]]",
    ),
    (
        "java.io.Writer",
        "[false [\"java.lang.Object\" \"java.lang.Appendable\" \"java.io.Closeable\" \"java.io.Flushable\"] [\"java.io.Closeable\" \"java.io.Flushable\" \"java.lang.Appendable\" \"java.lang.AutoCloseable\" \"java.lang.Object\"]]",
    ),
    ("java.lang.Appendable", "[true nil nil]"),
    (
        "java.lang.ArithmeticException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.ArrayIndexOutOfBoundsException",
        "[false [\"java.lang.IndexOutOfBoundsException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IndexOutOfBoundsException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.AssertionError",
        "[false [\"java.lang.Error\"] [\"java.io.Serializable\" \"java.lang.Error\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    ("java.lang.AutoCloseable", "[true nil nil]"),
    (
        "java.lang.Boolean",
        "[false [\"java.lang.Object\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.constant.Constable\"] [\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Object\" \"java.lang.constant.Constable\"]]",
    ),
    ("java.lang.CharSequence", "[true nil nil]"),
    (
        "java.lang.Character",
        "[false [\"java.lang.Object\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.constant.Constable\"] [\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Object\" \"java.lang.constant.Constable\"]]",
    ),
    (
        "java.lang.Class",
        "[false [\"java.lang.Object\" \"java.io.Serializable\" \"java.lang.reflect.GenericDeclaration\" \"java.lang.reflect.Type\" \"java.lang.reflect.AnnotatedElement\" \"java.lang.invoke.TypeDescriptor$OfField\" \"java.lang.constant.Constable\"] [\"java.io.Serializable\" \"java.lang.Object\" \"java.lang.constant.Constable\" \"java.lang.invoke.TypeDescriptor\" \"java.lang.invoke.TypeDescriptor$OfField\" \"java.lang.reflect.AnnotatedElement\" \"java.lang.reflect.GenericDeclaration\" \"java.lang.reflect.Type\"]]",
    ),
    (
        "java.lang.ClassCastException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.ClassNotFoundException",
        "[false [\"java.lang.ReflectiveOperationException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.ReflectiveOperationException\" \"java.lang.Throwable\"]]",
    ),
    ("java.lang.Cloneable", "[true nil nil]"),
    ("java.lang.Comparable", "[true nil nil]"),
    (
        "java.lang.Double",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"] [\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Number\" \"java.lang.Object\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"]]",
    ),
    (
        "java.lang.Error",
        "[false [\"java.lang.Throwable\"] [\"java.io.Serializable\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.Exception",
        "[false [\"java.lang.Throwable\"] [\"java.io.Serializable\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.IllegalAccessError",
        "[false [\"java.lang.IncompatibleClassChangeError\"] [\"java.io.Serializable\" \"java.lang.Error\" \"java.lang.IncompatibleClassChangeError\" \"java.lang.LinkageError\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.IllegalArgumentException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.IllegalStateException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.IncompatibleClassChangeError",
        "[false [\"java.lang.LinkageError\"] [\"java.io.Serializable\" \"java.lang.Error\" \"java.lang.LinkageError\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.IndexOutOfBoundsException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    ("java.lang.Iterable", "[true nil nil]"),
    (
        "java.lang.LinkageError",
        "[false [\"java.lang.Error\"] [\"java.io.Serializable\" \"java.lang.Error\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.Long",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"] [\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Number\" \"java.lang.Object\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"]]",
    ),
    (
        "java.lang.NegativeArraySizeException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.NullPointerException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.Number",
        "[false [\"java.lang.Object\" \"java.io.Serializable\"] [\"java.io.Serializable\" \"java.lang.Object\"]]",
    ),
    (
        "java.lang.NumberFormatException",
        "[false [\"java.lang.IllegalArgumentException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    ("java.lang.Object", "[false nil nil]"),
    ("java.lang.Readable", "[true nil nil]"),
    (
        "java.lang.ReflectiveOperationException",
        "[false [\"java.lang.Exception\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    ("java.lang.Runnable", "[true nil nil]"),
    (
        "java.lang.RuntimeException",
        "[false [\"java.lang.Exception\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.String",
        "[false [\"java.lang.Object\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.CharSequence\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"] [\"java.io.Serializable\" \"java.lang.CharSequence\" \"java.lang.Comparable\" \"java.lang.Object\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"]]",
    ),
    (
        "java.lang.StringIndexOutOfBoundsException",
        "[false [\"java.lang.IndexOutOfBoundsException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IndexOutOfBoundsException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.lang.Throwable",
        "[false [\"java.lang.Object\" \"java.io.Serializable\"] [\"java.io.Serializable\" \"java.lang.Object\"]]",
    ),
    (
        "java.lang.UnsupportedOperationException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    ("java.lang.constant.Constable", "[true nil nil]"),
    ("java.lang.constant.ConstantDesc", "[true nil nil]"),
    ("java.lang.invoke.TypeDescriptor", "[true nil nil]"),
    (
        "java.lang.invoke.TypeDescriptor$OfField",
        "[true [\"java.lang.invoke.TypeDescriptor\"] [\"java.lang.invoke.TypeDescriptor\"]]",
    ),
    ("java.lang.reflect.AnnotatedElement", "[true nil nil]"),
    (
        "java.lang.reflect.GenericDeclaration",
        "[true [\"java.lang.reflect.AnnotatedElement\"] [\"java.lang.reflect.AnnotatedElement\"]]",
    ),
    ("java.lang.reflect.Type", "[true nil nil]"),
    (
        "java.math.BigDecimal",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\"] [\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Number\" \"java.lang.Object\"]]",
    ),
    (
        "java.math.BigInteger",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\"] [\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.Number\" \"java.lang.Object\"]]",
    ),
    (
        "java.util.Collection",
        "[true [\"java.lang.Iterable\"] [\"java.lang.Iterable\"]]",
    ),
    ("java.util.Comparator", "[true nil nil]"),
    (
        "java.util.Date",
        "[false [\"java.lang.Object\" \"java.io.Serializable\" \"java.lang.Cloneable\" \"java.lang.Comparable\"] [\"java.io.Serializable\" \"java.lang.Cloneable\" \"java.lang.Comparable\" \"java.lang.Object\"]]",
    ),
    (
        "java.util.DuplicateFormatFlagsException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.FormatFlagsConversionMismatchException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.IllegalFormatArgumentIndexException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.IllegalFormatCodePointException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.IllegalFormatConversionException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.IllegalFormatException",
        "[false [\"java.lang.IllegalArgumentException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.util.IllegalFormatFlagsException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.IllegalFormatPrecisionException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.IllegalFormatWidthException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.List",
        "[true [\"java.util.SequencedCollection\"] [\"java.lang.Iterable\" \"java.util.Collection\" \"java.util.SequencedCollection\"]]",
    ),
    ("java.util.Map", "[true nil nil]"),
    ("java.util.Map$Entry", "[true nil nil]"),
    (
        "java.util.MissingFormatArgumentException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    (
        "java.util.MissingFormatWidthException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    ("java.util.RandomAccess", "[true nil nil]"),
    (
        "java.util.SequencedCollection",
        "[true [\"java.util.Collection\"] [\"java.lang.Iterable\" \"java.util.Collection\"]]",
    ),
    (
        "java.util.Set",
        "[true [\"java.util.Collection\"] [\"java.lang.Iterable\" \"java.util.Collection\"]]",
    ),
    (
        "java.util.UnknownFormatConversionException",
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]",
    ),
    ("java.util.concurrent.Callable", "[true nil nil]"),
    (
        "java.util.concurrent.CancellationException",
        "[false [\"java.lang.IllegalStateException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalStateException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    (
        "java.util.concurrent.ExecutionException",
        "[false [\"java.lang.Exception\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.Throwable\"]]",
    ),
    ("java.util.concurrent.Future", "[true nil nil]"),
    (
        "java.util.concurrent.RejectedExecutionException",
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
    ("java.util.function.BooleanSupplier", "[true nil nil]"),
    ("java.util.function.DoubleSupplier", "[true nil nil]"),
    ("java.util.function.IntSupplier", "[true nil nil]"),
    ("java.util.function.LongSupplier", "[true nil nil]"),
    ("java.util.function.Supplier", "[true nil nil]"),
    ("java.util.regex.MatchResult", "[true nil nil]"),
    (
        "java.util.regex.Matcher",
        "[false [\"java.lang.Object\" \"java.util.regex.MatchResult\"] [\"java.lang.Object\" \"java.util.regex.MatchResult\"]]",
    ),
    (
        "java.util.regex.Pattern",
        "[false [\"java.lang.Object\" \"java.io.Serializable\"] [\"java.io.Serializable\" \"java.lang.Object\"]]",
    ),
    (
        "java.util.regex.PatternSyntaxException",
        "[false [\"java.lang.IllegalArgumentException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]",
    ),
];

// All 214 static rows verbatim from `lattice.out`: each binary name
// resolves through `__import*` (no simple-name collisions across
// the set, so one namespace suffices) and answers
// `[isInterface ordered-bases sorted-supers]`, exactly like the
// probe's `lat`.
#[test]
fn lattice_static_rows() {
    let mut eval = boot();
    assert_eq!(LATTICE_STATIC.len(), 214);
    for (fqn, want) in LATTICE_STATIC {
        let src = format!(
            "(let [c (clojure.core/__import* \"{fqn}\")] [(.isInterface c) (when-let [b (seq (bases c))] (vec (map #(.getName ^Class %) b))) (when-let [s (seq (supers c))] (vec (sort (map #(.getName ^Class %) s))))])"
        );
        assert_eq!(run(&mut eval, &src), *want, "{fqn}");
    }
}

// The 72 #74 rows (65 defaults + 7 closure), transcribed from JDK 21
// class declarations — the same source the 214 oracle rows agree
// with where they overlap. Unlike `LATTICE_STATIC` this mirror is
// not oracle-verbatim (no probe names these classes); it guards the
// transcription + wiring against drift. `supers` is derived by the
// already-pinned closure walk, so the loop pins `[isInterface
// ordered-bases]`; the spot checks below pin `supers` over each new
// closure chain, plus the unmap-then-import host-type path.
const LATTICE_DEFAULTS: &[(&str, &str)] = &[
    ("clojure.asm.Opcodes", "[true nil]"),
    (
        "clojure.lang.Compiler",
        "[false [\"java.lang.Object\" \"clojure.asm.Opcodes\"]]",
    ),
    (
        "java.lang.AbstractMethodError",
        "[false [\"java.lang.IncompatibleClassChangeError\"]]",
    ),
    (
        "java.lang.AbstractStringBuilder",
        "[false [\"java.lang.Object\" \"java.lang.Appendable\" \"java.lang.CharSequence\"]]",
    ),
    (
        "java.lang.ArrayStoreException",
        "[false [\"java.lang.RuntimeException\"]]",
    ),
    (
        "java.lang.BootstrapMethodError",
        "[false [\"java.lang.LinkageError\"]]",
    ),
    (
        "java.lang.Byte",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\" \"java.lang.constant.Constable\"]]",
    ),
    (
        "java.lang.ClassCircularityError",
        "[false [\"java.lang.LinkageError\"]]",
    ),
    (
        "java.lang.ClassFormatError",
        "[false [\"java.lang.LinkageError\"]]",
    ),
    ("java.lang.ClassLoader", "[false [\"java.lang.Object\"]]"),
    ("java.lang.ClassValue", "[false [\"java.lang.Object\"]]"),
    (
        "java.lang.CloneNotSupportedException",
        "[false [\"java.lang.Exception\"]]",
    ),
    (
        "java.lang.Deprecated",
        "[true [\"java.lang.annotation.Annotation\"]]",
    ),
    (
        "java.lang.Enum",
        "[false [\"java.lang.Object\" \"java.lang.constant.Constable\" \"java.lang.Comparable\" \"java.io.Serializable\"]]",
    ),
    (
        "java.lang.EnumConstantNotPresentException",
        "[false [\"java.lang.RuntimeException\"]]",
    ),
    (
        "java.lang.ExceptionInInitializerError",
        "[false [\"java.lang.LinkageError\"]]",
    ),
    (
        "java.lang.Float",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"]]",
    ),
    (
        "java.lang.IllegalAccessException",
        "[false [\"java.lang.ReflectiveOperationException\"]]",
    ),
    (
        "java.lang.IllegalCallerException",
        "[false [\"java.lang.RuntimeException\"]]",
    ),
    (
        "java.lang.IllegalMonitorStateException",
        "[false [\"java.lang.RuntimeException\"]]",
    ),
    (
        "java.lang.IllegalThreadStateException",
        "[false [\"java.lang.IllegalArgumentException\"]]",
    ),
    (
        "java.lang.InheritableThreadLocal",
        "[false [\"java.lang.ThreadLocal\"]]",
    ),
    (
        "java.lang.InstantiationError",
        "[false [\"java.lang.IncompatibleClassChangeError\"]]",
    ),
    (
        "java.lang.InstantiationException",
        "[false [\"java.lang.ReflectiveOperationException\"]]",
    ),
    (
        "java.lang.Integer",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"]]",
    ),
    (
        "java.lang.InternalError",
        "[false [\"java.lang.VirtualMachineError\"]]",
    ),
    (
        "java.lang.InterruptedException",
        "[false [\"java.lang.Exception\"]]",
    ),
    (
        "java.lang.LayerInstantiationException",
        "[false [\"java.lang.RuntimeException\"]]",
    ),
    ("java.lang.Math", "[false [\"java.lang.Object\"]]"),
    ("java.lang.ModuleLayer", "[false [\"java.lang.Object\"]]"),
    ("java.lang.NamedPackage", "[false [\"java.lang.Object\"]]"),
    (
        "java.lang.NoClassDefFoundError",
        "[false [\"java.lang.LinkageError\"]]",
    ),
    (
        "java.lang.NoSuchFieldError",
        "[false [\"java.lang.IncompatibleClassChangeError\"]]",
    ),
    (
        "java.lang.NoSuchFieldException",
        "[false [\"java.lang.ReflectiveOperationException\"]]",
    ),
    (
        "java.lang.NoSuchMethodError",
        "[false [\"java.lang.IncompatibleClassChangeError\"]]",
    ),
    (
        "java.lang.NoSuchMethodException",
        "[false [\"java.lang.ReflectiveOperationException\"]]",
    ),
    (
        "java.lang.OutOfMemoryError",
        "[false [\"java.lang.VirtualMachineError\"]]",
    ),
    (
        "java.lang.Override",
        "[true [\"java.lang.annotation.Annotation\"]]",
    ),
    (
        "java.lang.Package",
        "[false [\"java.lang.NamedPackage\" \"java.lang.reflect.AnnotatedElement\"]]",
    ),
    ("java.lang.Process", "[false [\"java.lang.Object\"]]"),
    ("java.lang.ProcessBuilder", "[false [\"java.lang.Object\"]]"),
    (
        "java.lang.ProcessHandle",
        "[true [\"java.lang.Comparable\"]]",
    ),
    ("java.lang.Runtime", "[false [\"java.lang.Object\"]]"),
    (
        "java.lang.RuntimePermission",
        "[false [\"java.security.BasicPermission\"]]",
    ),
    (
        "java.lang.SecurityException",
        "[false [\"java.lang.RuntimeException\"]]",
    ),
    (
        "java.lang.SecurityManager",
        "[false [\"java.lang.Object\"]]",
    ),
    (
        "java.lang.Short",
        "[false [\"java.lang.Number\" \"java.lang.Comparable\" \"java.lang.constant.Constable\"]]",
    ),
    (
        "java.lang.StackOverflowError",
        "[false [\"java.lang.VirtualMachineError\"]]",
    ),
    (
        "java.lang.StackTraceElement",
        "[false [\"java.lang.Object\" \"java.io.Serializable\"]]",
    ),
    ("java.lang.StackWalker", "[false [\"java.lang.Object\"]]"),
    ("java.lang.StrictMath", "[false [\"java.lang.Object\"]]"),
    (
        "java.lang.StringBuffer",
        "[false [\"java.lang.AbstractStringBuilder\" \"java.lang.Appendable\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.CharSequence\"]]",
    ),
    (
        "java.lang.StringBuilder",
        "[false [\"java.lang.AbstractStringBuilder\" \"java.lang.Appendable\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.CharSequence\"]]",
    ),
    (
        "java.lang.SuppressWarnings",
        "[true [\"java.lang.annotation.Annotation\"]]",
    ),
    ("java.lang.System", "[false [\"java.lang.Object\"]]"),
    (
        "java.lang.Thread",
        "[false [\"java.lang.Object\" \"java.lang.Runnable\"]]",
    ),
    ("java.lang.Thread$State", "[false [\"java.lang.Enum\"]]"),
    ("java.lang.Thread$UncaughtExceptionHandler", "[true nil]"),
    ("java.lang.ThreadDeath", "[false [\"java.lang.Error\"]]"),
    (
        "java.lang.ThreadGroup",
        "[false [\"java.lang.Object\" \"java.lang.Thread$UncaughtExceptionHandler\"]]",
    ),
    ("java.lang.ThreadLocal", "[false [\"java.lang.Object\"]]"),
    (
        "java.lang.TypeNotPresentException",
        "[false [\"java.lang.RuntimeException\"]]",
    ),
    (
        "java.lang.UnknownError",
        "[false [\"java.lang.VirtualMachineError\"]]",
    ),
    (
        "java.lang.UnsatisfiedLinkError",
        "[false [\"java.lang.LinkageError\"]]",
    ),
    (
        "java.lang.UnsupportedClassVersionError",
        "[false [\"java.lang.ClassFormatError\"]]",
    ),
    (
        "java.lang.VerifyError",
        "[false [\"java.lang.LinkageError\"]]",
    ),
    (
        "java.lang.VirtualMachineError",
        "[false [\"java.lang.Error\"]]",
    ),
    ("java.lang.Void", "[false [\"java.lang.Object\"]]"),
    ("java.lang.annotation.Annotation", "[true nil]"),
    (
        "java.security.BasicPermission",
        "[false [\"java.security.Permission\"]]",
    ),
    ("java.security.Guard", "[true nil]"),
    (
        "java.security.Permission",
        "[false [\"java.lang.Object\" \"java.security.Guard\" \"java.io.Serializable\"]]",
    ),
];

#[test]
fn lattice_defaults_rows() {
    let mut eval = boot();
    assert_eq!(LATTICE_DEFAULTS.len(), 72);
    for (fqn, want) in LATTICE_DEFAULTS {
        let src = format!(
            "(let [c (clojure.core/__import* \"{fqn}\")] [(.isInterface c) (when-let [b (seq (bases c))] (vec (map #(.getName ^Class %) b)))])"
        );
        assert_eq!(run(&mut eval, &src), *want, "{fqn}");
    }
    // `supers` over each new closure chain (full `lat` shape).
    let lat = "(fn [c] [(.isInterface c) (when-let [b (seq (bases c))] (vec (map #(.getName ^Class %) b))) (when-let [s (seq (supers c))] (vec (sort (map #(.getName ^Class %) s))))])";
    for (fqn, want) in [
        (
            "java.lang.StringBuffer",
            "[false [\"java.lang.AbstractStringBuilder\" \"java.lang.Appendable\" \"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.CharSequence\"] [\"java.io.Serializable\" \"java.lang.AbstractStringBuilder\" \"java.lang.Appendable\" \"java.lang.CharSequence\" \"java.lang.Comparable\" \"java.lang.Object\"]]",
        ),
        (
            "java.lang.RuntimePermission",
            "[false [\"java.security.BasicPermission\"] [\"java.io.Serializable\" \"java.lang.Object\" \"java.security.BasicPermission\" \"java.security.Guard\" \"java.security.Permission\"]]",
        ),
        (
            "java.lang.ThreadGroup",
            "[false [\"java.lang.Object\" \"java.lang.Thread$UncaughtExceptionHandler\"] [\"java.lang.Object\" \"java.lang.Thread$UncaughtExceptionHandler\"]]",
        ),
        (
            "java.lang.Package",
            "[false [\"java.lang.NamedPackage\" \"java.lang.reflect.AnnotatedElement\"] [\"java.lang.NamedPackage\" \"java.lang.Object\" \"java.lang.reflect.AnnotatedElement\"]]",
        ),
        (
            "java.lang.Deprecated",
            "[true [\"java.lang.annotation.Annotation\"] [\"java.lang.annotation.Annotation\"]]",
        ),
        (
            "clojure.lang.Compiler",
            "[false [\"java.lang.Object\" \"clojure.asm.Opcodes\"] [\"clojure.asm.Opcodes\" \"java.lang.Object\"]]",
        ),
    ] {
        let src = format!("({lat} (clojure.core/__import* \"{fqn}\"))");
        assert_eq!(run(&mut eval, &src), want, "{fqn}");
    }
    // Unmapping a default clears the name: the host-type import
    // then succeeds and answers the HostDef rule (`[Object, IType]`).
    run(
        &mut eval,
        "(do (create-ns 'box) (in-ns 'box) (clojure.core/refer-clojure) (ns-unmap 'box 'String) (deftype String [x]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run(
            &mut eval,
            &format!(
                "(do (in-ns 'impce) (clojure.core/refer-clojure) (ns-unmap 'impce 'String) (import 'box.String) ({lat} (resolve 'String)))"
            ),
        ),
        "[false [\"java.lang.Object\" \"clojure.lang.IType\"] [\"clojure.lang.IType\" \"java.lang.Object\"]]"
    );
}

// The four pre-#74 tabled-but-unprobed static rows (§1.3): the two
// import-only rows (`Calendar`, `sql.Date` — ancestries verified
// live on the JVM) plus the S16 `NoSuchElementException` variant
// (live-JVM ancestry) and the synthesized nonexistent
// `MissingFormatConversionException` (throw-chain shape, matching
// `throw_parent`). Each answers the same `[isInterface
// ordered-bases sorted-supers]` shape.
#[test]
fn lattice_extra_rows() {
    let mut eval = boot();
    let lat = "(fn [c] [(.isInterface c) (when-let [b (seq (bases c))] (vec (map #(.getName ^Class %) b))) (when-let [s (seq (supers c))] (vec (sort (map #(.getName ^Class %) s))))])";
    run(&mut eval, &format!("(def lat {lat})"));
    assert_eq!(
        run(
            &mut eval,
            "(lat (clojure.core/__import* \"java.util.Calendar\"))"
        ),
        "[false [\"java.lang.Object\" \"java.io.Serializable\" \"java.lang.Cloneable\" \"java.lang.Comparable\"] [\"java.io.Serializable\" \"java.lang.Cloneable\" \"java.lang.Comparable\" \"java.lang.Object\"]]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(lat (clojure.core/__import* \"java.sql.Date\"))"
        ),
        "[false [\"java.util.Date\"] [\"java.io.Serializable\" \"java.lang.Cloneable\" \"java.lang.Comparable\" \"java.lang.Object\" \"java.util.Date\"]]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(lat (clojure.core/__import* \"java.util.NoSuchElementException\"))"
        ),
        "[false [\"java.lang.RuntimeException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\"]]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(lat (clojure.core/__import* \"java.util.MissingFormatConversionException\"))"
        ),
        "[false [\"java.util.IllegalFormatException\"] [\"java.io.Serializable\" \"java.lang.Exception\" \"java.lang.IllegalArgumentException\" \"java.lang.Object\" \"java.lang.RuntimeException\" \"java.lang.Throwable\" \"java.util.IllegalFormatException\"]]"
    );
}

// l-fn-fixed/fn-multi-fixed/fn-variadic/fn-name,
// l-native-fixed/native-rest, l-future/future-name,
// l-promise/promise-name, l-reify-shape,
// l-iteration/iteration-name: the dynamic rules (fn rule, stable
// reify names, port-interface reify shape).
#[test]
fn lattice_dynamic_rules() {
    let mut eval = boot();
    let fixed = "[false [\"clojure.lang.AFunction\"] [\"clojure.lang.AFn\" \"clojure.lang.AFunction\" \"clojure.lang.Fn\" \"clojure.lang.IFn\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"java.io.Serializable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Comparator\" \"java.util.concurrent.Callable\"]]";
    let lat = "(fn [c] [(.isInterface c) (when-let [b (seq (bases c))] (vec (map #(.getName ^Class %) b))) (when-let [s (seq (supers c))] (vec (sort (map #(.getName ^Class %) s))))])";
    run(&mut eval, &format!("(def lat {lat})"));
    // l-fn-fixed/multi-fixed: fixed arities (even many) → AFunction.
    assert_eq!(run(&mut eval, "(lat (class (fn [x] x)))"), fixed);
    assert_eq!(
        run(&mut eval, "(lat (class (fn ([x] x) ([x y] y))))"),
        fixed
    );
    // l-fn-variadic: any rest arity → RestFn.
    assert_eq!(
        run(&mut eval, "(lat (class (fn [& xs] xs)))"),
        "[false [\"clojure.lang.RestFn\"] [\"clojure.lang.AFn\" \"clojure.lang.AFunction\" \"clojure.lang.Fn\" \"clojure.lang.IFn\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.RestFn\" \"java.io.Serializable\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.Comparator\" \"java.util.concurrent.Callable\"]]"
    );
    // l-fn-name: the closure display, counters scrubbed.
    assert_eq!(
        normctr(&run(&mut eval, "(str (class (fn [x] x)))")),
        "\"class user$evalN$fn__N\""
    );
    // l-native-fixed: natives answer AFunction (here agreeing with
    // the JVM).
    assert_eq!(run(&mut eval, "(lat (class first))"), fixed);
    // l-native-rest: the JVM reports RestFn for `map`; the port
    // answers AFunction for all natives (§1.3 fence divergence).
    assert_eq!(run(&mut eval, "(lat (class map))"), fixed);
    // l-future/name, l-promise/name: the stable counter-free reify
    // rows (ancestry byte-equal to the oracle).
    assert_eq!(
        run(&mut eval, "(lat (class (future 1)))"),
        "[false [\"java.lang.Object\" \"clojure.lang.IPending\" \"clojure.lang.IBlockingDeref\" \"java.util.concurrent.Future\" \"clojure.lang.IDeref\" \"clojure.lang.IObj\"] [\"clojure.lang.IBlockingDeref\" \"clojure.lang.IDeref\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPending\" \"java.lang.Object\" \"java.util.concurrent.Future\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]"
    );
    assert_eq!(
        run(&mut eval, "(str (class (future 1)))"),
        "\"class clojure.core$future_call$reify\""
    );
    assert_eq!(
        run(&mut eval, "(lat (class (promise)))"),
        "[false [\"java.lang.Object\" \"clojure.lang.IPending\" \"clojure.lang.IBlockingDeref\" \"clojure.lang.IDeref\" \"clojure.lang.IFn\" \"clojure.lang.IObj\"] [\"clojure.lang.IBlockingDeref\" \"clojure.lang.IDeref\" \"clojure.lang.IFn\" \"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IPending\" \"java.lang.Object\" \"java.lang.Runnable\" \"java.util.concurrent.Callable\" \"java.util.function.BooleanSupplier\" \"java.util.function.DoubleSupplier\" \"java.util.function.IntSupplier\" \"java.util.function.LongSupplier\" \"java.util.function.Supplier\"]]"
    );
    assert_eq!(
        run(&mut eval, "(str (class (promise)))"),
        "\"class clojure.core$promise$reify\""
    );
    // l-reify-shape: the oracle claims the JDK `IDeref`; the port's
    // interface position only resolves port interfaces (§1.8), so
    // the `[Object, ifaces...]` shape transcribes with one (reify
    // defs are `Type`-kind, hence the `IType` implicit).
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface RLIfc (deref [])) (lat (class (reify RLIfc (deref [t] 1)))))"
        ),
        "[false [\"java.lang.Object\" \"user.RLIfc\" \"clojure.lang.IType\"] [\"clojure.lang.IType\" \"java.lang.Object\" \"user.RLIfc\"]]"
    );
    // l-iteration/name: the synthetic row copies the JVM reify
    // ancestry under the stable name.
    assert_eq!(
        run(
            &mut eval,
            "(lat (class (iteration (fn [x] (when (< x 3) [:a (inc x)])) :initk 0)))"
        ),
        "[false [\"java.lang.Object\" \"clojure.lang.IReduceInit\" \"clojure.lang.Seqable\" \"clojure.lang.IObj\"] [\"clojure.lang.IMeta\" \"clojure.lang.IObj\" \"clojure.lang.IReduceInit\" \"clojure.lang.Seqable\" \"java.lang.Object\"]]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(str (class (iteration (fn [x] (when (< x 3) [:a (inc x)])) :initk 0)))"
        ),
        "\"class clojure.core$iteration\""
    );
}

// Dynamic names are values, never registry entries: importing a
// fn/reify display name is `CNFE` (§1.3).
#[test]
fn lattice_dynamic_names_unimportable() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(clojure.core/__import* \"user$reify\")"),
        "java.lang.ClassNotFoundException | user$reify"
    );
    let display = run(&mut eval, "(.getName ^Class (class (fn [x] x)))");
    let display = display.trim_matches('"');
    assert_eq!(
        uncaught(
            &mut eval,
            &format!("(clojure.core/__import* \"{display}\")")
        ),
        format!("java.lang.ClassNotFoundException | {display}")
    );
}

// ---- identical? ----

// d-nil–d-lazy-same (28 rows): the per-kind identity table. The
// JVM `==` model (fence 4a + 4a-big): immediates and cached
// boxings compare by value, heap kinds (big numbers included)
// by allocation (§1.9).
#[test]
fn identical_kinds() {
    let mut eval = boot();
    run(&mut eval, "(import 'java.lang.String)");
    // Immediates agree with the JVM.
    for src in [
        "(identical? nil nil)",
        "(identical? true true)",
        "(identical? 1 1)",
        "(identical? -5 -5)",
        "(identical? \\a \\a)",
        "(identical? \"a\" \"a\")",
        "(identical? :a :a)",
    ] {
        assert_eq!(run(&mut eval, src), "true", "{src}");
    }
    // Cache/interning rows are JVM-identical (fence 4a): the JVM
    // answers false (distinct boxes), and so does the port.
    for src in [
        "(identical? 10000000000 10000000000)",
        "(identical? 1.5 1.5)",
        "(identical? \\€ \\€)",
        "(identical? (str \\a) (str \\a))",
        "(identical? 'a 'a)",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
    // Big kinds are allocation-compared (fence 4a-big, oracle
    // P5): fresh constructions are never identical (the
    // canonical-decimal rows live in `identical_bigs`).
    for src in [
        "(identical? (bigint 5) (bigint 5))",
        "(identical? 1.5M 1.5M)",
        "(identical? 1/3 1/3)",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
    // Collections: same binding true, distinct-but-equal false.
    assert_eq!(run(&mut eval, "(let [v [1]] (identical? v v))"), "true");
    for src in [
        "(identical? [1] [1])",
        "(identical? {:a 1} {:a 1})",
        "(identical? '(1) '(1))",
        "(identical? #{1} #{1})",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
    // Functions, atoms, vars, classes, regexes, lazies.
    assert_eq!(
        run(&mut eval, "(let [f (fn [x] x)] (identical? f f))"),
        "true"
    );
    assert_eq!(
        run(&mut eval, "(identical? (fn [x] x) (fn [x] x))"),
        "false"
    );
    assert_eq!(
        run(&mut eval, "(let [a (atom 1)] (identical? a a))"),
        "true"
    );
    assert_eq!(run(&mut eval, "(identical? (atom 1) (atom 1))"), "false");
    assert_eq!(run(&mut eval, "(identical? #'map #'map)"), "true");
    assert_eq!(run(&mut eval, "(identical? String String)"), "true");
    assert_eq!(run(&mut eval, "(identical? #\"x\" #\"x\")"), "false");
    assert_eq!(
        run(&mut eval, "(let [s (map inc [1])] (identical? s s))"),
        "true"
    );
    // Host values and multifns compare allocations (§1.9): same
    // binding true, distinct-but-equal false.
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype IdPt [x]) (let [i (IdPt. 1)] (identical? i i)))"
        ),
        "true"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype IdPt [x]) (identical? (IdPt. 1) (IdPt. 1)))"
        ),
        "false"
    );
    assert_eq!(
        run(&mut eval, "(do (defmulti idm :k) (identical? idm idm))"),
        "true"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (defmulti idm1 :k) (defmulti idm2 :k) (identical? idm1 idm2))"
        ),
        "false"
    );
}

// Fence 4a: the boxing caches, exactly (oracle `docs/spec/fence-4a-identity/probes.md`
// P1). Fresh boxes come from arithmetic (literals would share the
// analyzer's constants); same-binding rows pin the unboxed-locals
// rebox rule (outside the cache there is no object to share).
#[test]
fn identical_caches() {
    let mut eval = boot();
    // Long cache hits (fresh boxes, same binding, mixed).
    for src in [
        "(identical? (+ 100 27) (+ 100 27))",
        "(identical? (+ 100 27) (+ 120 7))",
        "(identical? (+ -100 -28) (+ -120 -8))",
        "(let [n (+ 100 27)] (identical? n n))",
        "(identical? (+ 100 27) 127)",
        "(identical? 127 127)",
        "(identical? -128 -128)",
    ] {
        assert_eq!(run(&mut eval, src), "true", "{src}");
    }
    // Outside the cache: never identical, even same-binding.
    for src in [
        "(identical? (+ 127 1) (+ 100 28))",
        "(identical? (+ -100 -29) (+ -120 -9))",
        "(identical? (+ 999 1) (+ 500 500))",
        "(let [n (+ 999 1)] (identical? n n))",
        "(identical? 128 128)",
        "(identical? 1000 1000)",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
    // Char cache hits and misses.
    for src in [
        "(identical? (char 97) (char 97))",
        "(identical? (char 127) (char 127))",
        "(identical? \\a \\a)",
    ] {
        assert_eq!(run(&mut eval, src), "true", "{src}");
    }
    for src in [
        "(identical? (char 200) (char 200))",
        "(identical? (char 128) (char 128))",
        "(let [c (char 200)] (identical? c c))",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
    // Doubles never cache — not even same-binding NaN.
    for src in [
        "(identical? (+ 1.0 0.0) (+ 1.0 0.0))",
        "(identical? 0.0 -0.0)",
        "(identical? 1.5 (+ 1.0 0.5))",
        "(let [d (/ 0.0 0.0)] (identical? d d))",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
    // Cross-kind pairs are never identical.
    for src in ["(identical? 1 1.0)", "(identical? :a \"a\")"] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
}

// Fence 4a: string pooling (oracle P2). Literals share the
// interned constant (including through `quote`); every runtime
// construction is fresh.
#[test]
fn identical_strings() {
    let mut eval = boot();
    for src in [
        "(identical? \"ab\" \"ab\")",
        "(let [s (str \"a\" \"\")] (identical? s s))",
        "(identical? (quote \"ab\") \"ab\")",
        "(identical? (first (quote (\"ab\"))) \"ab\")",
    ] {
        assert_eq!(run(&mut eval, src), "true", "{src}");
    }
    for src in [
        "(identical? (str \"a\" \"\") (str \"a\" \"\"))",
        "(identical? (subs \"abc\" 0 1) (subs \"abc\" 0 1))",
        "(identical? \"a\" (str \"a\" \"\"))",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
}

// Fence 4a: heap objects (oracle P3). Symbols, uuids, arrays,
// primitive vectors, tagged literals, and map entries: same
// binding true, distinct-but-equal false. Keywords intern
// (always true). `with-meta` news (false). Instants, uris, and
// reader conditionals have no Clojure surface (upstream has no
// URI constructor either) — pinned at Rust level in
// `classemu.rs` (`identical_unreachable_kinds`).
#[test]
fn identical_heap() {
    let mut eval = boot();
    for src in [
        "(identical? (keyword \"a\") (keyword \"a\"))",
        "(identical? (keyword \"n\" \"a\") (keyword \"n\" \"a\"))",
        "(identical? :a :a)",
        "(let [s (symbol \"q\")] (identical? s s))",
        "(let [u (parse-uuid \"123e4567-e89b-12d3-a456-426614174000\")] (identical? u u))",
        "(let [a (int-array [1])] (identical? a a))",
        "(let [p (vector-of :int 1)] (identical? p p))",
        "(let [t (tagged-literal 'x 1)] (identical? t t))",
        "(let [e (find {:a 1} :a)] (identical? e e))",
        "(let [p #\"a\"] (identical? p p))",
        "(identical? + +)",
    ] {
        assert_eq!(run(&mut eval, src), "true", "{src}");
    }
    for src in [
        "(identical? (symbol \"a\") (symbol \"a\"))",
        "(identical? (parse-uuid \"123e4567-e89b-12d3-a456-426614174000\") (parse-uuid \"123e4567-e89b-12d3-a456-426614174000\"))",
        "(identical? (int-array [1]) (int-array [1]))",
        "(identical? (vector-of :int 1) (vector-of :int 1))",
        "(identical? (tagged-literal 'x 1) (tagged-literal 'x 1))",
        "(identical? (find {:a 1} :a) (find {:a 1} :a))",
        "(let [s 'a] (identical? s (with-meta s {:x 1})))",
        "(let [v [1]] (identical? v (with-meta v {:x 1})))",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
}

// Fence 4a-big: big-number identity (oracle
// `docs/spec/fence-4a-identity/probes.md` P5). `BigInt`/`BigInteger`/
// `Ratio` box fresh per construction (only same bindings — and
// same-object pass-throughs — are identical); `BigDec`
// literals box fresh while arithmetic results share
// `ZERO_THROUGH_TEN` (scale-0 `0..=10`) through
// `BigDecimal.valueOf`.
#[test]
fn identical_bigs() {
    let mut eval = boot();
    // Canonical decimals: arithmetic results at scale-0 `0..=10`
    // share (across `+`/`-`/`*`/`/` and `abs` alike).
    for src in [
        "(identical? (+ 1M 4M) (+ 2M 3M))",
        "(identical? (- 10M 10M) (- 3M 3M))",
        "(identical? (* 2M 3M) (+ 1M 5M))",
        "(identical? (/ 6M 2M) (+ 1M 2M))",
        "(identical? (+ 1M 9M) (- 20M 10M))",
        "(identical? (abs -5M) (+ 2M 3M))",
        "(let [n (+ 1M 4M)] (identical? n n))",
    ] {
        assert_eq!(run(&mut eval, src), "true", "{src}");
    }
    // Same bindings — and same-object pass-throughs — are identical.
    for src in [
        "(let [n 5N] (identical? n n))",
        "(let [n (biginteger 5)] (identical? n n))",
        "(let [m 1M] (identical? m m))",
        "(let [r 1/3] (identical? r r))",
        "(let [m 1M] (identical? m (bigdec m)))",
        "(let [n 5N] (identical? n (bigint n)))",
        "(let [n (biginteger 5)] (identical? n (biginteger n)))",
        "(let [m 5M] (identical? m (abs m)))",
        "(let [m 5M] (identical? m (max 1M m)))",
        "(let [m 1M] (identical? m (min m 5M)))",
    ] {
        assert_eq!(run(&mut eval, src), "true", "{src}");
    }
    // Fresh constructions are never identical: literals,
    // coercions, negatives, nonzero scales, past-ten results,
    // and cross-kind pairs.
    for src in [
        "(identical? 1M 1M)",
        "(identical? 1N 1N)",
        "(identical? (bigint 0) (bigint 0))",
        "(identical? (+ 1N -1N) (+ 2N -2N))",
        "(identical? (* 999N 0N) (+ 1N -1N))",
        "(identical? (biginteger 5) (biginteger 5))",
        "(identical? 1N (biginteger 1))",
        "(identical? (+ 1.5M 1.5M) (+ 1.0M 2.0M))",
        "(identical? (+ -1M -4M) (+ -2M -3M))",
        "(identical? (+ 5M 6M) (+ 4M 7M))",
        "(identical? (+ 1M 4M) 5M)",
        "(identical? (+ 1M 4M) 5)",
        "(identical? 1/3 1/3)",
        "(identical? (+ 1/3 1/3) (/ 2 3))",
    ] {
        assert_eq!(run(&mut eval, src), "false", "{src}");
    }
}

// d-macroexpand/inline-arities/has-inline: no macroexpand; the port
// carries no `:inline` metadata (the rewrite lives in the analyzer,
// not on the var).
#[test]
fn identical_inline() {
    let mut eval = boot();
    assert_eq!(
        run(&mut eval, "(macroexpand '(identical? a b))"),
        "(identical? a b)"
    );
    assert_eq!(
        run(&mut eval, "(:inline-arities (meta #'identical?))"),
        "nil"
    );
    assert_eq!(
        run(&mut eval, "(some? (:inline (meta #'identical?)))"),
        "false"
    );
}

// d-arity0/1/3: unqualified wrong arities fail at runtime
// (byte-equal — neither side has a `--N` suffix); direct qualified
// calls reject at compile time (§2.4 phase divergence).
#[test]
fn identical_arities() {
    let mut eval = boot();
    for (src, n) in [
        ("(identical?)", 0),
        ("(identical? 1)", 1),
        ("(identical? 1 2 3)", 3),
    ] {
        assert_eq!(
            uncaught(&mut eval, src),
            format!(
                "clojure.lang.ArityException | Wrong number of args ({n}) passed to: clojure.core/identical?"
            ),
            "{src}"
        );
    }
    for (src, n) in [
        ("(clojure.core/identical?)", 0),
        ("(clojure.core/identical? 1)", 1),
        ("(clojure.core/identical? 1 2 3)", 3),
    ] {
        assert_eq!(
            compile_err(&mut eval, src),
            format!(
                "clojure.lang.ArityException | Wrong number of args ({n}) passed to: clojure.core/identical?"
            ),
            "{src}"
        );
    }
}

// d-apply-t/f/arity, d-ho-str/vec, d-eval-order, d-eq-vs-ident-*:
// first-class use through the var.
#[test]
fn identical_first_class() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(apply identical? [1 1])"), "true");
    assert_eq!(run(&mut eval, "(apply identical? [[1] [1]])"), "false");
    assert_eq!(
        uncaught(&mut eval, "(apply identical? [1])"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/identical?"
    );
    assert_eq!(run(&mut eval, "(map identical? [\"a\"] [\"a\"])"), "(true)");
    assert_eq!(run(&mut eval, "(map identical? [[1]] [[1]])"), "(false)");
    assert_eq!(
        run(
            &mut eval,
            "(let [a (atom [])] [(identical? (do (swap! a conj :x) 1) (do (swap! a conj :y) 1)) @a])"
        ),
        "[true [:x :y]]"
    );
    assert_eq!(
        run(&mut eval, "[(= [1] [1]) (identical? [1] [1])]"),
        "[true false]"
    );
    // d-eq-vs-ident-big/str: `=` agrees; `identical?` is
    // JVM-identical per the fence-4a cache rules (above).
    assert_eq!(
        run(
            &mut eval,
            "[(= 10000000000 10000000000) (identical? 10000000000 10000000000)]"
        ),
        "[true false]"
    );
    assert_eq!(
        run(
            &mut eval,
            "[(= (str \\a) (str \\a)) (identical? (str \\a) (str \\a))]"
        ),
        "[true false]"
    );
}

// ---- PrintWriter-on ----

// Scrub hex identities like the oracle's `normhex`.
fn normhex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == 'x' && out.ends_with("0") && chars.peek().is_some_and(|d| d.is_ascii_hexdigit()) {
            out.push('x');
            out.push('H');
            while chars.peek().is_some_and(|d| d.is_ascii_hexdigit()) {
                chars.next();
            }
        } else if c == '@' && chars.peek().is_some_and(|d| d.is_ascii_hexdigit()) {
            out.push('@');
            out.push('L');
            while chars.peek().is_some_and(|d| d.is_ascii_hexdigit()) {
                chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

// w-class/arity3-class/print/arity1/arity4: the shape — a
// `PrintWriter` with the `#object` print, 2–3 args.
#[test]
fn printwriter_shape() {
    let mut eval = boot();
    assert_eq!(
        run(&mut eval, "(class (PrintWriter-on prn nil))"),
        "java.io.PrintWriter"
    );
    assert_eq!(
        normhex(&run(&mut eval, "(pr-str (PrintWriter-on prn nil))")),
        "\"#object[java.io.PrintWriter 0xH \\\"java.io.PrintWriter@L\\\"]\""
    );
    assert_eq!(
        run(&mut eval, "(class (PrintWriter-on prn nil true))"),
        "java.io.PrintWriter"
    );
    assert_eq!(
        uncaught(&mut eval, "(PrintWriter-on prn)"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/PrintWriter-on"
    );
    assert_eq!(
        uncaught(&mut eval, "(PrintWriter-on prn nil true 4)"),
        "clojure.lang.ArityException | Wrong number of args (4) passed to: clojure.core/PrintWriter-on"
    );
}

// w-write-flush/flush-empty/close/close-nil/println/flush-default/
// noflush-noauto/noflush-auto/flush-noauto/print-newline-auto/
// flush-call/prn-to/flush-ret/close-ret: writes buffer, flush
// delivers, close flushes-then-calls-once; `autoflush?` is stored
// but never consulted (like the JVM at Clojure level).
#[test]
fn printwriter_behavior() {
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (binding [*out* pw] (print \"hi\") (.flush ^java.io.Writer pw)) @acc)"
        ),
        "[\"hi\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (.flush ^java.io.Writer pw) @acc)"
        ),
        "[]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) closed (atom false) pw (PrintWriter-on (fn [s] (swap! acc conj s)) (fn [] (reset! closed true)))] (binding [*out* pw] (print \"x\")) (.close ^java.io.Writer pw) [@acc @closed])"
        ),
        "[[\"x\"] true]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [pw (PrintWriter-on prn nil)] (.close ^java.io.Writer pw) :closed)"
        ),
        ":closed"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (binding [*out* pw *flush-on-newline* false] (println \"a\")) (.flush ^java.io.Writer pw) @acc)"
        ),
        "[\"a\\n\"]"
    );
    assert_eq!(run(&mut eval, "(boolean *flush-on-newline*)"), "true");
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (binding [*out* pw *flush-on-newline* false] (println \"a\")) @acc)"
        ),
        "[]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil true)] (binding [*out* pw *flush-on-newline* false] (println \"a\")) @acc)"
        ),
        "[]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (binding [*out* pw *flush-on-newline* true] (println \"a\")) @acc)"
        ),
        "[\"a\\n\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil true)] (binding [*out* pw *flush-on-newline* false] (print \"a\\n\")) @acc)"
        ),
        "[]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (binding [*out* pw] (print \"z\") (flush)) @acc)"
        ),
        "[\"z\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (binding [*out* pw *flush-on-newline* false] (prn {:a 1})) (.flush ^java.io.Writer pw) @acc)"
        ),
        "[\"{:a 1}\\n\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [pw (PrintWriter-on prn nil)] (.flush ^java.io.Writer pw))"
        ),
        "nil"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [pw (PrintWriter-on prn nil)] (.close ^java.io.Writer pw))"
        ),
        "nil"
    );
    // Other writers no-op (returning nil, closing nothing).
    assert_eq!(run(&mut eval, "(do (.flush *out*) :ok)"), ":ok");
    assert_eq!(run(&mut eval, "(do (.close *out*) :ok)"), ":ok");
}

// w-nonfn-construct/flush, w-close-twice, w-write-after-close: a
// non-fn flush-fn fails at flush time (short shape, §2.4);
// close-fn runs once; writes after close drop silently.
#[test]
fn printwriter_edges() {
    let mut eval = boot();
    assert_eq!(
        run(&mut eval, "(let [pw (PrintWriter-on 1 nil)] (class pw))"),
        "java.io.PrintWriter"
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(let [pw (PrintWriter-on 1 nil)] (binding [*out* pw] (print \"x\")) (.flush ^java.io.Writer pw))"
        ),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.IFn"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [n (atom 0) pw (PrintWriter-on prn (fn [] (swap! n inc)))] (.close ^java.io.Writer pw) (.close ^java.io.Writer pw) @n)"
        ),
        "1"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [acc (atom []) pw (PrintWriter-on (fn [s] (swap! acc conj s)) nil)] (.close ^java.io.Writer pw) (binding [*out* pw] (print \"q\")) (.flush ^java.io.Writer pw) @acc)"
        ),
        "[]"
    );
    // Interop on other writers is a silent no-op (§1.10 —
    // unlike `(flush)`, which flushes stdout).
    assert_eq!(
        run(&mut eval, "[(.. *out* (flush)) (.. *out* (close))]"),
        "[nil nil]"
    );
    // Close with a throwing flush fn: the flush error
    // propagates, `close-fn` is skipped, and the writer stays
    // closed (a second close still no-ops, §1.14).
    assert_eq!(
        uncaught(
            &mut eval,
            "(let [pw (PrintWriter-on (fn [s] (throw (ex-info \"boom\" {}))) prn)] (binding [*out* pw] (print \"x\")) (.close ^java.io.Writer pw))"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [ran (atom false) pw (PrintWriter-on (fn [s] (throw (ex-info \"boom\" {}))) (fn [] (reset! ran true)))] (binding [*out* pw] (print \"x\")) [(try (.close ^java.io.Writer pw) (catch Throwable t :caught)) @ran (.close ^java.io.Writer pw)])"
        ),
        "[:caught false nil]"
    );
}

// w-direct-println-auto/noauto, w-direct-print-auto: oracle-only —
// direct `.println`/`.print` interop is the one autoflush mechanism
// the port has no surface for (§1.14).

// ---- .. ----

// Scrub both counters and gensym numbers (`target12` → `targetN`).
fn normboth(s: &str) -> String {
    let s = normctr(s);
    let s = normhex(&s);
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == 't' && out.ends_with("targe") && chars.peek().is_some_and(|d| d.is_ascii_digit()) {
            out.push('t');
            out.push('N');
            while chars.peek().is_some_and(|d| d.is_ascii_digit()) {
                chars.next();
            }
        } else {
            out.push(c);
        }
    }
    out
}

// m-expand-1/2/full/field, m-expand-arity0/1, m-arity1: `..` expands
// to the JVM's bare `.` forms, nested as the JVM nests them (shapes
// checked against Clojure 1.13.0-alpha11), and arity failures use the
// standard macro-arity shape naming `clojure.core/..` (counts are the
// port's actual args).
#[test]
fn dotdot_expansions() {
    let mut eval = boot();
    assert_eq!(
        run(&mut eval, "(macroexpand-1 '(.. System (getProperties)))"),
        "(. System (getProperties))"
    );
    assert_eq!(
        run(
            &mut eval,
            "(macroexpand-1 '(.. System (getProperties) (get \"os.name\")))"
        ),
        "(.. (. System (getProperties)) (get \"os.name\"))"
    );
    assert_eq!(
        run(&mut eval, "(macroexpand '(.. \"a\" (toString) (length)))"),
        "(. (. \"a\" (toString)) (length))"
    );
    // Bare symbols lower to a 0-arg member: `__meth*` (method-first per
    // `Reflector/invokeNoArgInstanceMember` — the JVM answers "a" for
    // `(.. "a" toString)`), never a field-only read.
    assert_eq!(run(&mut eval, "(macroexpand-1 '(.. rect p))"), "(. rect p)");
    assert_eq!(
        uncaught(&mut eval, "(macroexpand-1 '(.. x))"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/.."
    );
    assert_eq!(
        uncaught(&mut eval, "(macroexpand-1 '(..))"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/.."
    );
    assert_eq!(
        uncaught(&mut eval, "(eval '(.. \"a\"))"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/.."
    );
}

// m-thread-1/2/field, m-nil-tostring/hash/eq/getclass,
// m-nil-miss0/miss1/field, m-miss-0/1/field: threading, the nil
// target rule (resolving members NPE; anything else keeps the miss
// shapes with class `null`), and 0-arg misses reading field-first.
#[test]
fn dotdot_threading() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(.. \"a\" (toString))"), "\"a\"");
    // Bare symbols call 0-arg methods (upstream `clojure.string/trim`
    // ends `(.. s (subSequence l r) toString)` — JVM oracle).
    assert_eq!(run(&mut eval, "(.. \"a\" toString)"), "\"a\"");
    assert_eq!(
        run(&mut eval, "(.. \"abc\" (subSequence 0 1) toString)"),
        "\"a\""
    );
    assert_eq!(
        run(&mut eval, "(.. \"abc\" (toString) (toString))"),
        "\"abc\""
    );
    assert_eq!(
        run(&mut eval, "(.. \"abc\" (getClass) (getName))"),
        "\"java.lang.String\""
    );
    // Nil targets NPE on every member at every arity — known or
    // unknown (oracle `nil-nosuch-*`, `dotdot-nil-*`).
    for src in [
        "(.. nil (toString))",
        "(.. nil (hashCode))",
        "(.. nil (equals \"a\"))",
        "(.. nil (getClass))",
        "(.. nil (nosuch_xyz))",
        "(.. nil (nosuch_xyz 1))",
    ] {
        assert_eq!(
            uncaught(&mut eval, src),
            "java.lang.NullPointerException | Cannot invoke \"Object.getClass()\" because \"target\" is null",
            "{src}"
        );
    }
    // Bare symbols lower to `__meth*` (method-first), so nil targets
    // NPE exactly like the JVM oracle
    // (`(.. nil nosuch_xyz)` → `NullPointerException`).
    assert_eq!(
        uncaught(&mut eval, "(.. nil nosuch_xyz)"),
        "java.lang.NullPointerException | Cannot invoke \"Object.getClass()\" because \"target\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(.. \"a\" (nosuch_xyz))"),
        "java.lang.IllegalArgumentException | No matching field found: nosuch_xyz for class java.lang.String"
    );
    assert_eq!(
        uncaught(&mut eval, "(.. \"a\" (nosuch_xyz 1 2))"),
        "java.lang.IllegalArgumentException | No matching method nosuch_xyz found taking 2 args for class java.lang.String"
    );
    assert_eq!(
        uncaught(&mut eval, "(.. \"a\" nosuch_xyz)"),
        "java.lang.IllegalArgumentException | No matching field found: nosuch_xyz for class java.lang.String"
    );
}

// m-strlen-oo, m-substring-oo: landed on the surface (#120
// slice 3 — `surface_strings` pins them).

// m-str-string/int/double/bool/char/bigint/bigdec/ratio/kw/sym/vec/
// map/set/list/entry/subvec/sortedmap/sortedset/range/cons/struct/
// var/class/lazy/atom/delay/promise/future/agent/volatile/multifn/
// record/deftype: `toString` ≡ `str` — these agree with the JVM
// (hash shapes scrubbed).
#[test]
fn surface_tostring() {
    let mut eval = boot();
    let cases = [
        ("(.. \"a\" (toString))", "\"a\""),
        ("(.. 1 (toString))", "\"1\""),
        ("(.. 1.5 (toString))", "\"1.5\""),
        ("(.. true (toString))", "\"true\""),
        ("(.. \\a (toString))", "\"a\""),
        ("(.. (bigint 5) (toString))", "\"5\""),
        ("(.. 1.5M (toString))", "\"1.5\""),
        ("(.. 1/3 (toString))", "\"1/3\""),
        ("(.. :a (toString))", "\":a\""),
        ("(.. 'a (toString))", "\"a\""),
        ("(.. [1 2] (toString))", "\"[1 2]\""),
        ("(.. {:a 1} (toString))", "\"{:a 1}\""),
        ("(.. #{1} (toString))", "\"#{1}\""),
        ("(.. '(1 2) (toString))", "\"(1 2)\""),
        ("(.. (first {:a 1}) (toString))", "\"[:a 1]\""),
        ("(.. (subvec [1 2 3] 0 2) (toString))", "\"[1 2]\""),
        ("(.. (sorted-map :a 1) (toString))", "\"{:a 1}\""),
        ("(.. (sorted-set 1) (toString))", "\"#{1}\""),
        ("(.. (range 3) (toString))", "\"(0 1 2)\""),
        ("(.. (cons 1 '(2)) (toString))", "\"(1 2)\""),
        (
            "(do (defstruct ms :a) (.. (struct ms 1) (toString)))",
            "\"{:a 1}\"",
        ),
        ("(.. #'map (toString))", "\"#'clojure.core/map\""),
        (
            "(.. (class \"a\") (toString))",
            "\"class java.lang.String\"",
        ),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
    // Hash-suffixed shapes (scrubbed like the oracle).
    let hexed = [
        (
            "(.. (map inc [1]) (toString))",
            "\"clojure.lang.LazySeq@L\"",
        ),
        ("(.. (atom 1) (toString))", "\"clojure.lang.Atom@L\""),
        ("(.. (delay 1) (toString))", "\"clojure.lang.Delay@L\""),
        (
            "(.. (promise) (toString))",
            "\"clojure.core$promise$reify@L\"",
        ),
        (
            "(.. (future 1) (toString))",
            "\"clojure.core$future_call$reify@L\"",
        ),
        ("(.. (agent 1) (toString))", "\"clojure.lang.Agent@L\""),
        (
            "(.. (volatile! 1) (toString))",
            "\"clojure.lang.Volatile@L\"",
        ),
        (
            "(do (defmulti mm :k) (.. mm (toString)))",
            "\"clojure.lang.MultiFn@L\"",
        ),
        (
            "(do (defrecord QS2 [x]) (.. (QS2. 1) (toString)))",
            "\"user.QS2@L\"",
        ),
        (
            "(do (deftype QT2 [x]) (.. (QT2. 1) (toString)))",
            "\"user.QT2@L\"",
        ),
    ];
    for (src, want) in hexed {
        assert_eq!(normhex(&run(&mut eval, src)), want, "{src}");
    }
}

// m-str-regex/fn/ns/exinfo/transient-vec/transient-map/reader/chunk/matcher/
// eduction/reduced/iteration/accessor/readercond: `toString` ≡
// `str` — these DIVERGE (the port's print forms, §1.10).
#[test]
fn surface_tostring_divergent() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(.. #\"x\" (toString))"), "\"#\\\"x\\\"\"");
    assert_eq!(
        normboth(&run(&mut eval, "(.. (fn [x] x) (toString))")),
        "\"#object[user$evalN$fn__N 0xH \\\"user$evalN$fn__N@L\\\"]\""
    );
    // `Namespace.toString` is the name (no longer divergent).
    assert_eq!(run(&mut eval, "(.. *ns* (toString))"), "\"user\"");
    assert_eq!(
        run(&mut eval, "(.. (ex-info \"m\" {}) (toString))"),
        "\"#error {:cause \\\"m\\\" :data {} :via [{:type clojure.lang.ExceptionInfo :message \\\"m\\\" :data {}}] :trace []}\""
    );
    assert_eq!(
        normhex(&run(&mut eval, "(.. (transient [1]) (toString))")),
        "\"#object[clojure.lang.PersistentVector$TransientVector 0xH \\\"clojure.lang.PersistentVector$TransientVector@L\\\"]\""
    );
    assert_eq!(
        normhex(&run(&mut eval, "(.. (transient {:a 1}) (toString))")),
        "\"#object[clojure.lang.PersistentArrayMap$TransientArrayMap 0xH \\\"clojure.lang.PersistentArrayMap$TransientArrayMap@L\\\"]\""
    );
    assert_eq!(
        normhex(&run(&mut eval, "(.. *in* (toString))")),
        "\"#object[clojure.lang.LineNumberingPushbackReader 0xH \\\"clojure.lang.LineNumberingPushbackReader@L\\\"]\""
    );
    assert_eq!(
        normhex(&run(
            &mut eval,
            "(let [b (chunk-buffer 2)] (chunk-append b 1) (.. (chunk b) (toString)))"
        )),
        "\"#object[clojure.lang.ArrayChunk 0xH \\\"clojure.lang.ArrayChunk@L\\\"]\""
    );
    assert_eq!(
        normhex(&run(&mut eval, "(.. (re-matcher #\"x\" \"x\") (toString))")),
        "\"#object[java.util.regex.Matcher 0xH \\\"java.util.regex.Matcher[pattern=x region=0,1 lastmatch=]\\\"]\""
    );
    assert_eq!(
        normhex(&run(&mut eval, "(.. (eduction (map inc) [1]) (toString))")),
        "\"#object[clojure.core.Eduction 0xH \\\"clojure.core.Eduction@L\\\"]\""
    );
    assert_eq!(
        normhex(&run(&mut eval, "(.. (reduced 1) (toString))")),
        "\"#object[clojure.lang.Reduced 0xH \\\"clojure.lang.Reduced@L\\\"]\""
    );
    assert_eq!(
        normhex(&run(
            &mut eval,
            "(.. (iteration (fn [x] (when (< x 3) [:a (inc x)])) :initk 0) (toString))"
        )),
        "\"#object[clojure.core$iteration 0xH \\\"clojure.core$iteration@L\\\"]\""
    );
    assert_eq!(
        normhex(&run(
            &mut eval,
            "(do (defstruct qsa :a) (.. (accessor qsa :a) (toString)))"
        )),
        "\"#object[clojure.lang.PersistentStructMap$1 0xH \\\"clojure.lang.PersistentStructMap$1@L\\\"]\""
    );
    // m-str-readercond: the constructor is out of scope; the same
    // print arrives through the preserving reader.
    assert_eq!(
        run(
            &mut eval,
            "(.. (read-string {:read-cond :preserve} \"#?(1)\") (toString))"
        ),
        "\"#?(1)\""
    );
}

// m-str-tagged: `tagged-literal` has no port constructor and no bare
// tagged value is surface-reachable — JVM-only row.

// m-eq-tt/tf/cross/bigint-long/long-bigint/nil-arg/vec/vec-list,
// m-eq-arity0/2, m-hash-str/int/vec/long, m-getclass: `equals` (the
// three rules), `hashCode` (≡ `hash-code`), `getClass` (≡ `class`).
#[test]
fn surface_equals_hashcode() {
    let mut eval = boot();
    let cases = [
        ("(.. \"a\" (equals \"a\"))", "true"),
        ("(.. \"a\" (equals \"b\"))", "false"),
        ("(.. 1 (equals 1))", "true"),
        ("(.. 1 (equals 2))", "false"),
        ("(.. 1 (equals 1.0))", "false"),
        ("(.. (bigint 1) (equals 1))", "false"),
        ("(.. 1 (equals (bigint 1)))", "false"),
        ("(.. \"a\" (equals nil))", "false"),
        ("(.. [1] (equals [1]))", "true"),
        ("(.. [1] (equals '(1)))", "true"),
        ("(.. \"a\" (hashCode))", "97"),
        ("(.. 1 (hashCode))", "1"),
        ("(.. [1 2] (hashCode))", "994"),
        ("(.. 123456789012345 (hashCode))", "-2045923535"),
        ("(.. \"a\" (getClass))", "java.lang.String"),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
    // Zero-arg misses read field-first even for real members
    // (the reflector tries fields before methods).
    assert_eq!(
        uncaught(&mut eval, "(.. \"a\" (equals))"),
        "java.lang.IllegalArgumentException | No matching field found: equals for class java.lang.String"
    );
    assert_eq!(
        uncaught(&mut eval, "(.. \"a\" (equals \"x\" \"y\"))"),
        "java.lang.IllegalArgumentException | No matching method equals found taking 2 args for class java.lang.String"
    );
    // `hashCode` refuses infinite seqs like `hash` does (no oracle
    // rows — the `hash-combine` coverage-pin shape): unbounded
    // inputs fail before realizing, nested ones after.
    for src in [
        "(.. (repeat 1) (hashCode))",
        "(.. (map identity [(repeat 1)]) (hashCode))",
    ] {
        assert_eq!(
            uncaught(&mut eval, src),
            "java.lang.UnsupportedOperationException | ",
            "{src}"
        );
    }
}

// m-eq-entry-vec/record-map/lazy-list/range-vec/lazy-vec/cons-vec/
// set-sorted/map-sorted/record-record/record-diff/deftype-same/
// deftype-diff/nan/negzero/bigdec-scale/ratio/record-diff-type/
// map-record/record-struct: Java collection semantics — the tower
// rule, the record-content rule, and `=` otherwise.
#[test]
fn surface_equals_expansions() {
    let mut eval = boot();
    let cases = [
        ("(.. (first {:a 1}) (equals [:a 1]))", "true"),
        (
            "(do (defrecord QR [x]) (.. (QR. 1) (equals {:x 1})))",
            "true",
        ),
        ("(.. (map inc [1]) (equals '(2)))", "true"),
        ("(.. (range 2) (equals [0 1]))", "true"),
        ("(.. (map inc [1]) (equals [2]))", "true"),
        ("(.. (cons 1 '(2)) (equals [1 2]))", "true"),
        ("(.. #{1} (equals (sorted-set 1)))", "true"),
        ("(.. {:a 1} (equals (sorted-map :a 1)))", "true"),
        (
            "(do (defrecord QS [x]) (.. (QS. 1) (equals (QS. 1))))",
            "true",
        ),
        (
            "(do (defrecord QT [x]) (.. (QT. 1) (equals (QT. 2))))",
            "false",
        ),
        (
            "(do (deftype QD [x]) (let [i (QD. 1)] (.. i (equals i))))",
            "true",
        ),
        (
            "(do (deftype QE [x]) (.. (QE. 1) (equals (QE. 1))))",
            "false",
        ),
        ("(.. ##NaN (equals ##NaN))", "true"),
        ("(.. 0.0 (equals -0.0))", "false"),
        ("(.. 1.5M (equals 1.50M))", "false"),
        ("(.. 1/3 (equals 2/6))", "true"),
        ("(.. (bigint 1) (equals (bigint 1)))", "true"),
        ("(do (defrecord QE1 [x]) (.. (QE1. 1) (equals 1)))", "false"),
        // A record against a non-tower non-map is simply unequal
        // (rule 2's `else false` — the tower rule never sees it).
        (
            "(do (defrecord QE4 [x]) (.. (QE4. 1) (equals \"x\")))",
            "false",
        ),
        (
            "(do (defrecord QE2 [x]) (deftype QD3 [x]) (.. (QE2. 1) (equals (QD3. 1))))",
            "false",
        ),
        (
            "(do (defrecord QRa [x]) (defrecord QRb [x]) (.. (QRa. 1) (equals (QRb. 1))))",
            "true",
        ),
        (
            "(do (defrecord QRc [x]) (.. {:x 1} (equals (QRc. 1))))",
            "true",
        ),
        (
            "(do (defrecord QRd [x]) (defstruct qse :x) (.. (QRd. 1) (equals (struct qse 1))))",
            "true",
        ),
        // Universals shadow host members (§1.10): the custom
        // `equals` never runs — the surface answers identity
        // `=` (not `:custom`).
        (
            "(do (definterface IEq (equals [x])) (deftype CEq [x] IEq (equals [this o] :custom)) (let [i (CEq. 1)] [(.. i (equals i)) (.. i (equals (CEq. 1)))]))",
            "[true false]",
        ),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
}

// m-cls-getname/simple/simple-nested/simple-fn/super/super-iface/
// super-object/ifaces/ifaces-order/isiface-t/isiface-f/isarray/
// isinstance-t/isinstance-f/isinstance-nil/assign-t/assign-f/
// assign-iface/assign-nonclass/assign-nil/cast-ok/cast-miss/
// tostring/eq/eq-f/getclass/miss: the `Class` reflection members.
#[test]
fn surface_class_members() {
    let mut eval = boot();
    run(
        &mut eval,
        "(import 'java.lang.String 'java.lang.Long 'java.lang.Object 'java.lang.Comparable)",
    );
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (getName))"),
        "\"java.lang.String\""
    );
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (getSimpleName))"),
        "\"String\""
    );
    assert_eq!(
        run(&mut eval, "(.. (class (first {:a 1})) (getSimpleName))"),
        "\"MapEntry\""
    );
    assert_eq!(
        normctr(&run(&mut eval, "(.. (class (fn [x] x)) (getSimpleName))")),
        "\"user$evalN$fn__N\""
    );
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (getSuperclass))"),
        "java.lang.Object"
    );
    assert_eq!(run(&mut eval, "(.. Comparable (getSuperclass))"), "nil");
    // m-cls-super-object: `(Object.)` cannot construct (§1.8), so
    // the `Object` class arrives via its import.
    assert_eq!(run(&mut eval, "(.. Object (getSuperclass))"), "nil");
    assert_eq!(
        run(
            &mut eval,
            "(vec (sort (map #(.getName ^Class %) (.. (class \"a\") (getInterfaces)))))"
        ),
        "[\"java.io.Serializable\" \"java.lang.CharSequence\" \"java.lang.Comparable\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(vec (map #(.getName ^Class %) (.. (class \"a\") (getInterfaces))))"
        ),
        "[\"java.io.Serializable\" \"java.lang.Comparable\" \"java.lang.CharSequence\" \"java.lang.constant.Constable\" \"java.lang.constant.ConstantDesc\"]"
    );
    assert_eq!(run(&mut eval, "(.. Comparable (isInterface))"), "true");
    assert_eq!(run(&mut eval, "(.. (class \"a\") (isInterface))"), "false");
    assert_eq!(run(&mut eval, "(.. (class \"a\") (isArray))"), "false");
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (isInstance \"a\"))"),
        "true"
    );
    assert_eq!(run(&mut eval, "(.. (class \"a\") (isInstance 1))"), "false");
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (isInstance nil))"),
        "false"
    );
    // m-cls-assign-t/f: same `(Object.)` adaptation as
    // `m-cls-super-object`.
    assert_eq!(
        run(&mut eval, "(.. Object (isAssignableFrom String))"),
        "true"
    );
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (isAssignableFrom Object))"),
        "false"
    );
    assert_eq!(
        run(&mut eval, "(.. Comparable (isAssignableFrom String))"),
        "true"
    );
    // m-cls-assign-nonclass: the port uses the short shape (the
    // oracle shows the module shape, §2.4).
    assert_eq!(
        uncaught(&mut eval, "(.. (class \"a\") (isAssignableFrom 1))"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to java.lang.Class"
    );
    // m-cls-assign-nil: the JVM's message is nil (the oracle prints
    // `<nil>`); the port throws the empty message.
    assert_eq!(
        uncaught(&mut eval, "(.. (class \"a\") (isAssignableFrom nil))"),
        "java.lang.NullPointerException | "
    );
    assert_eq!(run(&mut eval, "(.. (class \"a\") (cast \"a\"))"), "\"a\"");
    assert_eq!(
        uncaught(&mut eval, "(.. (class \"a\") (cast 1))"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to java.lang.String"
    );
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (toString))"),
        "\"class java.lang.String\""
    );
    assert_eq!(run(&mut eval, "(.. (class \"a\") (equals String))"), "true");
    assert_eq!(run(&mut eval, "(.. (class \"a\") (equals Long))"), "false");
    assert_eq!(
        run(&mut eval, "(.. (class \"a\") (getClass))"),
        "java.lang.Class"
    );
    // Classes miss method-shape at every arity (unlike the
    // field-first 0-arg misses on other values).
    assert_eq!(
        uncaught(&mut eval, "(.. (class \"a\") (nosuch_xyz))"),
        "java.lang.IllegalArgumentException | No matching method nosuch_xyz found taking 0 args for class java.lang.Class"
    );
}

// m-cls-symbol-target: oracle-only — the JVM reads a class-name
// symbol target as a static call; the port has no statics (an
// imported `String` target takes the instance path, `m-cls-getname`
// above).

// m-memfn-expand/expand-args/expand-hint/hint-meta/call/call-args/
// arity0: `memfn` emits the `__meth*` call (never the JVM's `.`
// form); a `^String` hint lands as `:tag` on the target.
#[test]
fn memfn_tests() {
    let mut eval = boot();
    assert_eq!(
        normboth(&run(&mut eval, "(macroexpand-1 '(memfn toString))")),
        "(fn* [targetN] (clojure.core/__meth* (quote toString) targetN))"
    );
    assert_eq!(
        normboth(&run(
            &mut eval,
            "(macroexpand-1 '(memfn substring start end))"
        )),
        "(fn* [targetN start end] (clojure.core/__meth* (quote substring) targetN start end))"
    );
    assert_eq!(
        normboth(&run(
            &mut eval,
            "(macroexpand-1 '(memfn ^String substring start))"
        )),
        "(fn* [targetN start] (clojure.core/__meth* (quote substring) targetN start))"
    );
    assert_eq!(
        run(&mut eval, "(do (def mts (memfn toString)) (mts \"a\"))"),
        "\"a\""
    );
    // m-memfn-call-args: `substring` is on-surface now (#120
    // slice 3), so the multi-arg call shape transcribes
    // through it.
    assert_eq!(
        run(
            &mut eval,
            "(do (def mss (memfn substring s e)) (mss \"abc\" 1 2))"
        ),
        "\"b\""
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (def meq (memfn equals other)) (meq \"a\" \"a\"))"
        ),
        "true"
    );
    assert_eq!(
        uncaught(&mut eval, "(macroexpand-1 '(memfn))"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/memfn"
    );
    assert_eq!(
        run(
            &mut eval,
            "(-> (macroexpand-1 '(memfn ^String substring start)) second first meta)"
        ),
        "{:tag String}"
    );
}

// ---- bean ----

// b-keys-str/empty-f/empty-t/class-val/keys-long/keys-kw/keys-vec/
// keys-map/keys-class/cls-vals/keys-iface/nil/record/lazy/missing/
// contains/count/assoc/meta, m-det-bean-keys, m-bean-cap: `bean` is
// an eager plain map (`:class` + one entry per 0-arg getter, minus
// `getClass`); the JVM re-invokes per access, the port calls once.
#[test]
fn bean_basics() {
    let mut eval = boot();
    run(
        &mut eval,
        "(import 'java.lang.String 'java.lang.Comparable)",
    );
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean \"hi\"))))"),
        "(\":blank\" \":class\" \":empty\")"
    );
    assert_eq!(run(&mut eval, "(:empty (bean \"hi\"))"), "false");
    assert_eq!(run(&mut eval, "(:empty (bean \"\"))"), "true");
    // b-bytes: oracle-only — `:bytes` needs byte arrays (S15, §2.2).
    assert_eq!(run(&mut eval, "(:class (bean \"hi\"))"), "java.lang.String");
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean 1))))"),
        "(\":class\")"
    );
    // Writers answer `:class` alone (`close`/`flush` are void
    // members, never keys, §1.11).
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean *out*))))"),
        "(\":class\")"
    );
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean :a))))"),
        "(\":class\" \":name\" \":namespace\")"
    );
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean [1]))))"),
        "(\":class\" \":empty\" \":first\" \":last\")"
    );
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean {:a 1}))))"),
        "(\":class\" \":empty\")"
    );
    // b-keys-class/iface: the 7 computable reflection keys (the
    // other 41 need a real JVM — follow-up, §2.2).
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean String))))"),
        "(\":array\" \":class\" \":interface\" \":interfaces\" \":name\" \":simpleName\" \":superclass\")"
    );
    assert_eq!(
        run(&mut eval, "(sort (map str (keys (bean Comparable))))"),
        "(\":array\" \":class\" \":interface\" \":interfaces\" \":name\" \":simpleName\" \":superclass\")"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [b (bean String)] [(:name b) (:simpleName b) (:superclass b) (:interface b) (:array b)])"
        ),
        "[\"java.lang.String\" \"String\" java.lang.Object false false]"
    );
    assert_eq!(
        uncaught(&mut eval, "(bean nil)"),
        "java.lang.NullPointerException | Cannot invoke \"Object.getClass()\" because \"x\" is null"
    );
    // Eager `bean` of an empty `List` throws at `bean` time
    // (§1.11, §2.4 — the JVM throws ITE only when `:first`/
    // `:last` is touched).
    assert_eq!(
        uncaught(&mut eval, "(bean [])"),
        "java.util.NoSuchElementException | "
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (defrecord BeanRec [x]) (sort (map str (keys (bean (BeanRec. 1))))))"
        ),
        "(\":class\" \":empty\")"
    );
    // b-lazy: getters run once, eagerly — `[1 1]`, where the JVM's
    // per-access re-invocation answers `[1 2]`. (The port reads the
    // field explicitly; the oracle's bare `c` is JVM-only magic.)
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface ICounter (getCount [])) (deftype BCnt [c] ICounter (getCount [this] (swap! (.-c this) inc) @(.-c this))) (let [b (bean (BCnt. (atom 0)))] [(:count b) (:count b)]))"
        ),
        "[1 1]"
    );
    assert_eq!(
        run(
            &mut eval,
            "[(:nosuch (bean \"hi\")) (:nosuch (bean \"hi\") :dflt)]"
        ),
        "[nil :dflt]"
    );
    assert_eq!(run(&mut eval, "(contains? (bean \"hi\") :empty)"), "true");
    assert_eq!(run(&mut eval, "(count (bean \"hi\"))"), "3");
    assert_eq!(
        run(
            &mut eval,
            "(let [m (assoc (bean \"hi\") :x 1)] [(sort (map str (keys m))) (:x m) (:empty m)])"
        ),
        "[(\":blank\" \":class\" \":empty\" \":x\") 1 false]"
    );
    assert_eq!(run(&mut eval, "(meta (bean \"hi\"))"), "nil");
    // Throwing getters fail `bean` itself (eager, §1.11).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (definterface TG (getBoom [])) (deftype TB [] TG (getBoom [this] (throw (ex-info \"boom\" {})))) (bean (TB.)))"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
    // m-det-bean-keys/m-bean-cap: HostDef 0-arg `get*` methods
    // become eagerly-called keys (JavaBeans decapitalize).
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface ICounter2 (getCount [])) (deftype BCn [c] ICounter2 (getCount [this] 42)) (sort (map str (keys (bean (BCn. nil))))))"
        ),
        "(\":class\" \":count\")"
    );
    // Proxies dispatch bean getters through the live fn-map cell
    // (S14), like `__meth*` — never the baked table.
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface IPGet (getVal [])) (:val (bean (proxy [Object IPGet] [] (getVal [] 42)))))"
        ),
        "42"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface IUrl (getURL [])) (deftype BU [] IUrl (getURL [this] \"u\")) (sort (map str (keys (bean (BU.))))))"
        ),
        "(\":URL\" \":class\")"
    );
    // b-fixed-seed-wins (advisory R3): host getters colliding with
    // the seeded fixed keys are shadowed, never called — `:class`
    // via `getClass` on every host instance, `:empty` via
    // `isEmpty` on records (JVM-inexpressible: `getClass` is
    // final, records can't override `isEmpty` — port rule
    // restoring the §2.1.19 surface≡bean identity).
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface IGC3 (getClass [])) (deftype TGC3 [] IGC3 (getClass [this] :custom)) (let [i (TGC3.)] [(:class (bean i)) (.. i (getClass))]))"
        ),
        "[user.TGC3 user.TGC3]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface IEB (isEmpty [])) (defrecord BER [x] IEB (isEmpty [this] :custom)) (:empty (bean (BER. 1))))"
        ),
        "false"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (definterface IPGC (getClass [])) (:class (bean (proxy [Object IPGC] [] (getClass [] :custom)))))"
        ),
        "user$proxy"
    );
}

// b-keys-sym/var/ns/pattern/matcher/transient/reader/future/promise/
// delay/atom/agent/volatile/exinfo/multifn/eduction/reduced/chunk/
// iteration/accessor/lazy/range/cons/subvec/entry/sortedmap/
// sortedset/struct/deftype/structdef/iface, m-fn-bean: per-kind key
// tables (the computable subset, §1.11).
#[test]
fn bean_keys() {
    let mut eval = boot();
    let one_class = [
        "(bean #'map)",
        "(bean *ns*)",
        "(bean #\"x\")",
        "(bean (re-matcher #\"x\" \"x\"))",
        "(bean (transient [1]))",
        "(bean *in*)",
        "(bean (atom 1))",
        "(bean (agent 1))",
        "(bean (volatile! 1))",
        "(bean (eduction (map inc) [1]))",
        "(bean (reduced 1))",
        "(bean (fn [x] x))",
    ];
    for src in one_class {
        assert_eq!(
            run(&mut eval, &format!("(sort (map str (keys {src})))")),
            "(\":class\")",
            "{src}"
        );
    }
    // b-keys-var: the JVM's CCE is an accidental getter; the port
    // answers `:class` (covered above).
    let cases = [
        (
            "(sort (map str (keys (bean (future 1)))))",
            "(\":class\" \":realized\")",
        ),
        (
            "(let [p (promise)] (deliver p 1) (sort (map str (keys (bean p)))))",
            "(\":class\" \":realized\")",
        ),
        (
            "(sort (map str (keys (bean (delay 1)))))",
            "(\":class\" \":realized\")",
        ),
        (
            "(sort (map str (keys (bean (ex-info \"m\" {})))))",
            "(\":cause\" \":class\" \":data\" \":localizedMessage\" \":message\")",
        ),
        // A non-`ExceptionInfo` throwable has no `:data` (and the
        // `:stackTrace`/`:suppressed` follow-up keys stay out, §2.2).
        (
            "(try (/ 1 0) (catch ArithmeticException e (sort (map str (keys (bean e))))))",
            "(\":cause\" \":class\" \":localizedMessage\" \":message\")",
        ),
        // A `get`-prefixed lowercase method is not a getter (the
        // JVM's property reflection needs the uppercase letter).
        (
            "(do (definterface IQx (getx [])) (deftype QX [x] IQx (getx [this] 1)) (sort (map str (keys (bean (QX. 1))))))",
            "(\":class\")",
        ),
        (
            "(do (defmulti qm :k) (sort (map str (keys (bean qm)))))",
            "(\":class\")",
        ),
        (
            "(let [b (chunk-buffer 2)] (chunk-append b 1) (sort (map str (keys (bean (chunk b))))))",
            "(\":class\")",
        ),
        (
            "(sort (map str (keys (bean (iteration (fn [x] (when (< x 3) [:a (inc x)])) :initk 0)))))",
            "(\":class\")",
        ),
        (
            "(do (defstruct qs :a) (sort (map str (keys (bean (accessor qs :a))))))",
            "(\":class\")",
        ),
        (
            "(sort (map str (keys (bean (map inc [1])))))",
            "(\":class\" \":empty\" \":first\" \":last\" \":realized\")",
        ),
        (
            "(sort (map str (keys (bean (range 3)))))",
            "(\":class\" \":empty\" \":first\" \":last\")",
        ),
        (
            "(sort (map str (keys (bean (cons 1 '(2))))))",
            "(\":class\" \":empty\" \":first\" \":last\")",
        ),
        (
            "(sort (map str (keys (bean (subvec [1 2 3] 0 2)))))",
            "(\":class\" \":empty\" \":first\" \":last\")",
        ),
        (
            "(sort (map str (keys (bean (first {:a 1})))))",
            "(\":class\" \":empty\" \":first\" \":key\" \":last\" \":value\")",
        ),
        (
            "(sort (map str (keys (bean (sorted-map :a 1)))))",
            "(\":class\" \":empty\")",
        ),
        (
            "(sort (map str (keys (bean (sorted-set 1)))))",
            "(\":class\" \":empty\")",
        ),
        (
            "(do (defstruct qst :a) (sort (map str (keys (bean (struct qst 1))))))",
            "(\":class\" \":empty\")",
        ),
        (
            "(do (deftype QDt [x]) (sort (map str (keys (bean (QDt. 1))))))",
            "(\":class\")",
        ),
        (
            "(do (defstruct qsd :a) (sort (map str (keys (bean qsd)))))",
            "(\":class\")",
        ),
        (
            "(do (definterface QIf (m [x])) (sort (map str (keys (bean QIf)))))",
            "(\":class\")",
        ),
        (
            "(sort (map str (keys (bean 'a))))",
            "(\":class\" \":name\" \":namespace\")",
        ),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
}

// m-deftype-field/method, m-record-field: `..` over port-defined
// types rides the existing `__field*`/`__meth*` dispatch.
#[test]
fn surface_hostdef() {
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype MPoint [x y]) (.. (MPoint. 1 2) x))"
        ),
        "1"
    );
    assert_eq!(
        run(
            &mut eval,
            "(do (deftype MM [x] Object (toString [this] \"MM!\")) (.. (MM. 1) (toString)))"
        ),
        "\"MM!\""
    );
    assert_eq!(
        run(&mut eval, "(do (defrecord MR [x]) (.. (MR. 5) x))"),
        "5"
    );
}

// m-docstring-oo: oracle-only — a static call (follow-up, §2.2).

// m-isempty-*, m-isblank-*, m-named-*, m-first-*, m-last-*,
// m-entry-*, m-realized-*: the gated members (`String`, `Named`,
// `List`, `Collection`/`Map`, `MapEntry`, `IPending`).
#[test]
fn surface_gates() {
    let mut eval = boot();
    let cases = [
        ("(.. \"\" (isEmpty))", "true"),
        ("(.. \"a\" (isEmpty))", "false"),
        ("(.. [] (isEmpty))", "true"),
        ("(.. [1] (isEmpty))", "false"),
        ("(.. {} (isEmpty))", "true"),
        ("(.. #{} (isEmpty))", "true"),
        ("(.. '(1) (isEmpty))", "false"),
        ("(.. \"  \" (isBlank))", "true"),
        ("(.. \"a\" (isBlank))", "false"),
        ("(.. \" \\t\\n\" (isBlank))", "true"),
        // `isBlank` reads `Character.isWhitespace`: NEL and
        // NBSP are non-blank, FS is blank (JVM oracle).
        ("(.. \"\\u0085\" (isBlank))", "false"),
        ("(.. \"\\u00a0\" (isBlank))", "false"),
        ("(.. \"\\u001c\" (isBlank))", "true"),
        ("(.. (first {:a 1}) (isEmpty))", "false"),
        ("(.. (map inc [1]) (isEmpty))", "false"),
        ("(.. (cons 1 nil) (isEmpty))", "false"),
        ("(.. (sorted-map :a 1) (isEmpty))", "false"),
        ("(do (defrecord QR2 [x]) (.. (QR2. 1) (isEmpty)))", "false"),
        (
            "(do (defstruct qs2 :a) (.. (struct qs2 1) (isEmpty)))",
            "false",
        ),
        ("(.. :a/b (getNamespace))", "\"a\""),
        ("(.. :a/b (getName))", "\"b\""),
        ("(.. :a (getNamespace))", "nil"),
        ("(.. 'a/b (getName))", "\"b\""),
        ("(.. 'a (getNamespace))", "nil"),
        ("(.. [1 2] (getFirst))", "1"),
        ("(.. [1 2] (getLast))", "2"),
        ("(.. '(1 2) (getFirst))", "1"),
        ("(.. (range 3) (getFirst))", "0"),
        ("(.. (subvec [1 2 3] 0 2) (getFirst))", "1"),
        ("(.. (cons 1 '(2)) (getFirst))", "1"),
        ("(.. (map inc [1]) (getFirst))", "2"),
        ("(.. (first {:a 1}) (getFirst))", ":a"),
        ("(.. (first {:a 1}) (getLast))", "1"),
        ("(.. (first {:a 1}) (getKey))", ":a"),
        ("(.. (first {:a 1}) (getValue))", "1"),
        ("(.. (delay 1) (isRealized))", "false"),
        ("(let [d (delay 1)] (force d) (.. d (isRealized)))", "true"),
        ("(.. (promise) (isRealized))", "false"),
        (
            "(let [p (promise)] (deliver p 1) (.. p (isRealized)))",
            "true",
        ),
        ("(let [f (future 1)] @f (.. f (isRealized)))", "true"),
        ("(.. (map inc [1]) (isRealized))", "false"),
        (
            "(let [s (map inc [1])] (doall s) (.. s (isRealized)))",
            "true",
        ),
        // Cycles/iterates are `IPending` and report realized (the
        // JVM's `isRealized` is unconditionally true there —
        // JVM-verified live; no oracle rows).
        ("(.. (cycle [1 2]) (isRealized))", "true"),
        ("(.. (iterate inc 1) (isRealized))", "true"),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
    // Gated members missing their gate read field-first at 0 args
    // on plain values (the reflector tries fields before methods —
    // oracle `inst-getFirst-str`, `inst-getMessage-num`); host
    // instances, descriptors, and classes keep method-shape.
    let misses = [
        (
            "(.. 1 (isEmpty))",
            "java.lang.IllegalArgumentException | No matching field found: isEmpty for class java.lang.Long",
        ),
        (
            "(do (deftype QD2 [x]) (.. (QD2. 1) (isEmpty)))",
            "java.lang.IllegalArgumentException | No matching method isEmpty found taking 0 args for class user.QD2",
        ),
        (
            "(.. (class \"a\") (isEmpty))",
            "java.lang.IllegalArgumentException | No matching method isEmpty found taking 0 args for class java.lang.Class",
        ),
        (
            "(.. #'map (getName))",
            "java.lang.IllegalArgumentException | No matching field found: getName for class clojure.lang.Var",
        ),
        (
            "(.. #'map (getNamespace))",
            "java.lang.IllegalArgumentException | No matching field found: getNamespace for class clojure.lang.Var",
        ),
        (
            "(.. \"ab\" (getFirst))",
            "java.lang.IllegalArgumentException | No matching field found: getFirst for class java.lang.String",
        ),
        (
            "(.. {:a 1} (getFirst))",
            "java.lang.IllegalArgumentException | No matching field found: getFirst for class clojure.lang.PersistentArrayMap",
        ),
        (
            "(.. (sorted-set 1) (getFirst))",
            "java.lang.IllegalArgumentException | No matching field found: getFirst for class clojure.lang.PersistentTreeSet",
        ),
        (
            "(.. 1 (isRealized))",
            "java.lang.IllegalArgumentException | No matching field found: isRealized for class java.lang.Long",
        ),
        (
            "(.. \"a\" (close))",
            "java.lang.IllegalArgumentException | No matching field found: close for class java.lang.String",
        ),
        (
            "(.. \"a\" (flush))",
            "java.lang.IllegalArgumentException | No matching field found: flush for class java.lang.String",
        ),
        (
            "(do (deftype QDd [x]) (.. QDd (isEmpty)))",
            "java.lang.IllegalArgumentException | No matching method isEmpty found taking 0 args for class user.QDd",
        ),
        (
            "(.. 1 (isBlank))",
            "java.lang.IllegalArgumentException | No matching field found: isBlank for class java.lang.Long",
        ),
        (
            "(.. \"a\" (getKey))",
            "java.lang.IllegalArgumentException | No matching field found: getKey for class java.lang.String",
        ),
        (
            "(.. \"a\" (getValue))",
            "java.lang.IllegalArgumentException | No matching field found: getValue for class java.lang.String",
        ),
        (
            "(.. \"a\" (getMessage))",
            "java.lang.IllegalArgumentException | No matching field found: getMessage for class java.lang.String",
        ),
        (
            "(.. \"a\" (getCause))",
            "java.lang.IllegalArgumentException | No matching field found: getCause for class java.lang.String",
        ),
        (
            "(.. \"a\" (getData))",
            "java.lang.IllegalArgumentException | No matching field found: getData for class java.lang.String",
        ),
    ];
    for (src, want) in misses {
        assert_eq!(uncaught(&mut eval, src), want, "{src}");
    }
    // Non-writer extensions miss the same way (counters scrubbed).
    assert_eq!(
        normctr(&uncaught(&mut eval, "(.. (fn [x] x) (close))")),
        "java.lang.IllegalArgumentException | No matching field found: close for class user$evalN$fn__N"
    );
    assert_eq!(
        normctr(&uncaught(&mut eval, "(.. (fn [x] x) (flush))")),
        "java.lang.IllegalArgumentException | No matching field found: flush for class user$evalN$fn__N"
    );
    // m-first-empty: the JVM's message is nil (the oracle prints
    // `<nil>`); the port throws the empty message.
    assert_eq!(
        uncaught(&mut eval, "(.. [] (getFirst))"),
        "java.util.NoSuchElementException | "
    );
    // `getLast` on empty throws the same (no oracle row — the
    // by-position rule covers both ends).
    assert_eq!(
        uncaught(&mut eval, "(.. [] (getLast))"),
        "java.util.NoSuchElementException | "
    );
}

// #120 slice 3: the `String` members — `length`, `charAt`,
// `substring/1,2`, `startsWith/1,2`, `endsWith`, `split/1,2`,
// `trim`, `toUpperCase`, `toLowerCase`. Oracle: the JDK
// sources (`String.java`, `Pattern.java#split`,
// `Preconditions.java#outOfBoundsMessage`) plus upstream
// `Reflector.java#boxArg` (lone overloads at every arity
// here, so `int` params truncate every `Number` and
// `String` params cast); the `split` parts come back as a
// vector (the port has no arrays, like
// `clojure.string/split`).
#[test]
fn surface_strings() {
    let mut eval = boot();
    let cases = [
        ("(.. \"abc\" (length))", "3"),
        ("(.. \"\" (length))", "0"),
        // UTF-16 units, like `count`.
        ("(.. \"😀\" (length))", "2"),
        ("(.. \"abc\" (charAt 1))", "\\b"),
        // `int` params truncate every `Number` (boxArg).
        ("(.. \"abc\" (charAt 1.9))", "\\b"),
        ("(.. \"abc\" (charAt ##NaN))", "\\a"),
        ("(.. \"abc\" (charAt 4294967297N))", "\\b"),
        ("(.. \"abc\" (charAt (biginteger 1)))", "\\b"),
        ("(.. \"abc\" (charAt 1.5M))", "\\b"),
        ("(.. \"abc\" (charAt 3/2))", "\\b"),
        // Astral halves answer the UTF-16 unit as an int (a
        // lone surrogate is no `Char`; #201 S4 — the slice-2 N5
        // U+FFFD narrowing stays for string-building paths).
        ("(.. \"😀\" (charAt 0))", "55357"),
        ("(int (.. \"𝄞x\" (charAt 0)))", "55348"),
        ("(int (.. \"𝄞x\" (charAt 1)))", "56606"),
        // The JDK `substring` doc examples.
        ("(.. \"hamburger\" (substring 4 8))", "\"urge\""),
        ("(.. \"smiles\" (substring 1 5))", "\"mile\""),
        ("(.. \"abc\" (substring 1))", "\"bc\""),
        ("(.. \"abc\" (substring 0 3))", "\"abc\""),
        ("(.. \"abc\" (substring 3))", "\"\""),
        ("(.. \"abc\" (substring 2 2))", "\"\""),
        ("(.. \"abc\" (startsWith \"a\"))", "true"),
        ("(.. \"abc\" (startsWith \"b\"))", "false"),
        ("(.. \"abc\" (startsWith \"\"))", "true"),
        ("(.. \"abc\" (startsWith \"bc\" 1))", "true"),
        ("(.. \"abc\" (startsWith \"bc\" 2))", "false"),
        ("(.. \"abc\" (startsWith \"a\" -1))", "false"),
        ("(.. \"abc\" (startsWith \"\" 3))", "true"),
        ("(.. \"abc\" (startsWith \"\" 4))", "false"),
        // Nil prefix with a negative offset is false (the JDK
        // short-circuit — no NPE).
        ("(.. \"abc\" (startsWith nil -1))", "false"),
        ("(.. \"abc\" (endsWith \"c\"))", "true"),
        ("(.. \"abc\" (endsWith \"b\"))", "false"),
        ("(.. \"abc\" (endsWith \"\"))", "true"),
        ("(.. \"abc\" (endsWith \"abc\"))", "true"),
        ("(.. \"abc\" (endsWith \"zabc\"))", "false"),
        // The JDK `split` doc examples (content through `vec` —
        // the member answers `String[]`, pinned in
        // `string_split_member_array`).
        (
            "(vec (.. \"boo:and:foo\" (split \":\")))",
            "[\"boo\" \"and\" \"foo\"]",
        ),
        (
            "(vec (.. \"boo:and:foo\" (split \"o\")))",
            "[\"b\" \"\" \":and:f\"]",
        ),
        (
            "(vec (.. \"boo:and:foo\" (split \":\" 2)))",
            "[\"boo\" \"and:foo\"]",
        ),
        (
            "(vec (.. \"boo:and:foo\" (split \":\" 5)))",
            "[\"boo\" \"and\" \"foo\"]",
        ),
        (
            "(vec (.. \"boo:and:foo\" (split \":\" -1)))",
            "[\"boo\" \"and\" \"foo\"]",
        ),
        (
            "(vec (.. \"boo:and:foo\" (split \"o\" -1)))",
            "[\"b\" \"\" \":and:f\" \"\" \"\"]",
        ),
        ("(vec (.. \"a,\" (split \",\")))", "[\"a\"]"),
        ("(vec (.. \"a,\" (split \",\" -1)))", "[\"a\" \"\"]"),
        ("(vec (.. \"abc\" (split \",\")))", "[\"abc\"]"),
        ("(vec (.. \"\" (split \",\")))", "[\"\"]"),
        ("(vec (.. \"abc\" (split \"\")))", "[\"a\" \"b\" \"c\"]"),
        ("(vec (.. \"abc\" (split \"\" 2)))", "[\"a\" \"bc\"]"),
        ("(vec (.. \"abc\" (split \"\" 1)))", "[\"abc\"]"),
        ("(.. \"  ab  \" (trim))", "\"ab\""),
        ("(.. \"\" (trim))", "\"\""),
        ("(.. \"\\t a \\n\" (trim))", "\"a\""),
        // NBSP is not `trim` space (stays).
        ("(.. \"\\u00a0\" (trim))", "\"\u{a0}\""),
        ("(.. \"abc\" (toUpperCase))", "\"ABC\""),
        ("(.. \"ABC\" (toLowerCase))", "\"abc\""),
        ("(.. \"ß\" (toUpperCase))", "\"SS\""),
        ("(.. \"Äé\" (toLowerCase))", "\"äé\""),
        ("(.. \"\" (toUpperCase))", "\"\""),
        // The single-dot spelling transcribes too.
        ("(.substring \"abc\" 1)", "\"bc\""),
        ("(.trim \"  a  \")", "\"a\""),
    ];
    for (src, want) in cases {
        assert_eq!(run(&mut eval, src), want, "{src}");
    }
    // Non-string targets miss (0-arg reads field-shape, longer
    // method-shape); host instances and classes keep
    // method-shape at 0 args for real members.
    let misses = [
        (
            "(.. 1 (length))",
            "java.lang.IllegalArgumentException | No matching field found: length for class java.lang.Long",
        ),
        (
            "(.. 1 (trim))",
            "java.lang.IllegalArgumentException | No matching field found: trim for class java.lang.Long",
        ),
        (
            "(.. 1 (toUpperCase))",
            "java.lang.IllegalArgumentException | No matching field found: toUpperCase for class java.lang.Long",
        ),
        (
            "(.. 1 (toLowerCase))",
            "java.lang.IllegalArgumentException | No matching field found: toLowerCase for class java.lang.Long",
        ),
        (
            "(do (deftype QS1 [x]) (.. (QS1. 1) (length)))",
            "java.lang.IllegalArgumentException | No matching method length found taking 0 args for class user.QS1",
        ),
        (
            "(.. (class \"a\") (trim))",
            "java.lang.IllegalArgumentException | No matching method trim found taking 0 args for class java.lang.Class",
        ),
        (
            "(.. 1 (charAt 0))",
            "java.lang.IllegalArgumentException | No matching method charAt found taking 1 args for class java.lang.Long",
        ),
        (
            "(.. 1 (split \",\"))",
            "java.lang.IllegalArgumentException | No matching method split found taking 1 args for class java.lang.Long",
        ),
        (
            "(.. 1 (substring 0))",
            "java.lang.IllegalArgumentException | No matching method substring found taking 1 args for class java.lang.Long",
        ),
        (
            "(.. 1 (startsWith \"a\"))",
            "java.lang.IllegalArgumentException | No matching method startsWith found taking 1 args for class java.lang.Long",
        ),
        (
            "(.. 1 (endsWith \"a\"))",
            "java.lang.IllegalArgumentException | No matching method endsWith found taking 1 args for class java.lang.Long",
        ),
        (
            "(.. \"a\" (charAt))",
            "java.lang.IllegalArgumentException | No matching field found: charAt for class java.lang.String",
        ),
        (
            "(.. \"a\" (split))",
            "java.lang.IllegalArgumentException | No matching field found: split for class java.lang.String",
        ),
        (
            "(.. \"a\" (startsWith))",
            "java.lang.IllegalArgumentException | No matching field found: startsWith for class java.lang.String",
        ),
        (
            "(.. \"a\" (endsWith))",
            "java.lang.IllegalArgumentException | No matching field found: endsWith for class java.lang.String",
        ),
        (
            "(.. \"a\" (trim 1))",
            "java.lang.IllegalArgumentException | No matching method trim found taking 1 args for class java.lang.String",
        ),
        (
            "(.. \"a\" (length 1))",
            "java.lang.IllegalArgumentException | No matching method length found taking 1 args for class java.lang.String",
        ),
        (
            "(.. \"a\" (toUpperCase 1))",
            "java.lang.IllegalArgumentException | No matching method toUpperCase found taking 1 args for class java.lang.String",
        ),
        (
            "(.. \"a\" (toLowerCase 1))",
            "java.lang.IllegalArgumentException | No matching method toLowerCase found taking 1 args for class java.lang.String",
        ),
        (
            "(.. \"a\" (substring 0 1 2))",
            "java.lang.IllegalArgumentException | No matching method substring found taking 3 args for class java.lang.String",
        ),
    ];
    for (src, want) in misses {
        assert_eq!(uncaught(&mut eval, src), want, "{src}");
    }
    // Bounds (the JDK `checkIndex`/`checkFromToIndex`
    // templates), boxArg coercions, and the method-body NPEs.
    let errors = [
        (
            "(.. \"abc\" (charAt 5))",
            "java.lang.StringIndexOutOfBoundsException | Index 5 out of bounds for length 3",
        ),
        (
            "(.. \"abc\" (charAt -1))",
            "java.lang.StringIndexOutOfBoundsException | Index -1 out of bounds for length 3",
        ),
        (
            "(.. \"abc\" (charAt \"x\"))",
            "java.lang.IllegalArgumentException | Unexpected param type, expected: int, given: java.lang.String",
        ),
        (
            "(.. \"abc\" (charAt \\a))",
            "java.lang.IllegalArgumentException | Unexpected param type, expected: int, given: java.lang.Character",
        ),
        (
            "(.. \"abc\" (charAt nil))",
            "java.lang.NullPointerException | Cannot invoke \"Object.getClass()\" because \"arg\" is null",
        ),
        (
            "(.. \"abc\" (substring 2 5))",
            "java.lang.StringIndexOutOfBoundsException | Range [2, 5) out of bounds for length 3",
        ),
        (
            "(.. \"abc\" (substring -1))",
            "java.lang.StringIndexOutOfBoundsException | Range [-1, 3) out of bounds for length 3",
        ),
        (
            "(.. \"abc\" (substring 2 1))",
            "java.lang.StringIndexOutOfBoundsException | Range [2, 1) out of bounds for length 3",
        ),
        (
            "(.. \"abc\" (substring 5))",
            "java.lang.StringIndexOutOfBoundsException | Range [5, 3) out of bounds for length 3",
        ),
        (
            "(.. \"abc\" (substring \"x\"))",
            "java.lang.IllegalArgumentException | Unexpected param type, expected: int, given: java.lang.String",
        ),
        (
            "(.. \"abc\" (startsWith 1))",
            "java.lang.ClassCastException | Cannot cast java.lang.Long to java.lang.String",
        ),
        (
            "(.. \"abc\" (startsWith nil))",
            "java.lang.NullPointerException | Cannot invoke \"String.length()\" because \"prefix\" is null",
        ),
        (
            "(.. \"abc\" (startsWith \"a\" \"x\"))",
            "java.lang.IllegalArgumentException | Unexpected param type, expected: int, given: java.lang.String",
        ),
        (
            "(.. \"abc\" (endsWith 1))",
            "java.lang.ClassCastException | Cannot cast java.lang.Long to java.lang.String",
        ),
        (
            "(.. \"abc\" (endsWith nil))",
            "java.lang.NullPointerException | Cannot invoke \"String.length()\" because \"suffix\" is null",
        ),
        (
            "(.. \"abc\" (split \"(\"))",
            "java.util.regex.PatternSyntaxException | regex parse error:\n    (\n    ^\nerror: unclosed group",
        ),
        (
            "(.. \"abc\" (split nil))",
            "java.lang.NullPointerException | Cannot invoke \"String.length()\" because \"regex\" is null",
        ),
        (
            "(.. \"abc\" (split 1))",
            "java.lang.ClassCastException | Cannot cast java.lang.Long to java.lang.String",
        ),
        (
            "(.. \"abc\" (split \",\" \"x\"))",
            "java.lang.IllegalArgumentException | Unexpected param type, expected: int, given: java.lang.String",
        ),
        (
            "(.. \"abc\" (split \",\" nil))",
            "java.lang.NullPointerException | Cannot invoke \"Object.getClass()\" because \"arg\" is null",
        ),
    ];
    for (src, want) in errors {
        assert_eq!(uncaught(&mut eval, src), want, "{src}");
    }
}

// t-msg/msg-nil/msg-exc/loc/cause-nil/cause-msg/cause-class,
// m-exinfo-data: the `Throwable` getters (`getData` on
// `ExceptionInfo` only).
#[test]
fn surface_throwable() {
    let mut eval = boot();
    assert_eq!(
        run(&mut eval, "(.. (ex-info \"m\" {}) (getMessage))"),
        "\"m\""
    );
    // t-msg-nil: `(RuntimeException.)` cannot construct (§1.8); a
    // nil-message `ex-info` throws the same nil.
    assert_eq!(run(&mut eval, "(.. (ex-info nil {}) (getMessage))"), "nil");
    // t-msg-exc: same adaptation through a caught divide-by-zero.
    assert_eq!(
        run(
            &mut eval,
            "(.. (try (/ 1 0) (catch Throwable t t)) (getMessage))"
        ),
        "\"Divide by zero\""
    );
    assert_eq!(
        run(&mut eval, "(.. (ex-info \"m\" {}) (getLocalizedMessage))"),
        "\"m\""
    );
    assert_eq!(run(&mut eval, "(.. (ex-info \"m\" {}) (getCause))"), "nil");
    assert_eq!(
        run(
            &mut eval,
            "(.. (.. (ex-info \"m\" {} (ex-info \"inner\" {})) (getCause)) (getMessage))"
        ),
        "\"inner\""
    );
    assert_eq!(
        run(
            &mut eval,
            "(.getName ^Class (class (.. (ex-info \"m\" {} (try (/ 1 0) (catch Throwable t t))) (getCause))))"
        ),
        "\"java.lang.ArithmeticException\""
    );
    assert_eq!(
        run(&mut eval, "(.. (ex-info \"m\" {:a 1}) (getData))"),
        "{:a 1}"
    );
}

// m-isdone-future-oo, m-isdone-promise-oo, m-reader-line-oo:
// oracle-only — excluded kind-specific getters (follow-up, §2.2).

// ---- arrays (S15 follow-up; all rows JVM-only) ----
//
// The port has no array values and `isArray` answers `false`
// unconditionally (`m-cls-isarray`); array-class emulation (lattice
// arms, `getComponentType`, `[`-names) is the S15 follow-up. Oracle
// values, for the record:
//
// a-class-obj     "[Ljava.lang.Long;"
// a-class-int     "[I"
// a-class-str     "[Ljava.lang.String;"
// a-class-2d      "[[J"
// a-bases-obj     ["java.lang.Object" "java.lang.Cloneable" "java.io.Serializable"]
// a-bases-int     ["java.lang.Object" "java.lang.Cloneable" "java.io.Serializable"]
// a-supers-int    ["java.io.Serializable" "java.lang.Cloneable" "java.lang.Object"]
// a-instance-t    true
// a-instance-f    false
// a-instance-obj  true
// a-instance-cloneable true
// a-cast-ok       [2]
// a-cast-miss     CCE "Cannot cast [J to [I" (short shape)
// a-class-array?  true
// a-str           "class [I"
// a-pr            "int/1"
// a-isarray       true
// a-component     "int"

#[test]
fn str_subsequence_201() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(.subSequence \"abc\" 0 2)"), "\"ab\"");
    assert_eq!(
        uncaught(&mut eval, "(.subSequence \"abc\" 0 9)"),
        "java.lang.StringIndexOutOfBoundsException | Range [0, 9) out of bounds for length 3"
    );
}

#[test]
fn string_builder_201() {
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(let [sb (StringBuilder. \"a\")] (.append sb \"b\") (.append sb \\c) (str sb))"
        ),
        "\"abc\""
    );
    assert_eq!(run(&mut eval, "(str (StringBuilder. 16))"), "\"\"");
    assert_eq!(run(&mut eval, "(str (StringBuilder.))"), "\"\"");
    assert_eq!(
        run(
            &mut eval,
            "(let [sb (StringBuilder.)] (.append sb nil) (str sb))"
        ),
        "\"null\""
    );
    // `append` returns the builder itself.
    assert_eq!(
        run(
            &mut eval,
            "(let [sb (StringBuilder.)] (identical? sb (.append sb \"x\")))"
        ),
        "true"
    );
    assert_eq!(
        uncaught(&mut eval, "(StringBuilder. -1)"),
        "java.lang.NegativeArraySizeException | -1"
    );
}

#[test]
fn character_is_whitespace_201() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Character/isWhitespace \\space)"), "true");
    assert_eq!(run(&mut eval, "(Character/isWhitespace \\A)"), "false");
    assert_eq!(run(&mut eval, "(Character/isWhitespace 32)"), "true");
    // The difference set vs Unicode `White_Space`: non-breaking
    // spaces are NOT Java whitespace; U+001C-001F are (via `char`
    // — the reader only takes ASCII/named char literals).
    assert_eq!(
        run(&mut eval, "(Character/isWhitespace (char 160))"),
        "false"
    );
    assert_eq!(
        run(&mut eval, "(Character/isWhitespace (char 8199))"),
        "false"
    );
    assert_eq!(
        run(&mut eval, "(Character/isWhitespace (char 8239))"),
        "false"
    );
    assert_eq!(run(&mut eval, "(Character/isWhitespace (char 28))"), "true");
    // NEL is `White_Space` but not Java whitespace (JVM oracle;
    // `str/trim` keeps it — #201 S6).
    assert_eq!(
        run(&mut eval, "(Character/isWhitespace (char 133))"),
        "false"
    );
    assert_eq!(run(&mut eval, "(Character/isWhitespace 1114112)"), "false");
}

#[test]
fn lpv_create_owning_201() {
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(clojure.lang.LazilyPersistentVector/createOwning [\"x\" \"y\"])"
        ),
        "[\"x\" \"y\"]"
    );
    // Arrays snapshot into an owned vector (JVM `.split`
    // answers `String[]`); the class reads `PersistentVector`
    // on both shapes (JVM oracle).
    assert_eq!(
        run(
            &mut eval,
            "(clojure.lang.LazilyPersistentVector/createOwning (into-array Object [\"a\" \"b\"]))"
        ),
        "[\"a\" \"b\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [a (into-array Object [\"a\" \"b\"]) b a] (clojure.lang.LazilyPersistentVector/createOwning a))"
        ),
        "[\"a\" \"b\"]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(class (clojure.lang.LazilyPersistentVector/createOwning (into-array Object [])))"
        ),
        "clojure.lang.PersistentVector"
    );
    // A non-vector arg misses the member (uniform no-method).
    assert_eq!(
        uncaught(
            &mut eval,
            "(clojure.lang.LazilyPersistentVector/createOwning :kw)"
        ),
        "java.lang.IllegalArgumentException | No matching method createOwning found taking 1 args for class clojure.lang.LazilyPersistentVector"
    );
}

#[test]
fn number_parse_math_statics_201() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Long/parseLong \"42\")"), "42");
    assert_eq!(run(&mut eval, "(Integer/parseInt \"-7\")"), "-7");
    assert_eq!(run(&mut eval, "(Double/parseDouble \"1.5\")"), "1.5");
    assert_eq!(
        uncaught(&mut eval, "(Long/parseLong \"4x\")"),
        "java.lang.NumberFormatException | For input string: \"4x\""
    );
    assert_eq!(
        uncaught(&mut eval, "(Integer/parseInt \"9999999999\")"),
        "java.lang.NumberFormatException | For input string: \"9999999999\""
    );
    assert_eq!(run(&mut eval, "(Math/abs -3)"), "3");
    assert_eq!(run(&mut eval, "(Math/abs -2.5)"), "2.5");
    assert_eq!(run(&mut eval, "(Math/sqrt 16.0)"), "4.0");
    assert_eq!(run(&mut eval, "(Math/ceil 2.1)"), "3.0");
}

#[test]
fn pattern_split_member_201() {
    let mut eval = boot();
    // JVM `Pattern.split` answers `String[]` (content pinned
    // through `vec`, shape through the array fns).
    assert_eq!(
        run(&mut eval, "(vec (.split #\"\\s+\" \"a b  c\"))"),
        "[\"a\" \"b\" \"c\"]"
    );
    assert_eq!(
        run(&mut eval, "(vec (.split #\",\" \"a,b,\"))"),
        "[\"a\" \"b\"]"
    );
    assert_eq!(
        run(&mut eval, "(vec (.split #\",\" \"a,b,\" -1))"),
        "[\"a\" \"b\" \"\"]"
    );
    assert_eq!(
        run(&mut eval, "(vec (.split #\",\" \"a,b,c\" 2))"),
        "[\"a\" \"b,c\"]"
    );
    assert_eq!(
        run(&mut eval, "(class (.split #\",\" \"a,b,\"))"),
        "[Ljava.lang.String;"
    );
    assert_eq!(run(&mut eval, "(aget (.split #\",\" \"a,b,\") 1)"), "\"b\"");
    assert_eq!(run(&mut eval, "(alength (.split #\",\" \"a,b,\"))"), "2");
}

#[test]
fn string_split_member_array() {
    let mut eval = boot();
    // JVM `String.split` answers `String[]`, not a vector.
    assert_eq!(
        run(&mut eval, "(class (.split \"a,b,\" \",\"))"),
        "[Ljava.lang.String;"
    );
    assert_eq!(
        run(&mut eval, "(vec (.split \"a,b,\" \",\"))"),
        "[\"a\" \"b\"]"
    );
    assert_eq!(
        run(&mut eval, "(vec (.split \"a,b,\" \",\" -1))"),
        "[\"a\" \"b\" \"\"]"
    );
    assert_eq!(run(&mut eval, "(aget (.split \"a,b\" \",\") 1)"), "\"b\"");
    assert_eq!(run(&mut eval, "(count (.split \"a,b\" \",\"))"), "2");
    assert_eq!(run(&mut eval, "(alength (.split \"a,b\" \",\"))"), "2");
    assert_eq!(
        run(&mut eval, "(seq (.split \"a,b\" \",\"))"),
        "(\"a\" \"b\")"
    );
}

#[test]
fn static_field_reads_201() {
    let mut eval = boot();
    assert_eq!(run(&mut eval, "Long/MIN_VALUE"), "-9223372036854775808");
    assert_eq!(run(&mut eval, "Long/MAX_VALUE"), "9223372036854775807");
    assert_eq!(run(&mut eval, "Integer/MIN_VALUE"), "-2147483648");
    assert_eq!(run(&mut eval, "Integer/MAX_VALUE"), "2147483647");
    assert_eq!(run(&mut eval, "Double/POSITIVE_INFINITY"), "##Inf");
    assert_eq!(run(&mut eval, "Double/NEGATIVE_INFINITY"), "##-Inf");
    assert_eq!(run(&mut eval, "Double/NaN"), "##NaN");
    assert_eq!(run(&mut eval, "Math/PI"), "3.141592653589793");
    assert_eq!(run(&mut eval, "Math/E"), "2.718281828459045");
    assert_eq!(run(&mut eval, "(int Character/MAX_VALUE)"), "65535");
    assert_eq!(run(&mut eval, "Boolean/TRUE"), "true");
    assert_eq!(run(&mut eval, "Boolean/FALSE"), "false");
    assert_eq!(run(&mut eval, "Short/MIN_VALUE"), "-32768");
    assert_eq!(run(&mut eval, "Short/MAX_VALUE"), "32767");
    assert_eq!(run(&mut eval, "Byte/MIN_VALUE"), "-128");
    assert_eq!(run(&mut eval, "Byte/MAX_VALUE"), "127");
    // JDK oracle: MIN_VALUE is the subnormal minimum (the old pin held
    // MIN_NORMAL). It remains a Float, and Float uses its own
    // single-precision rendering.
    assert_eq!(
        run(&mut eval, "(= Float/MIN_VALUE 1.401298464324817E-45)"),
        "true"
    );
    assert_eq!(
        run(&mut eval, "(= Double/MIN_VALUE 4.9406564584124654E-324)"),
        "true"
    );
    assert_eq!(run(&mut eval, "(class Float/MIN_VALUE)"), "java.lang.Float");
    assert_eq!(run(&mut eval, "Float/MIN_VALUE"), "1.4E-45");
    assert_eq!(run(&mut eval, "Float/MAX_VALUE"), "3.4028235E38");
    assert_eq!(run(&mut eval, "Float/POSITIVE_INFINITY"), "##Inf");
    assert_eq!(run(&mut eval, "Float/NEGATIVE_INFINITY"), "##-Inf");
    assert_eq!(run(&mut eval, "Float/NaN"), "##NaN");
    // Fully-qualified spelling resolves the same field.
    assert_eq!(
        run(&mut eval, "java.lang.Long/MAX_VALUE"),
        "9223372036854775807"
    );
    // Known class + unknown field keeps the JVM shape (oracle:
    // IAE "no matches found for static method FOO in class
    // java.lang.Long", not a CompilerException wrapper).
    assert_eq!(
        compile_err(&mut eval, "Long/FOO"),
        "java.lang.IllegalArgumentException | Error - no matches found for static method FOO in class java.lang.Long"
    );
    // Every class's miss arm reads the same shape.
    for (spelling, fqn) in [
        ("Integer/FOO", "java.lang.Integer"),
        ("Short/FOO", "java.lang.Short"),
        ("Byte/FOO", "java.lang.Byte"),
        ("Double/FOO", "java.lang.Double"),
        ("Float/FOO", "java.lang.Float"),
        ("Character/FOO", "java.lang.Character"),
        ("Boolean/FOO", "java.lang.Boolean"),
        ("Math/FOO", "java.lang.Math"),
        ("java.util.Locale/FOO", "java.util.Locale"),
        (
            "clojure.lang.PersistentQueue/FOO",
            "clojure.lang.PersistentQueue",
        ),
    ] {
        assert_eq!(
            compile_err(&mut eval, spelling),
            format!(
                "java.lang.IllegalArgumentException | Error - no matches found for static method FOO in class {fqn}"
            )
        );
    }
}

#[test]
fn static_unknown_member_201() {
    // Unknown members skip the compile-time arity table and miss
    // at runtime with the uniform no-method shape.
    let mut eval = boot();
    for (spelling, fqn) in [
        ("(Long/bogus 1)", "java.lang.Long"),
        ("(Integer/bogus 1)", "java.lang.Integer"),
        ("(Double/bogus 1)", "java.lang.Double"),
        ("(Character/bogus 1)", "java.lang.Character"),
        ("(Math/bogus 1)", "java.lang.Math"),
        ("(Class/bogus 1)", "java.lang.Class"),
        (
            "(clojure.lang.LazilyPersistentVector/bogus 1)",
            "clojure.lang.LazilyPersistentVector",
        ),
    ] {
        assert_eq!(
            uncaught(&mut eval, spelling),
            format!(
                "java.lang.IllegalArgumentException | No matching method bogus found taking 1 args for class {fqn}"
            )
        );
    }
}

#[test]
fn static_parse_edges_201() {
    // Nil parses as the literal `null` (NFE, like the JDK);
    // non-strings miss the `String` param (CCE).
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(Long/parseLong nil)"),
        "java.lang.NumberFormatException | For input string: \"null\""
    );
    assert_eq!(
        uncaught(&mut eval, "(Long/parseLong 5)"),
        cce_bootstrap("java.lang.Long", "java.lang.String")
    );
    assert_eq!(
        uncaught(&mut eval, "(Integer/parseInt nil)"),
        "java.lang.NumberFormatException | For input string: \"null\""
    );
    assert_eq!(
        uncaught(&mut eval, "(Integer/parseInt 5)"),
        cce_bootstrap("java.lang.Long", "java.lang.String")
    );
    assert_eq!(
        uncaught(&mut eval, "(Double/parseDouble nil)"),
        "java.lang.NumberFormatException | For input string: \"null\""
    );
    assert_eq!(
        uncaught(&mut eval, "(Double/parseDouble 5)"),
        cce_bootstrap("java.lang.Long", "java.lang.String")
    );
}

#[test]
fn static_long_arg_kinds_201() {
    // `remainderUnsigned` coerces every `Number` (truncating),
    // nil NPEs on the primitive, the rest miss the param.
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Long/remainderUnsigned 7.9 3)"), "1");
    assert_eq!(run(&mut eval, "(Long/remainderUnsigned 7N 3)"), "1");
    assert_eq!(run(&mut eval, "(Long/remainderUnsigned 7/2 3)"), "0");
    assert_eq!(run(&mut eval, "(Long/remainderUnsigned 7.9M 3)"), "1");
    assert_eq!(
        uncaught(&mut eval, "(Long/remainderUnsigned nil 3)"),
        "java.lang.NullPointerException | Cannot invoke \"Object.getClass()\" because \"arg\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(Long/remainderUnsigned \"x\" 3)"),
        "java.lang.IllegalArgumentException | Unexpected param type, expected: long, given: java.lang.String"
    );
}

#[test]
fn static_math_arg_kinds_201() {
    // `Math/*` widens ratios/bigints/bigdecimals through f64;
    // nil NPEs with the member in the message, the rest CCE.
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Math/sqrt 4/9)"), "0.6666666666666666");
    assert_eq!(run(&mut eval, "(Math/sqrt 4N)"), "2.0");
    assert_eq!(run(&mut eval, "(Math/sqrt 4.0M)"), "2.0");
    assert_eq!(
        uncaught(&mut eval, "(Math/sqrt nil)"),
        "java.lang.NullPointerException | Cannot invoke \"java.lang.Math.sqrt(double)\" because the argument is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(Math/sqrt \"x\")"),
        cce_bootstrap("java.lang.String", "java.lang.Double")
    );
}

#[test]
fn static_character_edges_201() {
    // Non-char/code-point args miss the `Character` param (CCE).
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(Character/isWhitespace \"x\")"),
        cce_bootstrap("java.lang.String", "java.lang.Character")
    );
    assert_eq!(
        uncaught(&mut eval, "(Character/isLetterOrDigit \"x\")"),
        cce_bootstrap("java.lang.String", "java.lang.Character")
    );
    assert_eq!(
        uncaught(&mut eval, "(Character/isLowerCase \"x\")"),
        cce_bootstrap("java.lang.String", "java.lang.Character")
    );
    assert_eq!(
        uncaught(&mut eval, "(Character/isUpperCase \"x\")"),
        cce_bootstrap("java.lang.String", "java.lang.Character")
    );
    assert_eq!(
        uncaught(&mut eval, "(Character/digit \"x\" 10)"),
        cce_bootstrap("java.lang.String", "java.lang.Character")
    );
    assert_eq!(run(&mut eval, "(Character/digit \\a 16)"), "10");
}

#[test]
fn gated_member_edges_201() {
    // `indexOf` needles: ints and chars are code points,
    // out-of-range ints read -1, the rest miss the gate.
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(.indexOf \"abc\" 98)"), "1");
    assert_eq!(run(&mut eval, "(.indexOf \"abc\" \\b)"), "1");
    assert_eq!(run(&mut eval, "(.indexOf \"abc\" -1)"), "-1");
    assert_eq!(
        uncaught(&mut eval, "(.indexOf \"abc\" :kw)"),
        "java.lang.IllegalArgumentException | No matching method indexOf found taking 1 args for class java.lang.String"
    );
    assert_eq!(
        uncaught(&mut eval, "(.indexOf :kw \"x\")"),
        "java.lang.IllegalArgumentException | No matching method indexOf found taking 1 args for class clojure.lang.Keyword"
    );
    // List targets find like vectors; a comparison that throws
    // propagates (vector and list targets).
    assert_eq!(run(&mut eval, "(.indexOf '(a b c) 'b)"), "1");
    assert_eq!(
        uncaught(
            &mut eval,
            "(.indexOf [(map (fn [_] (throw (ex-info \"boom\" {}))) [1])] '(1))"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(.indexOf (list (map (fn [_] (throw (ex-info \"boom\" {}))) [1])) '(1))"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
    // A non-string replacement falls past the matcher gate.
    assert_eq!(
        uncaught(&mut eval, "(.replaceAll (re-matcher #\"a\" \"a\") 5)"),
        "java.lang.IllegalArgumentException | No matching method replaceAll found taking 1 args for class java.util.regex.Matcher"
    );
    // `append` renders other values through `str` (a throwing
    // render propagates); non-builders miss the gate.
    assert_eq!(
        run(&mut eval, "(str (.append (StringBuilder.) 42))"),
        "\"42\""
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(.append (StringBuilder.) (map (fn [_] (throw (ex-info \"boom\" {}))) [1]))"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
    assert_eq!(
        uncaught(&mut eval, "(.append \"s\" \"x\")"),
        "java.lang.IllegalArgumentException | No matching method append found taking 1 args for class java.lang.String"
    );
    // `Pattern/split`: nil input NPEs, bad text/limit args miss.
    assert_eq!(
        uncaught(&mut eval, "(.split #\"a\" nil)"),
        "java.lang.NullPointerException | Cannot invoke \"java.lang.CharSequence.length()\" because \"input\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(.split #\"a\" 5)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to java.lang.String"
    );
    assert_eq!(
        uncaught(&mut eval, "(.split #\"a\" \"abc\" \"x\")"),
        "java.lang.IllegalArgumentException | Unexpected param type, expected: int, given: java.lang.String"
    );
    // `String/format`: the locale and the args array both cast.
    assert_eq!(
        uncaught(
            &mut eval,
            "(String/format 5 \"%.6f\" (into-array Object [(double 1)]))"
        ),
        cce_bootstrap("java.lang.Long", "java.util.Locale")
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(String/format java.util.Locale/US \"%s\" [\"n\"])"
        ),
        "java.lang.ClassCastException | class clojure.lang.PersistentVector cannot be cast to class [Ljava.lang.Object; (clojure.lang.PersistentVector is in unnamed module of loader 'app'; [Ljava.lang.Object; is in module java.base of loader 'bootstrap')"
    );
}

#[test]
fn locale_builder_values_201() {
    // Locales and builders print/compare/hash through the
    // extension trait (`pr` shows the `#object[...]` display;
    // `re-find` pins it without the identity bits).
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(re-find #\"en_US\" (pr-str java.util.Locale/US))"
        ),
        "\"en_US\""
    );
    assert_eq!(
        run(&mut eval, "(= java.util.Locale/US java.util.Locale/US)"),
        "true"
    );
    assert_eq!(
        run(
            &mut eval,
            "(= (hash java.util.Locale/US) (hash java.util.Locale/US))"
        ),
        "true"
    );
    assert_eq!(
        run(&mut eval, "(.getName (type java.util.Locale/US))"),
        "\"java.util.Locale\""
    );
    assert_eq!(
        run(
            &mut eval,
            "(re-find #\"StringBuilder\" (pr-str (StringBuilder.)))"
        ),
        "\"StringBuilder\""
    );
    assert_eq!(
        run(&mut eval, "(= (StringBuilder.) (StringBuilder.))"),
        "false"
    );
    assert_eq!(
        run(&mut eval, "(.getName (type (StringBuilder. \"hi\")))"),
        "\"java.lang.StringBuilder\""
    );
}

#[test]
fn string_builder_ctors_201() {
    // Nil is ambiguous (`(String)` vs `(CharSequence)`); anything
    // else non-string/non-int, or a wrong arity, misses.
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(StringBuilder. nil)"),
        "java.lang.IllegalArgumentException | More than one matching method found: java.lang.StringBuilder"
    );
    assert_eq!(
        uncaught(&mut eval, "(StringBuilder. :kw)"),
        "java.lang.IllegalArgumentException | No matching ctor found for class java.lang.StringBuilder"
    );
    assert_eq!(
        uncaught(&mut eval, "(clojure.core/__new* 'StringBuilder 1 2)"),
        "java.lang.IllegalArgumentException | No matching ctor found for class java.lang.StringBuilder"
    );
}

#[test]
fn character_digit_201() {
    // `Character/digit` 2-arg (the cantor_expansion/gray_code
    // recipes map it over tokens): values convert, non-digits
    // and out-of-range radixes read -1 (JVM oracle).
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Character/digit \\a 36)"), "10");
    assert_eq!(run(&mut eval, "(Character/digit \\0 10)"), "0");
    assert_eq!(run(&mut eval, "(Character/digit \\F 16)"), "15");
    assert_eq!(run(&mut eval, "(Character/digit \\a 1)"), "-1");
    assert_eq!(run(&mut eval, "(Character/digit \\a 37)"), "-1");
    assert_eq!(run(&mut eval, "(Character/digit \\$ 10)"), "-1");
    assert_eq!(run(&mut eval, "(Character/digit 97 36)"), "10");
}

#[test]
fn matcher_replace_all_201() {
    // `Matcher.replaceAll` 1-arg (verbatim `string.clj`
    // `replace` over patterns lowers here): every match goes,
    // `$g` refs expand, in-flight `find` state resets. Nil is
    // ambiguous (String vs Function overloads — JVM oracle).
    let mut eval = boot();
    assert_eq!(
        run(
            &mut eval,
            "(.replaceAll (re-matcher #\"a+\" \"xaax\") \"[$0]\")"
        ),
        "\"x[aa]x\""
    );
    // Bare `eval` needs the driver's `with-bindings` frame for
    // the require (upstream `string.clj:46` `set!`s
    // `*warn-on-reflection*`).
    run(
        &mut eval,
        "(binding [*warn-on-reflection* *warn-on-reflection*] (require '[clojure.string :as str]))",
    );
    assert_eq!(
        run(&mut eval, "(str/replace \"aaa\" #\"a\" \"b\")"),
        "\"bbb\""
    );
    assert_eq!(
        uncaught(&mut eval, "(.replaceAll (re-matcher #\"a\" \"a\") nil)"),
        "java.lang.IllegalArgumentException | More than one matching method found: replaceAll"
    );
}

#[test]
fn long_remainder_unsigned_201() {
    // `Long/remainderUnsigned` 2-arg (9 recipes hash with it):
    // unsigned arithmetic over the bit patterns, `/ by zero`
    // on a zero divisor (JVM oracle).
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Long/remainderUnsigned -1 3)"), "0");
    assert_eq!(run(&mut eval, "(Long/remainderUnsigned 7 3)"), "1");
    assert_eq!(
        run(&mut eval, "(Long/remainderUnsigned -9223372036854775808 3)"),
        "2"
    );
    assert_eq!(
        uncaught(&mut eval, "(Long/remainderUnsigned 5 0)"),
        "java.lang.ArithmeticException | / by zero"
    );
}

#[test]
fn indexof_201() {
    // `indexOf` 1-arg over strings (UTF-16 offsets, like the
    // JDK) and over vectors/lists (first `.equals` slot); -1
    // absent (the left_recursion_elim/variable_elimination
    // recipes).
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(.indexOf \"abc=def\" \"=\")"), "3");
    assert_eq!(run(&mut eval, "(.indexOf \"abc\" \"z\")"), "-1");
    assert_eq!(run(&mut eval, "(.indexOf \"abc\" \"\")"), "0");
    assert_eq!(run(&mut eval, "(.indexOf [10 20 30] 20)"), "1");
    assert_eq!(run(&mut eval, "(.indexOf '(a b c) 'd)"), "-1");
    assert_eq!(run(&mut eval, "(.indexOf [:x :y] :y)"), "1");
}

#[test]
fn locale_string_format_201() {
    // `Locale/US` plus `String/format` 3-arg (44 recipes pin
    // the locale explicitly): the shared `format` engine
    // renders (`.` decimals, like `Formatter` under `US`).
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(str java.util.Locale/US)"), "\"en_US\"");
    assert_eq!(
        run(
            &mut eval,
            "(String/format java.util.Locale/US \"%.6f\" (into-array Object [(double 3.14159265358979)]))"
        ),
        "\"3.141593\""
    );
    assert_eq!(
        run(
            &mut eval,
            "(String/format java.util.Locale/US \"%s=%d\" (to-array [\"n\" 7]))"
        ),
        "\"n=7\""
    );
}

#[test]
fn math_log_exp_pow_201() {
    // `Math/log`, `Math/exp`, `Math/pow` (finance/ml recipes
    // call them): plain double math.
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Math/log 10)"), "2.302585092994046");
    assert_eq!(run(&mut eval, "(Math/exp 1)"), "2.718281828459045");
    assert_eq!(run(&mut eval, "(Math/pow 2 10)"), "1024.0");
}

#[test]
fn static_pow_fast_path_277() {
    // `(Math/pow x y)` over doubles skips the static dispatch;
    // everything else runs the ordinary call (coercions, errors,
    // redefinition all intact).
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Math/pow 2.0 3.0)"), "8.0");
    assert_eq!(run(&mut eval, "(Math/pow 9.0 0.5)"), "3.0");
    assert_eq!(run(&mut eval, "(Math/pow 2.0 -1.0)"), "0.5");
    assert_eq!(run(&mut eval, "(let [x 2.0 y 3.0] (Math/pow x y))"), "8.0");
    assert_eq!(run(&mut eval, "(Math/pow 2 3)"), "8.0");
    assert_eq!(run(&mut eval, "(Math/pow 2 3.0)"), "8.0");
    assert_eq!(
        uncaught(&mut eval, "(Math/pow nil 1.0)"),
        "java.lang.NullPointerException | Cannot invoke \"java.lang.Math.pow(double)\" because the argument is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(Math/pow \"a\" 1.0)"),
        cce_bootstrap("java.lang.String", "java.lang.Double")
    );
    assert_eq!(
        uncaught(
            &mut eval,
            "(clojure.core/__static* \"java.lang.Math\" \"pow\")"
        ),
        "java.lang.IllegalArgumentException | No matching method pow found taking 0 args for class java.lang.Math"
    );
    assert_eq!(
        run(
            &mut eval,
            "(with-redefs [clojure.core/__static* (fn [& _] :evil)] (Math/pow 2.0 3.0))"
        ),
        ":evil"
    );
}

#[test]
fn character_is_letter_or_digit_201() {
    // `Character/isLetterOrDigit` 1-arg: `Char` and `Int`
    // (code point) spellings.
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Character/isLetterOrDigit \\a)"), "true");
    assert_eq!(run(&mut eval, "(Character/isLetterOrDigit \\5)"), "true");
    assert_eq!(run(&mut eval, "(Character/isLetterOrDigit \\$)"), "false");
    assert_eq!(run(&mut eval, "(Character/isLetterOrDigit 97)"), "true");
}

#[test]
fn math_trig_hypot_201() {
    // The trig/hyperbolic/inverse family (`optics/*` and
    // `finance/var_es` call `sin`/`cos`, `search/backprop` calls
    // `tanh`, `bitonic_tsp` computes `hypot` over ints): plain
    // double math, values pinned to the correctly-rounded libm
    // results HotSpot prints identically.
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Math/sin 1)"), "0.8414709848078965");
    assert_eq!(run(&mut eval, "(Math/cos 1)"), "0.5403023058681398");
    assert_eq!(run(&mut eval, "(Math/tan 0)"), "0.0");
    assert_eq!(run(&mut eval, "(Math/asin 0)"), "0.0");
    assert_eq!(run(&mut eval, "(Math/acos 1)"), "0.0");
    assert_eq!(run(&mut eval, "(Math/atan 0)"), "0.0");
    assert_eq!(run(&mut eval, "(Math/sinh 0)"), "0.0");
    assert_eq!(run(&mut eval, "(Math/cosh 0)"), "1.0");
    assert_eq!(run(&mut eval, "(Math/tanh 1)"), "0.7615941559557649");
    assert_eq!(run(&mut eval, "(Math/atan2 0 1)"), "0.0");
    assert_eq!(run(&mut eval, "(Math/hypot 3 4)"), "5.0");
    assert_eq!(run(&mut eval, "(Math/hypot 1 1)"), "1.4142135623730951");
    assert_eq!(run(&mut eval, "(Math/cbrt 8)"), "2.0");
    assert_eq!(run(&mut eval, "(Math/floor 1.5)"), "1.0");
    assert_eq!(run(&mut eval, "(Math/log10 100)"), "2.0");
    assert_eq!(run(&mut eval, "(Math/round 2.5)"), "3");
    assert_eq!(run(&mut eval, "(Math/round 2.4)"), "2");
    assert_eq!(run(&mut eval, "(Math/round -2.5)"), "-2");
}

#[test]
fn character_case_201() {
    // `Character/isLowerCase` / `isUpperCase` 1-arg (`fol_unify`
    // tests vars with `isLowerCase` over `(.charAt sym 0)`):
    // `Char` and `Int` (code point) spellings.
    let mut eval = boot();
    assert_eq!(run(&mut eval, "(Character/isLowerCase \\a)"), "true");
    assert_eq!(run(&mut eval, "(Character/isLowerCase \\A)"), "false");
    assert_eq!(run(&mut eval, "(Character/isLowerCase 97)"), "true");
    assert_eq!(run(&mut eval, "(Character/isUpperCase \\A)"), "true");
    assert_eq!(run(&mut eval, "(Character/isUpperCase \\a)"), "false");
    assert_eq!(run(&mut eval, "(Character/isUpperCase 65)"), "true");
}

#[test]
fn string_optimizations_coverage() {
    let mut eval = boot();
    // Non-ASCII charAt in and out of bounds
    assert_eq!(run(&mut eval, "(.. \"é\" (charAt 0))"), "\\é");
    assert_eq!(
        uncaught(&mut eval, "(.. \"😀\" (charAt -1))"),
        "java.lang.StringIndexOutOfBoundsException | Index -1 out of bounds for length 2"
    );
    assert_eq!(
        uncaught(&mut eval, "(.. \"😀\" (charAt 5))"),
        "java.lang.StringIndexOutOfBoundsException | Index 5 out of bounds for length 2"
    );

    // Non-ASCII substring in and out of bounds
    assert_eq!(run(&mut eval, "(.. \"héllo\" (substring 1))"), "\"éllo\"");
    assert_eq!(run(&mut eval, "(.. \"héllo\" (substring 1 3))"), "\"él\"");
    assert_eq!(
        uncaught(&mut eval, "(.. \"héllo\" (substring -1 2))"),
        "java.lang.StringIndexOutOfBoundsException | Range [-1, 2) out of bounds for length 5"
    );
    assert_eq!(
        uncaught(&mut eval, "(.. \"héllo\" (substring 3 1))"),
        "java.lang.StringIndexOutOfBoundsException | Range [3, 1) out of bounds for length 5"
    );
    assert_eq!(
        uncaught(&mut eval, "(.. \"héllo\" (substring 2 10))"),
        "java.lang.StringIndexOutOfBoundsException | Range [2, 10) out of bounds for length 5"
    );

    // indexOf edges
    assert_eq!(run(&mut eval, "(.indexOf \"abc\" \"b\" 10)"), "-1");
    assert_eq!(run(&mut eval, "(.indexOf \"abc\" \"\" 1)"), "1");
    assert_eq!(run(&mut eval, "(.indexOf \"héllo\" \"é\")"), "1");
    assert_eq!(run(&mut eval, "(.indexOf \"hello\" \"é\")"), "-1");
    assert_eq!(run(&mut eval, "(.indexOf \"héllo\" \"\" 1)"), "1");
    assert_eq!(run(&mut eval, "(.indexOf \"héllo\" \"é\" 10)"), "-1");

    // lastIndexOf edges
    assert_eq!(run(&mut eval, "(.lastIndexOf \"a\" \"abc\")"), "-1");
    assert_eq!(run(&mut eval, "(.lastIndexOf \"héllo\" \"é\")"), "1");
    assert_eq!(run(&mut eval, "(.lastIndexOf \"hello\" \"é\")"), "-1");
    assert_eq!(run(&mut eval, "(.lastIndexOf \"héllo\" \"é\" -1)"), "-1");
    assert_eq!(run(&mut eval, "(.lastIndexOf \"héllo\" \"\")"), "5");

    // parse_long_str with Unicode digits
    assert_eq!(run(&mut eval, "(Long/parseLong \"١٢\")"), "12");
    assert_eq!(run(&mut eval, "(Long/parseLong \"-١٢\")"), "-12");
    assert_eq!(run(&mut eval, "(Long/parseLong \"+١٢\")"), "12");
    assert_eq!(run(&mut eval, "(Long/parseLong \"١2\")"), "12");
    assert_eq!(
        uncaught(&mut eval, "(Long/parseLong \"-\")"),
        "java.lang.NumberFormatException | For input string: \"-\""
    );
    assert_eq!(
        uncaught(&mut eval, "(Long/parseLong \"+\")"),
        "java.lang.NumberFormatException | For input string: \"+\""
    );

    // collect_direct for Array
    assert_eq!(
        run(&mut eval, "(vec (into-array Object [10 20 30]))"),
        "[10 20 30]"
    );
    assert_eq!(
        run(
            &mut eval,
            "(let [a (into-array Object [10 20]) b a] (vec a))"
        ),
        "[10 20]"
    );
}

/// The `.method` shorthand on a class symbol is an instance call on the
/// `Class` object (the JVM wraps the symbol in `identity`), so the `System`
/// statics that `..` reaches do not resolve there: the JVM throws, and so
/// does the port. `..` still answers them as statics.
#[test]
fn class_shorthand_misses_system_statics_like_the_jvm() {
    let mut eval = boot();
    // The JVM words the 0-arg symbol form as "No matching field found";
    // the class miss arm reads method-shape at every arity for every class
    // target (a message divergence that predates this test), so pin the
    // class, the member and the receiver rather than the wording.
    let miss = uncaught(&mut eval, "(.lineSeparator System)");
    assert!(
        miss.starts_with("java.lang.IllegalArgumentException | ")
            && miss.contains("lineSeparator")
            && miss.ends_with("for class java.lang.Class"),
        "{miss}"
    );
    assert_eq!(
        uncaught(&mut eval, "(let [o [1 2]] (.identityHashCode System o))"),
        "java.lang.IllegalArgumentException | No matching method identityHashCode found taking 1 args for class java.lang.Class"
    );
    assert_eq!(run(&mut eval, "(.. System (lineSeparator))"), "\"\\n\"");
    assert_eq!(
        run(
            &mut eval,
            "(let [o [1 2]] (= (System/identityHashCode o) (.. System (identityHashCode o))))"
        ),
        "true"
    );
}
