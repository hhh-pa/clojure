// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! S5A2 namespace vars: probe35 replay against the booted core.
//! Namespace ids are deterministic per boot (`clojure.core` is 1,
//! `user` is 2), so handle prints pin the full `#object` shape.

use clj_eval::{Evaluator, SourceError, boot};
use clj_value::{PrintOpts, Value, pr_to_string};

fn pr(v: &Value) -> String {
    pr_to_string(v, &PrintOpts::pr())
}

fn run(eval: &mut Evaluator, src: &str) -> Vec<String> {
    eval.eval_source(src)
        .unwrap()
        .iter()
        .map(|v| pr(&realized(eval, v)))
        .collect()
}

/// Realize before printing (like the JVM, whose print walks —
/// forcing errors surface here).
fn realized(eval: &mut Evaluator, v: &Value) -> Value {
    match eval.realize_deep(v) {
        Ok(v) => v,
        Err(clj_eval::Signal::Throw(t)) => panic!(
            "unexpected throw while printing: {} | {}",
            t.class.jvm_name(),
            t.message.as_deref().unwrap_or("")
        ),
        Err(other) => panic!("unexpected signal while printing: {other:?}"),
    }
}

fn run_last(eval: &mut Evaluator, src: &str) -> String {
    run(eval, src).pop().unwrap()
}

/// The `Class | message` of an uncaught throw (natives surface
/// through `SourceError::Uncaught`).
fn uncaught_chain(eval: &mut Evaluator, src: &str) -> Vec<String> {
    let Err(SourceError::Uncaught(t)) = eval.eval_source(src) else {
        panic!("expected an uncaught throw for {src}");
    };
    let mut out = Vec::new();
    let mut cur = Some(&t);
    while let Some(th) = cur {
        out.push(format!(
            "{} | {}",
            th.class.jvm_name(),
            th.message.as_deref().unwrap_or("")
        ));
        cur = th.cause.as_deref();
    }
    out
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

fn uncaught(eval: &mut Evaluator, src: &str) -> String {
    match eval.eval_source(src) {
        Err(SourceError::Uncaught(t)) => {
            format!(
                "{} | {}",
                t.class.jvm_name(),
                t.message.as_deref().unwrap_or("")
            )
        }
        Err(other) => panic!("expected an uncaught throw, got {other}"),
        Ok(vs) => {
            // Print forces (like the JVM): a lazy top-level value
            // can still throw.
            for v in &vs {
                match eval.realize_deep(v) {
                    Ok(_) => {}
                    Err(clj_eval::Signal::Throw(t)) => {
                        return format!(
                            "{} | {}",
                            t.class.jvm_name(),
                            t.message.as_deref().unwrap_or("")
                        );
                    }
                    Err(other) => panic!("unexpected signal while printing: {other:?}"),
                }
            }
            panic!("expected an uncaught throw, got values")
        }
    }
}

#[test]
fn boot_shape() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "*ns*"),
        "#object[clojure.lang.Namespace 0x2 \"user\"]"
    );
    assert_eq!(run_last(&mut eval, "*file*"), "\"NO_SOURCE_PATH\"");
    // `*loaded-libs*` is private: read it through `var`
    // (unchecked, like the JVM) plus `var-get`.
    assert_eq!(
        run_last(&mut eval, "@(var-get (var clojure.core/*loaded-libs*))"),
        "#{}"
    );
    assert_eq!(run_last(&mut eval, "*load-path*"), "[]");
    assert_eq!(
        run_last(&mut eval, "(var-get (var clojure.core/*pending-paths*))"),
        "()"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(var-get (var clojure.core/*loading-verbosely*))"
        ),
        "false"
    );
    // Privates stay out of the user refers; publics resolve.
    assert_eq!(
        run_last(&mut eval, "(resolve 'create-ns)"),
        "#'clojure.core/create-ns"
    );
    assert_eq!(run_last(&mut eval, "(resolve '*loaded-libs*)"), "nil");
    assert_eq!(
        run_last(&mut eval, "(resolve 'clojure.core/*loaded-libs*)"),
        "#'clojure.core/*loaded-libs*"
    );
    assert_eq!(
        run_last(&mut eval, "(resolve '*ns*)"),
        "#'clojure.core/*ns*"
    );
}

#[test]
fn core_native_metadata_and_root_survive_redefinition_and_unmapping() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(let [v #'inc f @v m (meta v)]
               [(:name m) (ns-name (:ns m)) (identical? m (meta v))
                (with-redefs [inc dec] (inc 3)) (identical? f @v)])"
        ),
        "[inc clojure.core true 2 true]"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(alter-meta! #'inc assoc :private true)
             (contains? (ns-publics 'clojure.core) 'inc)"
        ),
        "false"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(let [old #'clojure.core/inc]
               (reset-meta! old nil)
               (ns-unmap 'clojure.core 'inc)
               (intern 'clojure.core 'inc :new)
               [(meta old) (old 3) @(find-var 'clojure.core/inc)])"
        ),
        "[nil 4 :new]"
    );
}

#[test]
fn create_and_find_ns() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(create-ns 'cns)"),
        "#object[clojure.lang.Namespace 0x3 \"cns\"]"
    );
    // Existing returns the identical handle (same id).
    assert_eq!(
        run_last(&mut eval, "(create-ns 'cns)"),
        "#object[clojure.lang.Namespace 0x3 \"cns\"]"
    );
    assert_eq!(
        run_last(&mut eval, "(find-ns 'cns)"),
        "#object[clojure.lang.Namespace 0x3 \"cns\"]"
    );
    assert_eq!(run_last(&mut eval, "(find-ns 'missing)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(find-ns nil)"),
        "java.lang.NullPointerException | Cannot invoke \"Object.hashCode()\" because \"key\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(create-ns nil)"),
        "java.lang.NullPointerException | Cannot invoke \"Object.hashCode()\" because \"key\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(create-ns 5)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
    assert_eq!(
        uncaught(&mut eval, "(find-ns :kw)"),
        "java.lang.ClassCastException | Cannot cast clojure.lang.Keyword to clojure.lang.Symbol"
    );
    assert_eq!(
        uncaught(&mut eval, "(find-ns (the-ns 'user))"),
        "java.lang.ClassCastException | Cannot cast clojure.lang.Namespace to clojure.lang.Symbol"
    );
}

#[test]
fn in_ns_switches_current() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(in-ns 'inns)"),
        "#object[clojure.lang.Namespace 0x3 \"inns\"]"
    );
    assert_eq!(
        run_last(&mut eval, "(clojure.core/ns-name clojure.core/*ns*)"),
        "inns"
    );
    // Fresh namespaces refer nothing (probe35 create-vs-in-ns-refers).
    run(&mut eval, "(clojure.core/in-ns 'user)");
    assert_eq!(run_last(&mut eval, "(ns-refers 'inns)"), "{}");
    assert_eq!(
        uncaught(&mut eval, "(in-ns nil)"),
        "java.lang.NullPointerException | Cannot invoke \"Object.hashCode()\" because \"key\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(in-ns (the-ns 'user))"),
        "java.lang.ClassCastException | Cannot cast clojure.lang.Namespace to clojure.lang.Symbol"
    );
}

#[test]
fn ns_name_and_the_ns() {
    let mut eval = boot();
    run(&mut eval, "(create-ns 'tn)");
    assert_eq!(run_last(&mut eval, "(ns-name (the-ns 'tn))"), "tn");
    assert_eq!(run_last(&mut eval, "(ns-name 'tn)"), "tn");
    assert_eq!(
        run_last(&mut eval, "(the-ns 'tn)"),
        "#object[clojure.lang.Namespace 0x3 \"tn\"]"
    );
    // Namespaces pass through identically (same id).
    assert_eq!(
        run_last(&mut eval, "(the-ns (the-ns 'tn))"),
        "#object[clojure.lang.Namespace 0x3 \"tn\"]"
    );
    assert_eq!(
        uncaught(&mut eval, "(the-ns 'missing)"),
        "java.lang.Exception | No namespace: missing found"
    );
    assert_eq!(
        uncaught(&mut eval, "(ns-name 'missing)"),
        "java.lang.Exception | No namespace: missing found"
    );
    assert_eq!(
        uncaught(&mut eval, "(the-ns \"tn\")"),
        "java.lang.ClassCastException | Cannot cast java.lang.String to clojure.lang.Symbol"
    );
}

#[test]
fn remove_ns_semantics() {
    let mut eval = boot();
    run(&mut eval, "(create-ns 'gone)");
    assert_eq!(
        run_last(&mut eval, "(remove-ns 'gone)"),
        "#object[clojure.lang.Namespace 0x3 \"gone\"]"
    );
    assert_eq!(run_last(&mut eval, "(find-ns 'gone)"), "nil");
    assert_eq!(run_last(&mut eval, "(remove-ns 'gone)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(remove-ns nil)"),
        "java.lang.NullPointerException | Cannot invoke \"clojure.lang.Symbol.equals(Object)\" because \"name\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(remove-ns 'clojure.core)"),
        "java.lang.IllegalArgumentException | Cannot remove clojure namespace"
    );
    // Removing the current namespace dangles `*ns*` (the frame keeps
    // the stale handle).
    let mut eval = boot();
    run(&mut eval, "(in-ns 'cur)");
    run(&mut eval, "(clojure.core/remove-ns 'cur)");
    assert_eq!(
        run_last(&mut eval, "(clojure.core/ns-name clojure.core/*ns*)"),
        "cur"
    );
    assert_eq!(run_last(&mut eval, "(clojure.core/find-ns 'cur)"), "nil");
}

#[test]
fn stale_handles_read_tombstones() {
    let mut eval = boot();
    run(&mut eval, "(do (create-ns 'st) (intern 'st 'x 1))");
    run(&mut eval, "(def sth (the-ns 'st))");
    run(&mut eval, "(remove-ns 'st)");
    // `the-ns` returns the handle itself (JVM identity).
    assert_eq!(
        run_last(&mut eval, "(the-ns sth)"),
        "#object[clojure.lang.Namespace 0x3 \"st\"]"
    );
    assert_eq!(run_last(&mut eval, "(ns-name sth)"), "st");
    // The frozen mappings survive (1 var + the 106 #74 defaults —
    // upstream `ns-map` is the full mappings).
    assert_eq!(
        run_last(&mut eval, "[(count (ns-map sth)) (get (ns-map sth) 'x)]"),
        "[107 #'st/x]"
    );
    assert_eq!(run_last(&mut eval, "(ns-interns sth)"), "{x #'st/x}");
    // And a captured var still derefs through the tombstone when it
    // holds a callable.
    let mut eval = boot();
    run(&mut eval, "(create-ns 'st2)");
    eval.install_native(
        "st2",
        "plus",
        std::sync::Arc::new(|_, args| match args {
            [Value::Int(a), Value::Int(b)] => Ok(Value::Int(a + b)),
            _ => Err(clj_eval::NativeError::arity("st2/plus", args.len())),
        }),
    );
    run(&mut eval, "(def vc (ns-resolve 'st2 'plus))");
    run(&mut eval, "(remove-ns 'st2)");
    assert_eq!(run_last(&mut eval, "(vc 10 20)"), "30");
}

#[test]
fn stale_handles_pin_tombstone_after_recreate() {
    let mut eval = boot();
    run(&mut eval, "(do (create-ns 't) (intern 't 'x 1))");
    run(&mut eval, "(def th (the-ns 't))");
    run(&mut eval, "(remove-ns 't)");
    run(&mut eval, "(create-ns 't)");
    // Reads through the stale handle see the frozen mappings, not the new ns.
    assert_eq!(run_last(&mut eval, "(ns-interns th)"), "{x #'t/x}");
    assert_eq!(run_last(&mut eval, "(ns-interns (the-ns 't))"), "{}");
    // Interns through the stale handle land in the tombstone...
    run(&mut eval, "(intern th 'y 2)");
    assert_eq!(run_last(&mut eval, "(ns-resolve th 'y)"), "#'t/y");
    assert_eq!(run_last(&mut eval, "(ns-resolve (the-ns 't) 'y)"), "nil");
    // ...as do unmaps, meta reads and meta writes.
    run(&mut eval, "(ns-unmap th 'x)");
    assert_eq!(run_last(&mut eval, "(ns-interns th)"), "{y #'t/y}");
    run(&mut eval, "(alter-meta! th assoc :k :v)");
    assert_eq!(run_last(&mut eval, "(meta th)"), "{:k :v}");
    assert_eq!(run_last(&mut eval, "(meta (the-ns 't))"), "nil");
    // A second remove+recreate dangles the handle (only the latest
    // removal is kept): reads report the name as gone.
    run(&mut eval, "(remove-ns 't)");
    run(&mut eval, "(create-ns 't)");
    assert_eq!(
        uncaught(&mut eval, "(ns-interns th)"),
        "java.lang.Exception | No namespace: t found"
    );
}

#[test]
fn alias_rules() {
    let mut eval = boot();
    run(&mut eval, "(do (create-ns 't1) (create-ns 't2))");
    assert_eq!(run_last(&mut eval, "(alias 'a1 't1)"), "nil");
    assert_eq!(
        run_last(&mut eval, "(ns-aliases *ns*)"),
        "{a1 #object[clojure.lang.Namespace 0x3 \"t1\"]}"
    );
    // Same target re-aliases silently.
    assert_eq!(run_last(&mut eval, "(alias 'a1 't1)"), "nil");
    // A different target errors naming the old one.
    assert_eq!(
        uncaught(&mut eval, "(alias 'a1 't2)"),
        "java.lang.IllegalStateException | Alias a1 already exists in namespace user, aliasing t1"
    );
    assert_eq!(
        uncaught(&mut eval, "(alias 'a2 'missing)"),
        "java.lang.Exception | No namespace: missing found"
    );
    // Namespace objects are fair targets.
    assert_eq!(run_last(&mut eval, "(alias 'a3 (the-ns 't2))"), "nil");
    assert_eq!(
        run_last(&mut eval, "(ns-aliases *ns*)"),
        "{a1 #object[clojure.lang.Namespace 0x3 \"t1\"], a3 #object[clojure.lang.Namespace 0x4 \"t2\"]}"
    );
    assert_eq!(
        uncaught(&mut eval, "(alias nil 't1)"),
        "java.lang.NullPointerException | Expecting Symbol + Namespace"
    );
    assert_eq!(
        uncaught(&mut eval, "(alias 5 't1)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
    // Aliases shadow real namespaces for lookup but not for find-ns.
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'sh) (create-ns 'real) (intern 'real 'v 1))",
    );
    run(&mut eval, "(alias 'sh 'real)");
    assert_eq!(
        run_last(&mut eval, "(ns-aliases *ns*)"),
        "{sh #object[clojure.lang.Namespace 0x4 \"real\"]}"
    );
    assert_eq!(run_last(&mut eval, "(ns-name (find-ns 'sh))"), "sh");
    assert_eq!(run_last(&mut eval, "(resolve 'sh/v)"), "#'real/v");
}

#[test]
fn ns_map_family() {
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'fx) (intern 'fx 'pub 1) (intern 'fx 'priv 2))",
    );
    // Privates need one meta key the surface cannot set yet (no
    // `assoc` to build the map via `alter-meta!`), so the test sets
    // it directly.
    let priv_id = eval
        .registry
        .lookup(&clj_value::Symbol::new(Some("fx"), "priv"))
        .unwrap();
    let meta = eval
        .registry
        .state(priv_id)
        .unwrap()
        .meta
        .clone()
        .unwrap()
        .insert(
            Value::Keyword(clj_value::Keyword::new(None, "private")),
            Value::Bool(true),
        );
    eval.registry
        .with_state_mut(priv_id, |st| {
            st.meta = Some(meta);
        })
        .unwrap();
    run(
        &mut eval,
        "(do (create-ns 'usefx) (in-ns 'usefx) (clojure.core/refer 'fx :only '[pub]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run_last(
            &mut eval,
            "[(count (ns-map 'fx)) (get (ns-map 'fx) 'priv) (get (ns-map 'fx) 'pub)]"
        ),
        "[108 #'fx/priv #'fx/pub]"
    );
    assert_eq!(
        run_last(&mut eval, "(ns-interns 'fx)"),
        "{priv #'fx/priv, pub #'fx/pub}"
    );
    assert_eq!(run_last(&mut eval, "(ns-publics 'fx)"), "{pub #'fx/pub}");
    assert_eq!(run_last(&mut eval, "(ns-refers 'usefx)"), "{pub #'fx/pub}");
    // No explicit imports — but the 106 #74 defaults are listed
    // (upstream `ns-imports` reads the same table).
    assert_eq!(
        run_last(
            &mut eval,
            "[(count (ns-imports 'fx)) (get (ns-imports 'fx) 'String)]"
        ),
        "[106 java.lang.String]"
    );
    assert_eq!(
        uncaught(&mut eval, "(ns-map 'missing)"),
        "java.lang.Exception | No namespace: missing found"
    );
}

#[test]
fn s9b_clojure_edn_stays_absent() {
    // S9B D3: no `clojure.edn` namespace (that needs a
    // value-producing EDN reader entry, which doesn't exist; the
    // `--edn` CLI flag covers the interactive use).
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(find-ns 'clojure.edn)"), "nil");
}

#[test]
fn refer_and_use_filters() {
    // `binding [*ns* ...]` redirects installation too (the S5B
    // sync — see the `ns_star_binding_redirects_*` tests), but
    // these tests keep the `in-ns` round-trip style.
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'lib) (intern 'lib 'a 1) (intern 'lib 'b 2))",
    );
    run(&mut eval, "(create-ns 'w1)");
    run(
        &mut eval,
        "(do (in-ns 'w1) (clojure.core/refer 'lib :only '[a]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(run_last(&mut eval, "(ns-refers 'w1)"), "{a #'lib/a}");
    // Idempotent.
    run(
        &mut eval,
        "(do (in-ns 'w1) (clojure.core/refer 'lib :only '[a]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(run_last(&mut eval, "(ns-refers 'w1)"), "{a #'lib/a}");
    // Refers resolve and evaluate.
    run(&mut eval, "(in-ns 'w1)");
    assert_eq!(run_last(&mut eval, "(clojure.core/eval 'a)"), "1");
    run(&mut eval, "(clojure.core/in-ns 'user)");
    // Errors.
    assert_eq!(
        uncaught(&mut eval, "(refer 'missing)"),
        "java.lang.Exception | No namespace: missing"
    );
    assert_eq!(
        uncaught(&mut eval, "(refer 'lib :only '[nope])"),
        "java.lang.IllegalAccessError | nope does not exist"
    );
    assert_eq!(
        uncaught(&mut eval, "(refer 'lib :refer 'a)"),
        "java.lang.Exception | :only/:refer value must be a sequential collection of symbols"
    );
    assert_eq!(
        uncaught(&mut eval, "(refer 'lib :only)"),
        "java.lang.IllegalArgumentException | No value supplied for key: :only"
    );
    // A non-map rename invokes as a function; nil falls back to the
    // plain name (probe36 refer-rename-scalar).
    run(&mut eval, "(create-ns 'w2)");
    run(
        &mut eval,
        "(do (in-ns 'w2) (clojure.core/refer 'lib :rename 'a) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run_last(&mut eval, "(ns-refers 'w2)"),
        "{a #'lib/a, b #'lib/b}"
    );
    // Map renames refer the target only.
    run(&mut eval, "(create-ns 'w3)");
    run(
        &mut eval,
        "(do (in-ns 'w3) (clojure.core/refer 'lib :only '[a] :rename '{a a2}) (clojure.core/in-ns 'user))",
    );
    assert_eq!(run_last(&mut eval, "(ns-refers 'w3)"), "{a2 #'lib/a}");
    // Excludes drop.
    run(&mut eval, "(create-ns 'w4)");
    run(
        &mut eval,
        "(do (in-ns 'w4) (clojure.core/refer 'lib :exclude '[a]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(run_last(&mut eval, "(ns-refers 'w4)"), "{b #'lib/b}");
    // `:refer :all` refers every public.
    run(&mut eval, "(create-ns 'w5)");
    run(
        &mut eval,
        "(do (in-ns 'w5) (clojure.core/refer 'lib :refer :all) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run_last(&mut eval, "(ns-refers 'w5)"),
        "{a #'lib/a, b #'lib/b}"
    );
}

#[test]
fn ns_star_binding_redirects_refer() {
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'blib) (intern 'blib 'x 1) (create-ns 'btarget))",
    );
    // `refer` installs into the BOUND namespace (JVM-true), not
    // the registry current.
    run(
        &mut eval,
        "(binding [*ns* (the-ns 'btarget)] (refer 'blib :only '[x]))",
    );
    assert_eq!(run_last(&mut eval, "(ns-refers 'btarget)"), "{x #'blib/x}");
    assert_eq!(run_last(&mut eval, "(ns-resolve 'user 'x)"), "nil");
}

#[test]
fn ns_star_binding_redirects_alias() {
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'blib) (intern 'blib 'x 1) (create-ns 'btarget))",
    );
    // `alias` installs into the BOUND namespace too.
    run(
        &mut eval,
        "(binding [*ns* (the-ns 'btarget)] (alias 'bx 'blib))",
    );
    assert_eq!(
        run_last(&mut eval, "(ns-aliases 'btarget)"),
        "{bx #object[clojure.lang.Namespace 0x3 \"blib\"]}"
    );
    assert_eq!(run_last(&mut eval, "(ns-resolve 'user 'bx/x)"), "nil");
    assert_eq!(
        run_last(&mut eval, "(ns-resolve 'btarget 'bx/x)"),
        "#'blib/x"
    );
}

#[test]
fn ns_star_binding_redirects_resolve() {
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'btarget) (intern 'btarget 'by 2))",
    );
    // `resolve` reads the BOUND namespace too.
    assert_eq!(
        run_last(
            &mut eval,
            "(binding [*ns* (the-ns 'btarget)] (resolve 'by))"
        ),
        "#'btarget/by"
    );
    assert_eq!(run_last(&mut eval, "(resolve 'by)"), "nil");
}

#[test]
fn refer_private_and_shadow() {
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'pl) (intern 'pl 'pub 1) (intern 'pl 'priv 2))",
    );
    let priv_id = eval
        .registry
        .lookup(&clj_value::Symbol::new(Some("pl"), "priv"))
        .unwrap();
    let meta = eval
        .registry
        .state(priv_id)
        .unwrap()
        .meta
        .clone()
        .unwrap()
        .insert(
            Value::Keyword(clj_value::Keyword::new(None, "private")),
            Value::Bool(true),
        );
    eval.registry
        .with_state_mut(priv_id, |st| {
            st.meta = Some(meta);
        })
        .unwrap();
    assert_eq!(
        uncaught(&mut eval, "(refer 'pl :only '[priv])"),
        "java.lang.IllegalAccessError | priv is not public"
    );
    // Referring onto an intern keeps the intern (the JVM's REJECTED
    // warning waits for `*err*` in S5D).
    run(
        &mut eval,
        "(do (create-ns 'sh) (in-ns 'sh) (clojure.core/intern 'sh 'pub 99))",
    );
    assert_eq!(
        run_last(&mut eval, "(clojure.core/refer 'pl :only '[pub])"),
        "nil"
    );
    assert_eq!(
        run_last(&mut eval, "(clojure.core/ns-name clojure.core/*ns*)"),
        "sh"
    );
    assert_eq!(
        run_last(
            &mut eval,
            "[(clojure.core/count (clojure.core/ns-map 'sh)) (clojure.core/get (clojure.core/ns-map 'sh) 'pub)]"
        ),
        "[107 #'sh/pub]"
    );
    // `def` over a refer replaces it silently.
    run(&mut eval, "(do (clojure.core/in-ns 'user) (create-ns 'dr))");
    run(
        &mut eval,
        "(do (in-ns 'dr) (clojure.core/refer 'pl :only '[pub]))",
    );
    run(&mut eval, "(clojure.core/eval '(def pub 7))");
    run(&mut eval, "(clojure.core/in-ns 'user)");
    assert_eq!(run_last(&mut eval, "(ns-refers 'dr)"), "{}");
    assert_eq!(
        run_last(&mut eval, "[(count (ns-map 'dr)) (get (ns-map 'dr) 'pub)]"),
        "[107 #'dr/pub]"
    );
}

#[test]
fn refer_clojure() {
    let mut eval = boot();
    run(&mut eval, "(create-ns 'rc)");
    assert_eq!(run_last(&mut eval, "(ns-refers 'rc)"), "{}");
    run(
        &mut eval,
        "(do (in-ns 'rc) (clojure.core/refer-clojure :exclude '[create-ns]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run_last(&mut eval, "(ns-resolve 'rc 'in-ns)"),
        "#'clojure.core/in-ns"
    );
    assert_eq!(run_last(&mut eval, "(ns-resolve 'rc 'create-ns)"), "nil");
    // Privates never land, even unexcluded.
    assert_eq!(
        run_last(&mut eval, "(ns-resolve 'rc '*loaded-libs*)"),
        "nil"
    );
}

#[test]
fn intern_arity() {
    let mut eval = boot();
    run(&mut eval, "(create-ns 'inl)");
    assert_eq!(run_last(&mut eval, "(intern 'inl 'two)"), "#'inl/two");
    assert_eq!(
        run_last(&mut eval, "(intern 'inl 'three 42)"),
        "#'inl/three"
    );
    // Overwrites keep the same var (registry ids agree).
    run(&mut eval, "(intern 'inl 'over 1)");
    let id_before = eval
        .registry
        .lookup(&clj_value::Symbol::new(Some("inl"), "over"))
        .unwrap();
    run(&mut eval, "(intern 'inl 'over 2)");
    let id_after = eval
        .registry
        .lookup(&clj_value::Symbol::new(Some("inl"), "over"))
        .unwrap();
    assert_eq!(id_before, id_after);
    // Namespace handles are fair game.
    assert_eq!(
        run_last(&mut eval, "(intern (the-ns 'inl) 'via 9)"),
        "#'inl/via"
    );
    assert_eq!(
        uncaught(&mut eval, "(intern 'missing 'x 1)"),
        "java.lang.Exception | No namespace: missing found"
    );
    assert_eq!(
        uncaught(&mut eval, "(intern 'inl 'a/b 1)"),
        "java.lang.IllegalArgumentException | Can't intern namespace-qualified symbol"
    );
    assert_eq!(
        uncaught(&mut eval, "(intern 'inl nil 1)"),
        "java.lang.NullPointerException | Cannot read field \"ns\" because \"sym\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(intern 'inl)"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/intern"
    );
}

#[test]
fn resolve_family() {
    let mut eval = boot();
    run(&mut eval, "(do (create-ns 'rs) (intern 'rs 'v 1))");
    assert_eq!(run_last(&mut eval, "(resolve 'rs/v)"), "#'rs/v");
    assert_eq!(run_last(&mut eval, "(resolve 'rs/missing)"), "nil");
    run(&mut eval, "(intern *ns* 'u 1)");
    assert_eq!(run_last(&mut eval, "(resolve 'u)"), "#'user/u");
    assert_eq!(run_last(&mut eval, "(resolve 'nope)"), "nil");
    assert_eq!(run_last(&mut eval, "(ns-resolve 'rs 'v)"), "#'rs/v");
    assert_eq!(run_last(&mut eval, "(ns-resolve 'rs 'missing)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(ns-resolve 'missing 'x)"),
        "java.lang.Exception | No namespace: missing found"
    );
    assert_eq!(
        uncaught(&mut eval, "(resolve nil)"),
        "java.lang.NullPointerException | Cannot read field \"ns\" because \"sym\" is null"
    );
    assert_eq!(
        uncaught(&mut eval, "(resolve (the-ns 'user))"),
        "java.lang.ClassCastException | Cannot cast clojure.lang.Namespace to clojure.lang.Symbol"
    );
    // The env argument shadows.
    assert_eq!(run_last(&mut eval, "(ns-resolve 'user {'u 1} 'u)"), "nil");
    assert_eq!(run_last(&mut eval, "(resolve {'u 1} 'u)"), "nil");
    // Aliases resolve through.
    run(&mut eval, "(alias 'rsl 'rs)");
    assert_eq!(run_last(&mut eval, "(ns-resolve *ns* 'rsl/v)"), "#'rs/v");
    assert_eq!(run_last(&mut eval, "(resolve 'rsl/v)"), "#'rs/v");
}

#[test]
fn unmap_and_unalias() {
    let mut eval = boot();
    run(&mut eval, "(intern *ns* 'unm 1)");
    assert_eq!(run_last(&mut eval, "(ns-unmap *ns* 'unm)"), "nil");
    assert_eq!(run_last(&mut eval, "(resolve 'unm)"), "nil");
    assert_eq!(run_last(&mut eval, "(ns-unmap *ns* 'missing)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(ns-unmap *ns* nil)"),
        "java.lang.NullPointerException | Cannot read field \"ns\" because \"sym\" is null"
    );
    run(&mut eval, "(do (create-ns 't) (alias 'ua 't))");
    assert_eq!(run_last(&mut eval, "(ns-unalias *ns* 'ua)"), "nil");
    assert_eq!(run_last(&mut eval, "(ns-unalias *ns* 'ua)"), "nil");
    assert_eq!(run_last(&mut eval, "(ns-unalias *ns* nil)"), "nil");
}

#[test]
fn all_ns_lists_live_sorted() {
    let mut eval = boot();
    run(&mut eval, "(do (create-ns 'zz) (create-ns 'aa))");
    assert_eq!(
        run_last(&mut eval, "(all-ns)"),
        "(#object[clojure.lang.Namespace 0x4 \"aa\"] #object[clojure.lang.Namespace 0x1 \"clojure.core\"] #object[clojure.lang.Namespace 0x2 \"user\"] #object[clojure.lang.Namespace 0x3 \"zz\"])"
    );
    run(&mut eval, "(remove-ns 'zz)");
    assert_eq!(
        run_last(&mut eval, "(all-ns)"),
        "(#object[clojure.lang.Namespace 0x4 \"aa\"] #object[clojure.lang.Namespace 0x1 \"clojure.core\"] #object[clojure.lang.Namespace 0x2 \"user\"])"
    );
}

#[test]
fn eval_reenters_top_level() {
    let mut eval = boot();
    assert_eq!(run_last(&mut eval, "(eval 5)"), "5");
    // Top-level `do` splits: later elements analyze after earlier
    // ones evaluate.
    assert_eq!(run_last(&mut eval, "(eval '(do (def ev1 1) ev1))"), "1");
    assert_eq!(run_last(&mut eval, "ev1"), "1");
    assert_eq!(
        uncaught_chain(&mut eval, "(eval 'nope)"),
        vec![
            "clojure.lang.Compiler$CompilerException | Syntax error compiling at (user:1:1)."
                .to_owned(),
            "java.lang.RuntimeException | Unable to resolve symbol: nope in this context"
                .to_owned(),
        ]
    );
}

#[test]
fn arity_names_are_qualified() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(the-ns)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/the-ns"
    );
    assert_eq!(
        uncaught(&mut eval, "(ns-resolve 'user)"),
        "clojure.lang.ArityException | Wrong number of args (1) passed to: clojure.core/ns-resolve"
    );
}

#[test]
fn ns_unalias_via_symbol() {
    let mut eval = boot();
    run(&mut eval, "(alias 'axx 'clojure.core)");
    assert_eq!(run_last(&mut eval, "(ns-unalias 'user 'axx)"), "nil");
    assert_eq!(run_last(&mut eval, "(ns-aliases 'user)"), "{}");
}

#[test]
fn ns_unalias_long() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(ns-unalias 'user 42)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
}

#[test]
fn ns_unmap_long() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(ns-unmap 'user 42)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
}

#[test]
fn ns_unmap_qualified() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(ns-unmap 'user 'a/b)"),
        "java.lang.IllegalArgumentException | Can't unintern namespace-qualified symbol"
    );
}

#[test]
fn ns_resolve_env_rows() {
    let mut eval = boot();
    assert_eq!(
        run_last(&mut eval, "(ns-resolve 'user '#{map} 'map)"),
        "nil"
    );
    assert_eq!(
        run_last(&mut eval, "(ns-resolve 'user '#{zzz} 'map)"),
        "#'clojure.core/map"
    );
    assert_eq!(
        run_last(&mut eval, "(ns-resolve 'user nil 'map)"),
        "#'clojure.core/map"
    );
    assert_eq!(
        run_last(&mut eval, "(ns-resolve 'user '{y 1} 'map)"),
        "#'clojure.core/map"
    );
}

#[test]
fn intern_adopts_name_meta() {
    let mut eval = boot();
    run(&mut eval, "(create-ns 'px)");
    assert_eq!(
        run_last(
            &mut eval,
            "(get (meta (intern 'px (with-meta 'bar {:a 1}))) :a)"
        ),
        "1"
    );
    assert_eq!(run_last(&mut eval, "(ns-resolve 'px 'bar)"), "#'px/bar");
}

#[test]
fn intern_long_name() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(intern 'user 42)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
}

#[test]
fn refer_arity_zero() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(refer)"),
        "clojure.lang.ArityException | Wrong number of args (0) passed to: clojure.core/refer"
    );
}

#[test]
fn refer_rename_rows() {
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'rlib) (intern 'rlib 'a 1) (intern 'rlib 'b 2))",
    );
    // Map value non-symbol (586).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (create-ns 'wrn) (in-ns 'wrn) (clojure.core/refer 'rlib :only '[a] :rename '{a 42}))"
        ),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
    run(&mut eval, "(clojure.core/in-ns 'user)");
    // Fn returning a symbol renames (590).
    run(&mut eval, "(create-ns 'wrs)");
    run(
        &mut eval,
        "(do (in-ns 'wrs) (clojure.core/refer 'rlib :only '[a] :rename (fn [s] 'zzz)) (clojure.core/in-ns 'user))",
    );
    assert_eq!(run_last(&mut eval, "(ns-refers 'wrs)"), "{zzz #'rlib/a}");
    // Fn returning a non-symbol casts (591).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (create-ns 'wrx) (in-ns 'wrx) (clojure.core/refer 'rlib :only '[a] :rename (fn [s] 42)))"
        ),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
    run(&mut eval, "(clojure.core/in-ns 'user)");
    // A throwing rename fn propagates (592).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (create-ns 'wrt) (in-ns 'wrt) (clojure.core/refer 'rlib :only '[a] :rename (fn [s] (throw (clojure.core/ex-info \"boom\" {})))))"
        ),
        "clojure.lang.ExceptionInfo | boom"
    );
    run(&mut eval, "(clojure.core/in-ns 'user)");
    // Qualified rename target rejected (596-599).
    assert_eq!(
        uncaught(
            &mut eval,
            "(do (create-ns 'wrq) (in-ns 'wrq) (clojure.core/refer 'rlib :only '[a] :rename '{a b/c}))"
        ),
        "java.lang.IllegalArgumentException | Can't intern namespace-qualified symbol"
    );
    run(&mut eval, "(clojure.core/in-ns 'user)");
}

#[test]
fn refer_only_nonsymbol() {
    let mut eval = boot();
    run(&mut eval, "(do (create-ns 'rlib) (intern 'rlib 'a 1))");
    assert_eq!(
        uncaught(&mut eval, "(refer 'rlib :only [42])"),
        "java.lang.IllegalAccessError | 42 does not exist"
    );
}

#[test]
fn refer_only_list() {
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'rlib) (intern 'rlib 'a 1) (intern 'rlib 'b 2))",
    );
    run(&mut eval, "(create-ns 'wl)");
    run(
        &mut eval,
        "(do (in-ns 'wl) (clojure.core/refer 'rlib :only '(a)) (clojure.core/in-ns 'user))",
    );
    assert_eq!(run_last(&mut eval, "(ns-refers 'wl)"), "{a #'rlib/a}");
}

#[test]
fn ns_map_with_refers() {
    let mut eval = boot();
    run(&mut eval, "(do (create-ns 'fx) (intern 'fx 'pub 1))");
    run(
        &mut eval,
        "(do (create-ns 'usefx) (in-ns 'usefx) (clojure.core/refer 'fx :only '[pub]) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run_last(
            &mut eval,
            "[(count (ns-map 'usefx)) (get (ns-map 'usefx) 'pub)]"
        ),
        "[107 #'fx/pub]"
    );
}

#[test]
fn remove_ns_long() {
    let mut eval = boot();
    assert_eq!(
        uncaught(&mut eval, "(remove-ns 42)"),
        "java.lang.ClassCastException | Cannot cast java.lang.Long to clojure.lang.Symbol"
    );
}

#[test]
fn current_ns_falls_back_on_foreign_star_ns() {
    let mut eval = boot();
    // A non-namespace `*ns*` binding falls back to the
    // registry current; the def still lands in `user`.
    assert_eq!(
        run_last(&mut eval, "(binding [*ns* 1] (def qqq268 1))"),
        "#'user/qqq268"
    );
}

#[test]
fn refer_entry_valued_filters() {
    // FX2 finding 14: an entry of symbols is a valid
    // `:only`/`:refer` sequential (`ns.rs check_sequential`
    // entry arm — both the `:refer` and `:only` call sites).
    let mut eval = boot();
    run(
        &mut eval,
        "(do (create-ns 'elib) (intern 'elib 'a 1) (intern 'elib 'b 2))",
    );
    run(&mut eval, "(create-ns 'ew1)");
    run(
        &mut eval,
        "(do (in-ns 'ew1) (clojure.core/refer 'elib :only (clojure.core/first '{a b})) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run_last(&mut eval, "(ns-refers 'ew1)"),
        "{a #'elib/a, b #'elib/b}"
    );
    run(&mut eval, "(create-ns 'ew2)");
    run(
        &mut eval,
        "(do (in-ns 'ew2) (clojure.core/refer 'elib :refer (clojure.core/first '{a b})) (clojure.core/in-ns 'user))",
    );
    assert_eq!(
        run_last(&mut eval, "(ns-refers 'ew2)"),
        "{a #'elib/a, b #'elib/b}"
    );
    // Unknown names still fail item-wise.
    assert_eq!(
        uncaught(&mut eval, "(refer 'elib :only (first '{a missing-zz}))"),
        "java.lang.IllegalAccessError | missing-zz does not exist"
    );
}

#[test]
fn require_entry_libspec() {
    // FX2 finding 14: `is_libspec` takes an entry whose `val`
    // is nil or a keyword down the libspec path (`ns.rs`
    // `is_libspec` entry arm). The entry contributes its two
    // items plus the injected `:require` flag, so the option
    // tail is always odd.
    let mut eval = boot();
    assert_eq!(
        uncaught(
            &mut eval,
            "(require (first '{some-nonexistent-lib-xyz nil}))"
        ),
        "java.lang.IllegalArgumentException | No value supplied for key: true"
    );
    assert_eq!(
        uncaught(&mut eval, "(require (first '{libxyz :reload}))"),
        "java.lang.IllegalArgumentException | No value supplied for key: true"
    );
    // Control: a non-nil, non-keyword `val` is not a libspec
    // (the prefix path seqs the entry and chokes on the
    // scalar tail).
    assert_eq!(
        uncaught(&mut eval, "(require (first '{libxyz2 5}))"),
        "java.lang.IllegalArgumentException | Don't know how to create ISeq from: java.lang.Long"
    );
}

#[test]
fn t73_removed_current_ns_resolves_own_mappings() {
    // Torture #73 finding 4: after remove-ns, the removed current
    // namespace still resolves its refers (like the JVM's detached
    // object); the name itself is gone.
    let mut eval = boot();
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.scratch) (clojure.core/in-ns 'torture.scratch)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(
        &mut eval,
        "(clojure.core/intern 'torture.scratch 'myval 123)",
    );
    assert_eq!(run_last(&mut eval, "myval"), "123");
    run(&mut eval, "(clojure.core/remove-ns 'torture.scratch)");
    // Round 2: own mappings resolve through the tombstone (the
    // `*ns*` object outlives the name), refers keep working, and
    // nothing resurrects the namespace.
    assert_eq!(run_last(&mut eval, "myval"), "123");
    assert_eq!(run_last(&mut eval, "(inc 41)"), "42");
    assert_eq!(
        run_last(&mut eval, "(resolve 'myval)"),
        "#'torture.scratch/myval"
    );
    assert_eq!(
        run_last(&mut eval, "(nil? (find-ns 'torture.scratch))"),
        "true"
    );
}

#[test]
fn t73_removed_current_ns_def_no_resurrect() {
    // Torture #73 finding 4 round 2: `def`/`declare`/`defmacro`
    // in the removed current namespace land in the tombstone
    // (like the JVM's detached `*ns*` object) instead of
    // resurrecting the name.
    let mut eval = boot();
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.defns) (clojure.core/in-ns 'torture.defns)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(&mut eval, "(clojure.core/remove-ns 'torture.defns)");
    assert_eq!(run_last(&mut eval, "(def newv 7)"), "#'torture.defns/newv");
    assert_eq!(run_last(&mut eval, "newv"), "7");
    assert_eq!(
        run_last(&mut eval, "(declare declv)"),
        "#'torture.defns/declv"
    );
    assert_eq!(
        run_last(&mut eval, "(resolve 'declv)"),
        "#'torture.defns/declv"
    );
    run(&mut eval, "(defmacro mymac [x] (list 'inc x))");
    assert_eq!(run_last(&mut eval, "(mymac 41)"), "42");
    assert_eq!(
        run_last(&mut eval, "(nil? (find-ns 'torture.defns))"),
        "true"
    );
}

#[test]
fn t73_removed_current_ns_deftype_own_protocol() {
    // Torture #73 finding 4 round 2: interface-position protocol
    // resolution reads the tombstone, so `deftype` in the removed
    // current namespace can still implement its own protocols
    // (like the JVM's detached `*ns*` object).
    let mut eval = boot();
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.pto) (clojure.core/in-ns 'torture.pto)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(&mut eval, "(defprotocol PP (pval [x]))");
    run(&mut eval, "(clojure.core/remove-ns 'torture.pto)");
    run(&mut eval, "(deftype PT [] PP (pval [this] 7))");
    assert_eq!(run_last(&mut eval, "(pval (PT.))"), "7");
    assert_eq!(run_last(&mut eval, "(nil? (find-ns 'torture.pto))"), "true");
}

#[test]
fn t73_removed_cross_ns_stale_ref_keeps_root() {
    // Torture #73 finding 4 round 2: a function compiled against a
    // live namespace keeps reading its captured var after that
    // namespace is removed (like the JVM's compiled `Var`
    // reference) instead of resurrecting the name with an unbound
    // var.
    let mut eval = boot();
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.other) (clojure.core/in-ns 'torture.other)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(&mut eval, "(def oval 5)");
    run(&mut eval, "(clojure.core/in-ns 'user)");
    run(&mut eval, "(defn getoval [] torture.other/oval)");
    assert_eq!(run_last(&mut eval, "(getoval)"), "5");
    run(&mut eval, "(clojure.core/remove-ns 'torture.other)");
    assert_eq!(run_last(&mut eval, "(getoval)"), "5");
    assert_eq!(
        run_last(&mut eval, "(nil? (find-ns 'torture.other))"),
        "true"
    );
}

#[test]
fn t81_dangling_alias_resolves_post_removal() {
    // #81: aliases dangle into tombstones (upstream `namespaceFor`
    // returns the alias object liveness-blind), so aliased
    // evaluation and `resolve` agree after the target is removed.
    let mut eval = boot();
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.aliased) (clojure.core/in-ns 'torture.aliased)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(&mut eval, "(def aval 11)");
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.aliaser) (clojure.core/in-ns 'torture.aliaser)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(&mut eval, "(clojure.core/alias 'tt 'torture.aliased)");
    assert_eq!(run_last(&mut eval, "tt/aval"), "11");
    assert_eq!(
        run_last(&mut eval, "(resolve 'tt/aval)"),
        "#'torture.aliased/aval"
    );
    run(&mut eval, "(clojure.core/remove-ns 'torture.aliased)");
    assert_eq!(run_last(&mut eval, "tt/aval"), "11");
    assert_eq!(
        run_last(&mut eval, "(resolve 'tt/aval)"),
        "#'torture.aliased/aval"
    );
}

#[test]
fn t79_unmapped_var_keeps_root_in_compiled_refs() {
    // #79: vars captured by analysis keep their root after unmap
    // (the JVM's compiled Var reference survives uninterning);
    // evaluating them must not recreate unbound vars.
    let mut eval = boot();
    run(&mut eval, "(def myval 123)");
    assert_eq!(
        run_last(&mut eval, "((fn [] (do (ns-unmap *ns* 'myval) myval)))"),
        "123"
    );
}

#[test]
fn t79_unmapped_var_in_removed_ns_keeps_root() {
    // #79, removed-namespace variant: no resurrection either.
    let mut eval = boot();
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.unm) (clojure.core/in-ns 'torture.unm)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(&mut eval, "(def myval 123)");
    run(&mut eval, "(clojure.core/remove-ns 'torture.unm)");
    assert_eq!(
        run_last(&mut eval, "((fn [] (do (ns-unmap *ns* 'myval) myval)))"),
        "123"
    );
    assert_eq!(run_last(&mut eval, "(nil? (find-ns 'torture.unm))"), "true");
}

#[test]
fn t79_unmapped_var_ref_forms_keep_identity() {
    // #79: `var`/`with-redefs`/`set!` capture the var object too.
    let mut eval = boot();
    run(&mut eval, "(def myval 123)");
    assert_eq!(
        run_last(&mut eval, "((fn [] (ns-unmap *ns* 'myval) @#'myval))"),
        "123"
    );
    run(&mut eval, "(def w 1)");
    assert_eq!(
        run_last(
            &mut eval,
            "((fn [] (ns-unmap *ns* 'w) (with-redefs [w 2] w)))"
        ),
        "2"
    );
    assert_eq!(
        run_last(&mut eval, "(contains? (ns-interns *ns*) 'w)"),
        "false"
    );
    run(&mut eval, "(def ^:dynamic d 0)");
    assert_eq!(
        run_last(
            &mut eval,
            "(binding [d 1] ((fn [] (ns-unmap *ns* 'd) (set! d 2))))"
        ),
        "2"
    );
}

#[test]
fn t79_bare_dot_form_stays_graceful() {
    // #79: synthesized core heads on a bare evaluator resolve-or-
    // intern at analyze time; the missing op surfaces downstream
    // (never a panic). Pins the pre-refactor behavior.
    let mut eval = Evaluator::new_bare("user");
    let err = uncaught(&mut eval, "(.toString 1)");
    assert_eq!(
        err,
        "java.lang.IllegalStateException | Attempting to call unbound fn: #'clojure.core/__meth*"
    );
}

#[test]
fn t73_resolve_qualified_into_removed_ns_is_nil() {
    // Torture #73 round 2 LOW: qualified resolution into a removed
    // namespace is nil (upstream `Compiler.namespaceFor` goes
    // aliases-then-global with no self-name shortcut — even stale
    // handles miss), while unqualified self-resolution still reads
    // the tombstone.
    let mut eval = boot();
    run(
        &mut eval,
        "(clojure.core/create-ns 'torture.rsv) (clojure.core/in-ns 'torture.rsv)",
    );
    run(&mut eval, "(clojure.core/refer 'clojure.core)");
    run(&mut eval, "(clojure.core/intern 'torture.rsv 'myval 123)");
    assert_eq!(
        run_last(&mut eval, "(resolve 'torture.rsv/myval)"),
        "#'torture.rsv/myval"
    );
    run(&mut eval, "(def h *ns*)");
    run(&mut eval, "(clojure.core/remove-ns 'torture.rsv)");
    assert_eq!(run_last(&mut eval, "(resolve 'torture.rsv/myval)"), "nil");
    assert_eq!(
        uncaught(&mut eval, "(ns-resolve 'torture.rsv 'torture.rsv/myval)"),
        "java.lang.Exception | No namespace: torture.rsv found"
    );
    assert_eq!(
        run_last(&mut eval, "(ns-resolve h 'torture.rsv/myval)"),
        "nil"
    );
    assert_eq!(
        run_last(&mut eval, "(ns-resolve h 'myval)"),
        "#'torture.rsv/myval"
    );
    assert_eq!(
        run_last(&mut eval, "(resolve 'myval)"),
        "#'torture.rsv/myval"
    );
}

#[test]
fn ns_import_clause_201() {
    let mut eval = boot();
    assert_eq!(
        run_last(
            &mut eval,
            "(do (ns t201a (:import (java.util.regex Pattern Matcher) java.lang.String)) (str Pattern))"
        ),
        "\"class java.util.regex.Pattern\""
    );
    assert_eq!(
        run_last(
            &mut eval,
            "(do (ns t201b (:import (quote java.lang.String))) (str String))"
        ),
        "\"class java.lang.String\""
    );
    // Malformed specs replay the `import` macro's ex-info text.
    assert_eq!(
        uncaught(&mut eval, "(ns t201c (:import (42)))"),
        "clojure.lang.ExceptionInfo | Call to clojure.core/import did not conform to spec."
    );
    // A non-list, non-symbol spec misses the same way.
    assert_eq!(
        uncaught(&mut eval, "(ns t201e (:import 42))"),
        "clojure.lang.ExceptionInfo | Call to clojure.core/import did not conform to spec."
    );
    // `:gen-class` stays a spec error.
    assert_eq!(
        compile_err(&mut eval, "(ns t201d (:gen-class))"),
        "clojure.lang.ExceptionInfo | Call to clojure.core/ns did not conform to spec."
    );
}

#[test]
fn ns_import_clause_vector_specs_205() {
    let mut eval = boot();
    // Vector package lists import exactly like list ones (the JVM
    // takes both shapes).
    assert_eq!(
        run_last(
            &mut eval,
            "(do (ns t205v (:import [java.util ArrayList])) (str ArrayList))"
        ),
        "\"class java.util.ArrayList\""
    );
    // Multiple classes per vector.
    assert_eq!(
        run_last(
            &mut eval,
            "(do (ns t205w (:import [java.util PriorityQueue Comparator])) (str Comparator))"
        ),
        "\"interface java.util.Comparator\""
    );
    // Malformed vectors replay the macro's ex-info text.
    assert_eq!(
        uncaught(&mut eval, "(ns t205x (:import [java.util]))"),
        "clojure.lang.ExceptionInfo | Call to clojure.core/import did not conform to spec."
    );
    assert_eq!(
        uncaught(&mut eval, "(ns t205y (:import [java.util 42]))"),
        "clojure.lang.ExceptionInfo | Call to clojure.core/import did not conform to spec."
    );
}
