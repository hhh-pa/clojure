// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Build-time kernel rewrites for natively compiled programs (#277).
//!
//! The interpreter recognizes a few algorithm shapes structurally
//! while compiling a fn (`vm.rs`: the n-queens backtracker, …) and
//! runs them through native kernels. A natively compiled program has
//! no interpreter compiler at run time, so the AOT front end applies
//! the same structural matchers once, at build time, and rewrites a
//! matching arity into a guarded call of the kernel's entry point:
//!
//! ```text
//! (if (__k-X? args…) (__k-X args… SHAPE callbacks…) ORIGINAL-BODY)
//! ```
//!
//! `SHAPE` is the matcher's result as a literal (the program's own
//! keys and constants), optional callbacks are `fn`s over matched
//! sub-expressions, and the original body stays as the fallback for
//! arguments the kernel declines. Most entry points share the
//! interpreter kernels' code; the AOT KD walk is self-contained so a
//! small KD-tree binary does not pull the evaluator in for fallbacks.
//!
//! A rewrite needs the program not to rebind the vars the shape
//! bypasses (the core fns it inlines and the fn's own var): the
//! interpreter checks that at run time; here a program that rebinds
//! any var (`with-redefs`, `binding`, `set!`, `alter-var-root`,
//! a second `def` of the fn) keeps its ordinary code.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use clj_value::{Value, Vector};
use smallvec::SmallVec;

use crate::aot_front::{FrontEnd, for_each_child};
use clj_value::ThrowClass;

use crate::error::NativeError;
use crate::eval::Evaluator;
use crate::expr::Pattern;
use crate::expr::{Arity, Expr, FunExpr};
use crate::expr::{CaseStarNode, DefNode, TryNode};
use crate::vm::{
    BwAccCtx, BwXisCtx, KdArmRt, KernBody, MemoRecTable, NqBase, PtCtx, QueenKey, QueenOp,
    RedNames, TsDrain, argmin_shape, bfs_shape, bw_accumulate_run, bw_accumulate_shape,
    bw_xiprod_shape, bw_xis_run, bw_xis_shape, kd_exec_regs, kd_find_arity, kd_static_match,
    mat_row_native, mat_row_shape, memo_rec_match, memo_store, nq_backtrack_shape, nq_start,
    probe_table_shape, pt_bisect_shape, pt_build, pt_build_shape, pt_triangle_shape, redgw_exec,
    redgw_static_match, some_prefix_shape, table_probe_exact, table_probe_scan, ts_build_run,
    ts_build_shape, ts_drain, ts_shape,
};
use crate::vm::{
    KvOut, MapvStrPart, conj_disj_shape, doseq_print_rows, doseq_print_shape, mapv_map_str_shape,
    some_map_kv_shape, trim_vector_tail_shape,
};

/// Legacy kernel entry points not yet split into their own Lite capabilities.
/// Newer core-idiom kernels have separate tables below.
pub(crate) const KERN_NATIVES: &[(&str, crate::ns::NativeFnPtr)] = &[
    ("__k-nq?", native_nq_ok),
    ("__k-nq", native_nq),
    ("__k-memo-has?", native_memo_has),
    ("__k-memo-hit", native_memo_hit),
    ("__k-memo-put", native_memo_put),
    ("__k-probe-ok?", native_probe_ok),
    ("__k-probe-get", native_probe_get),
    ("__k-pt", native_pt),
    ("__k-bfs", native_bfs),
    ("__k-ts", native_ts),
    ("__k-tsb", native_tsb),
    ("__k-mrow", native_mrow),
    ("__k-argmin?", native_argmin_ok),
    ("__k-prefix", native_prefix),
    ("__k-bwacc", native_bwacc),
    ("__k-bwxis", native_bwxis),
    ("__k-dprint", native_dprint),
    ("__k-trim", native_trim),
];

/// KD-tree traversal kernels are separate so a KD-tree AOT binary does not
/// retain unrelated legacy kernels.
pub(crate) const KERN_KD: &[(&str, crate::ns::NativeFnPtr)] =
    &[("__k-kd?", native_kd_ok), ("__k-kd", native_kd)];

/// RED-gateway kernels are separate so a RED-gateway AOT binary does not
/// retain unrelated legacy kernels.
pub(crate) const KERN_REDGW: &[(&str, crate::ns::NativeFnPtr)] = &[("__k-redgw", native_redgw)];

/// Map/set rewrites are separate Lite capabilities: programs using one
/// idiom must not retain unrelated kernel code in their AOT binary.
pub(crate) const KERN_CONJDISJ: &[(&str, crate::ns::NativeFnPtr)] =
    &[("__k-conjdisj", native_conjdisj)];

pub(crate) const KERN_VCONCAT: &[(&str, crate::ns::NativeFnPtr)] =
    &[("__k-vconcat", native_vconcat)];

pub(crate) const KERN_MAPVSTR: &[(&str, crate::ns::NativeFnPtr)] =
    &[("__k-mapvstr", native_mapvstr)];

pub(crate) const KERN_SOMEKV: &[(&str, crate::ns::NativeFnPtr)] = &[("__k-somekv", native_somekv)];

#[cfg(test)]
static KD_AOT_RAN: AtomicU64 = AtomicU64::new(0);

/// Rewrite every matching arity of the program's own `defn`s (see
/// the module docs); returns how many arities now call a kernel.
pub fn rewrite(eval: &mut Evaluator, front: &mut FrontEnd) -> usize {
    if rebinds_vars(&front.units[front.lib_units..]) {
        return 0;
    }
    install_kernel_natives(eval);
    let (defs, fns) = program_fns(eval, front);
    rewrite_defs(eval, front, &defs, &fns) + rewrite_sites(eval, front, &fns)
}

/// Make the AOT-only kernels available to rewrite templates. They are
/// deliberately absent from full interpreter boot; Lite binaries register
/// only the individual tables their generated program needs.
fn install_kernel_natives(eval: &mut Evaluator) {
    for &(name, native) in KERN_NATIVES.iter().chain(KERN_KD).chain(KERN_REDGW) {
        eval.install_native_ptr("clojure.core", name, native);
    }
    for table in [KERN_CONJDISJ, KERN_VCONCAT, KERN_MAPVSTR, KERN_SOMEKV] {
        for &(name, native) in table {
            eval.install_native_ptr("clojure.core", name, native);
        }
    }
}

/// A program's own fns defined once, by var id.
type ProgramFns = HashMap<u64, Arc<[Arity]>>;

/// The def count per var id, and the program's own fns defined once
/// by var id, as written (call-site kernels match their callees'
/// bodies).
fn program_fns(eval: &mut Evaluator, front: &FrontEnd) -> (HashMap<u64, usize>, ProgramFns) {
    let mut defs: HashMap<u64, usize> = HashMap::new();
    for u in &front.units {
        if let Expr::Def(d) = &u.expr {
            let id = eval.registry.intern(&d.sym);
            *defs.entry(id).or_default() += 1;
        }
    }
    let mut fns: ProgramFns = HashMap::new();
    for u in &front.units[front.lib_units..] {
        let Expr::Def(d) = &u.expr else {
            continue;
        };
        let (sym, Some(init)) = (&d.sym, d.init.as_ref()) else {
            continue;
        };
        let id = eval.registry.intern(sym);
        if let (Expr::Fn(fun), Some(1)) = (init.as_ref(), defs.get(&id)) {
            fns.insert(id, Arc::clone(&fun.arities));
        }
    }
    (defs, fns)
}

/// The fn-level kernels: each program fn defined once gets its
/// arity rewritten (see [`rewrite_fn`]).
fn rewrite_defs(
    eval: &mut Evaluator,
    front: &mut FrontEnd,
    defs: &HashMap<u64, usize>,
    fns: &ProgramFns,
) -> usize {
    let mut n = 0;
    for u in &mut front.units[front.lib_units..] {
        let Expr::Def(d) = &mut u.expr else {
            continue;
        };
        let (sym, Some(init)) = (&d.sym, d.init.as_mut()) else {
            continue;
        };
        let id = eval.registry.intern(sym);
        let Expr::Fn(fun) = init.as_mut() else {
            continue;
        };
        if defs.get(&id) != Some(&1) {
            continue;
        }
        if let Some(new) = rewrite_fn(eval, fun, id, fns) {
            *fun = new;
            n += 1;
        }
    }
    n
}

/// The site-level kernels: loops and searches by scope, RED
/// reduces and probe tables anywhere in the program's units.
fn rewrite_sites(eval: &mut Evaluator, front: &mut FrontEnd, fns: &ProgramFns) -> usize {
    let mut n = 0;
    let arity_of = |id: u64| match fns.get(&id).map(|a| &a[..]) {
        Some([one]) => Some(one.clone()),
        _ => None,
    };
    for u in &mut front.units[front.lib_units..] {
        walk_scoped(&mut u.expr, 0, &mut |e, vis| {
            let Some(new) = loop_rewrite(eval, e, vis) else {
                return false;
            };
            *e = new;
            n += 1;
            true
        });
        walk_mut(&mut u.expr, &mut |e| match e {
            Expr::DirectNative(call) => {
                let Some(new) = redgw_rewrite(eval, call, &arity_of) else {
                    return false;
                };
                *e = new;
                n += 1;
                true
            }
            Expr::Let { bindings, body } => {
                n += usize::from(probe_rewrite(eval, bindings, body).is_some());
                false
            }
            _ => false,
        });
    }
    n
}

/// Visit `e` and every sub-expression (the forms
/// `aot_front::for_each_child` visits), outermost first; `f`
/// returning `true` stops the descent below that node (it was
/// replaced, or is a leaf it handled).
fn walk_mut(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> bool) {
    if f(e) {
        return;
    }
    let all = |xs: &mut [Expr], f: &mut dyn FnMut(&mut Expr) -> bool| {
        xs.iter_mut().for_each(|x| walk_mut(x, f));
    };
    match e {
        Expr::Def(node) => {
            let DefNode { init, meta, .. } = &mut **node;
            if let Some(x) = init {
                walk_mut(x, f);
            }
            if let Some(pairs) = meta.as_deref_mut() {
                walk_pairs(pairs, f);
            }
        }
        Expr::Do(xs)
        | Expr::VecLit(xs, _)
        | Expr::SetLit(xs, _)
        | Expr::Recur(xs)
        | Expr::WithOutStr { body: xs, .. }
        | Expr::DelayStar { body: xs, .. }
        | Expr::Sync { body: xs }
        | Expr::Io { body: xs } => all(xs, f),
        Expr::LazySeqStar { body } => all(Arc::make_mut(body).as_mut_slice(), f),
        Expr::Throw(x) | Expr::Time { expr: x } | Expr::Set { val: x, .. } => walk_mut(x, f),
        Expr::If { test, then, els } => {
            walk_mut(test, f);
            walk_mut(then, f);
            walk_mut(els, f);
        }
        Expr::Invoke { head, args, .. } => {
            walk_mut(head, f);
            all(args, f);
        }
        Expr::DirectNative(call) => all(&mut call.args, f),
        Expr::MapLit(pairs, _) => walk_pairs(pairs, f),
        _ => walk_mut_forms(e, f),
    }
}

/// [`walk_mut`]'s binding and body-carrying forms.
fn walk_mut_forms(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> bool) {
    let all = |xs: &mut [Expr], f: &mut dyn FnMut(&mut Expr) -> bool| {
        xs.iter_mut().for_each(|x| walk_mut(x, f));
    };
    match e {
        Expr::Let { bindings, body } => {
            bindings.iter_mut().for_each(|(_, x)| walk_mut(x, f));
            all(body, f);
        }
        Expr::Loop { bindings, body } => {
            bindings.iter_mut().for_each(|(_, x)| walk_mut(x, f));
            let mut b = body.to_vec();
            all(&mut b, f);
            *body = b.into();
        }
        Expr::LetFn { fns, body } => {
            fns.iter_mut().for_each(|(_, fun)| walk_fun(fun, f));
            all(body, f);
        }
        Expr::Fn(fun) => walk_fun(fun, f),
        Expr::BoundFn(node) => walk_fun(&mut node.fun, f),
        Expr::DefMacro(node) => walk_fun(&mut node.fun, f),
        Expr::Try(node) => {
            let TryNode {
                body,
                catches,
                finally_body,
            } = &mut **node;
            all(body, f);
            for c in catches {
                all(&mut c.body, f);
            }
            all(finally_body, f);
        }
        _ => walk_mut_rest(e, f),
    }
}

/// [`walk_mut`]'s remaining forms.
fn walk_mut_rest(e: &mut Expr, f: &mut dyn FnMut(&mut Expr) -> bool) {
    let all = |xs: &mut [Expr], f: &mut dyn FnMut(&mut Expr) -> bool| {
        xs.iter_mut().for_each(|x| walk_mut(x, f));
    };
    match e {
        Expr::Binding { pairs, body } | Expr::WithRedefs { pairs, body } => {
            pairs.iter_mut().for_each(|(_, x)| walk_mut(x, f));
            all(body, f);
        }
        Expr::WithBindings { map: x, body }
        | Expr::WithInStr { s: x, body, .. }
        | Expr::Locking { lockee: x, body } => {
            walk_mut(x, f);
            all(body, f);
        }
        Expr::Assert { test, message, .. } => {
            walk_mut(test, f);
            if let Some(m) = message {
                walk_mut(m, f);
            }
        }
        Expr::CaseStar(node) => {
            let CaseStarNode {
                expr,
                default,
                cases,
                ..
            } = &mut **node;
            walk_mut(expr, f);
            walk_mut(default, f);
            for (_, test, then) in cases {
                walk_mut(test, f);
                walk_mut(then, f);
            }
        }
        _ => {}
    }
}

fn walk_pairs(pairs: &mut [(Expr, Expr)], f: &mut dyn FnMut(&mut Expr) -> bool) {
    for (k, v) in pairs {
        walk_mut(k, f);
        walk_mut(v, f);
    }
}

fn walk_fun(fun: &mut FunExpr, f: &mut dyn FnMut(&mut Expr) -> bool) {
    let mut arities = fun.arities.to_vec();
    for a in &mut arities {
        a.body.iter_mut().for_each(|x| walk_mut(x, f));
    }
    fun.arities = arities.into();
}

/// `body` with every local slot moved up `by` (a callback fn's
/// params sit past the enclosing arity's), checked against the
/// complete read-only walk (`None` if any local stayed put).
fn shifted(body: &Expr, by: usize) -> Option<Expr> {
    shifted_from(body, 0, by)
}

/// `body` with every local slot at or past `from` moved up `by`
/// (enclosing locals below `from` stay), checked against the
/// complete read-only walk; an inlined call (never in AOT units)
/// declines.
fn shifted_from(body: &Expr, from: usize, by: usize) -> Option<Expr> {
    fn locals(e: &Expr, out: &mut Vec<usize>) -> bool {
        if let Expr::Local(i) = e {
            out.push(*i);
        }
        let mut ok = !matches!(e, Expr::InlineCall(_));
        for_each_child(e, &mut |c| ok &= locals(c, out));
        ok
    }
    let mut out = body.clone();
    walk_mut(&mut out, &mut |x| {
        let Expr::Local(i) = x else {
            return false;
        };
        if *i >= from {
            *i += by;
        }
        true
    });
    let (mut before, mut after) = (Vec::new(), Vec::new());
    let ok = locals(body, &mut before) & locals(&out, &mut after);
    let moved = |a: &usize, b: &usize| if *a >= from { a + by == *b } else { a == b };
    let same = before.len() == after.len() && before.iter().zip(&after).all(|(a, b)| moved(a, b));
    (ok && same).then_some(out)
}

/// Visit `e` with its visible-local count (the interpreter's
/// numbering: `let`/`loop` bindings take `pattern_count` slots
/// each, inits seeing the earlier ones; a `fn` arity's params sit
/// past the enclosing visibles), outermost first, through the
/// forms whose scoping it models; `f` returning `true` stops the
/// descent below that node.
fn walk_scoped(e: &mut Expr, vis: usize, f: &mut dyn FnMut(&mut Expr, usize) -> bool) {
    if f(e, vis) {
        return;
    }
    let all = |xs: &mut [Expr], f: &mut dyn FnMut(&mut Expr, usize) -> bool| {
        xs.iter_mut().for_each(|x| walk_scoped(x, vis, f));
    };
    match e {
        Expr::Def(d) if d.init.is_some() => {
            if let Some(x) = d.init.as_mut() {
                walk_scoped(x, vis, f);
            }
        }
        Expr::Throw(x) => walk_scoped(x, vis, f),
        Expr::Do(xs) | Expr::VecLit(xs, _) | Expr::SetLit(xs, _) | Expr::Recur(xs) => all(xs, f),
        Expr::MapLit(pairs, _) => {
            for (k, v) in pairs {
                walk_scoped(k, vis, f);
                walk_scoped(v, vis, f);
            }
        }
        Expr::If { test, then, els } => {
            walk_scoped(test, vis, f);
            walk_scoped(then, vis, f);
            walk_scoped(els, vis, f);
        }
        Expr::Invoke { head, args, .. } => {
            walk_scoped(head, vis, f);
            all(args, f);
        }
        Expr::DirectNative(call) => all(&mut call.args, f),
        _ => walk_scoped_forms(e, vis, f),
    }
}

/// [`walk_scoped`]'s binding forms: lets and loops count their
/// bindings' slots, fn arities their params.
fn walk_scoped_forms(e: &mut Expr, vis: usize, f: &mut dyn FnMut(&mut Expr, usize) -> bool) {
    match e {
        Expr::Let { bindings, body } => {
            let v = scoped_bindings(bindings, vis, f);
            body.iter_mut().for_each(|x| walk_scoped(x, v, f));
        }
        Expr::Loop { bindings, body } => {
            let v = scoped_bindings(bindings, vis, f);
            let mut b = body.to_vec();
            b.iter_mut().for_each(|x| walk_scoped(x, v, f));
            *body = b.into();
        }
        Expr::Fn(fun) => {
            let mut arities = fun.arities.to_vec();
            for a in &mut arities {
                let params: usize = a
                    .fixed
                    .iter()
                    .chain(a.rest.iter())
                    .map(crate::expr::pattern_count)
                    .sum();
                a.body
                    .iter_mut()
                    .for_each(|x| walk_scoped(x, vis + params, f));
            }
            fun.arities = arities.into();
        }
        Expr::Try(node) => {
            let TryNode {
                body, finally_body, ..
            } = &mut **node;
            body.iter_mut()
                .chain(finally_body.iter_mut())
                .for_each(|x| walk_scoped(x, vis, f));
        }
        _ => {}
    }
}

/// Walk a binding vector's inits (each seeing the earlier
/// bindings' slots); returns the body's visible count.
fn scoped_bindings(
    bindings: &mut [(Pattern, Expr)],
    vis: usize,
    f: &mut dyn FnMut(&mut Expr, usize) -> bool,
) -> usize {
    let mut v = vis;
    for (p, x) in bindings.iter_mut() {
        walk_scoped(x, v, f);
        v += crate::expr::pattern_count(p);
    }
    v
}

/// Whether any unit can rebind a var at run time (the rewrites bake
/// in the vars they bypass).
fn rebinds_vars(units: &[crate::aot_front::TopUnit]) -> bool {
    fn walk(e: &Expr) -> bool {
        let hit = match e {
            Expr::WithRedefs { .. } => true,
            // Only dynamic vars bind; a core one (`*out*`) is never
            // a fn a kernel bypasses.
            Expr::Binding { pairs, .. } => pairs.iter().any(|(v, _)| !is_core(v)),
            Expr::Set { var, .. } => !is_core(var),
            Expr::Invoke { head, .. } => matches!(head.as_ref(), Expr::Global(v) if is_rebinder(v)),
            Expr::DirectNative(call) => is_rebinder(&call.var) && !binds_core_only(call),
            Expr::Global(v) | Expr::VarRef(v) => is_rebinder(v),
            _ => false,
        };
        let mut any = hit;
        for_each_child(e, &mut |c| any = any || walk(c));
        any
    }
    units.iter().any(|u| walk(&u.expr))
}

fn is_rebinder(v: &clj_value::Var) -> bool {
    is_core(v) && REBINDERS.contains(&v.sym.name())
}

/// A `binding` form's `(push-thread-bindings (hash-map (var v) x …))`
/// over core dynamic vars only (`*out*`): never a fn a kernel
/// bypasses.
fn binds_core_only(call: &crate::expr::DirectCall) -> bool {
    let [Expr::DirectNative(map)] = call.args.as_slice() else {
        return false;
    };
    call.var.sym.name() == "push-thread-bindings"
        && is_core(&map.var)
        && map.var.sym.name() == "hash-map"
        && map
            .args
            .iter()
            .step_by(2)
            .all(|k| matches!(k, Expr::VarRef(v) if is_core(v)))
}

fn is_core(v: &clj_value::Var) -> bool {
    v.sym.namespace() == Some("clojure.core")
}

/// Core fns that rebind or reach vars by name at run time.
const REBINDERS: [&str; 9] = [
    "alter-var-root",
    "with-redefs-fn",
    "intern",
    "eval",
    "load-string",
    "load-file",
    "resolve",
    "ns-resolve",
    "push-thread-bindings",
];

/// One fn's rewrite: its single top-level arity (`base` 0) when a
/// kernel shape matches over the fn's own var `self_id`.
fn rewrite_fn(
    eval: &mut Evaluator,
    fun: &FunExpr,
    self_id: u64,
    fns: &ProgramFns,
) -> Option<FunExpr> {
    let [arity] = &fun.arities[..] else {
        return None;
    };
    let body = nq_rewrite(eval, arity, self_id)
        .or_else(|| pt_rewrite(eval, arity, self_id, fns))
        .or_else(|| kd_rewrite(eval, arity, self_id, fns))
        .or_else(|| tsb_rewrite(eval, arity, self_id))
        .or_else(|| bw_rewrite(eval, arity, fns))
        .or_else(|| memo_rewrite(eval, arity, self_id))?;
    Some(FunExpr {
        display: fun.display.clone(),
        arities: Arc::from(vec![Arity {
            fixed: arity.fixed.clone(),
            rest: None,
            body: vec![body],
        }]),
    })
}

/// The body of a `(fn* [...] BODY)` template analyzed on the build
/// evaluator (see [`analyze`]); `None` for any other form.
fn template_body(eval: &mut Evaluator, text: &str) -> Option<Expr> {
    match analyze(eval, text)? {
        Expr::Fn(fun) => fun.arities.first()?.body.first().cloned(),
        _ => None,
    }
}

/// Analyze `text` (one form) on the build evaluator, inlining off
/// (the kernel call must stay a call).
fn analyze(eval: &mut Evaluator, text: &str) -> Option<Expr> {
    let mut forms = eval.live_forms(text);
    let form = eval.next_live_form(&mut forms).ok().flatten()?;
    eval.analyze_no_inline(&form).ok()
}

// ---- n-queens --------------------------------------------------------

/// `(if (__k-nq? n r cur s1 s2 s3) (__k-nq n r cur s1 s2 s3 SHAPE
/// (fn [board] BASE)) ORIGINAL)` for a backtracker arity (see
/// `vm::nq_backtrack_shape`).
fn nq_rewrite(eval: &mut Evaluator, arity: &Arity, self_id: u64) -> Option<Expr> {
    let shape = nq_backtrack_shape(arity, 0)?;
    if shape.self_var.id != self_id || shape.guards.len() > 4 {
        return None;
    }
    let mut guards = Vec::new();
    for (set, key) in &shape.guards {
        guards.push(Value::Int(*set as i64));
        guards.push(queen_key_value(key));
    }
    let shape_v = Value::Vector(Vector::from_vec(vec![
        Value::Bool(shape.hit_prunes),
        Value::Vector(Vector::from_vec(
            shape.conj.iter().map(queen_key_value).collect(),
        )),
        Value::Vector(Vector::from_vec(guards)),
    ]));
    let mut out = template_body(
        eval,
        "(fn* [a0 a1 a2 a3 a4 a5]
           (if (clojure.core/__k-nq? a0 a1 a2 a3 a4 a5)
             (clojure.core/__k-nq a0 a1 a2 a3 a4 a5 :shape (fn* [board] :base))
             :body))",
    )?;
    let mut base = shape.base.clone();
    nq_base_relocal(&mut base);
    splice_with(
        &mut out,
        &[
            ("shape", Expr::Literal(shape_v.clone())),
            ("base", base.clone()),
            ("body", arity_body(arity)),
        ],
    );
    Some(out)
}

/// Move a clean base's `cur` reads (param 2) to the callback's
/// `board` (slot 6, past the six params); a clean base binds
/// nothing, so no other local moves.
fn nq_base_relocal(e: &mut Expr) {
    match e {
        Expr::Local(i) => {
            debug_assert_eq!(*i, 2, "a clean base reads cur alone");
            *i = 6;
        }
        Expr::If { test, then, els } => {
            nq_base_relocal(test);
            nq_base_relocal(then);
            nq_base_relocal(els);
        }
        Expr::Do(items) | Expr::VecLit(items, _) | Expr::SetLit(items, _) => {
            items.iter_mut().for_each(nq_base_relocal);
        }
        Expr::MapLit(pairs, _) => pairs.iter_mut().for_each(|(k, v)| {
            nq_base_relocal(k);
            nq_base_relocal(v);
        }),
        Expr::DirectNative(call) => call.args.iter_mut().for_each(nq_base_relocal),
        Expr::Invoke { head, args, .. } => {
            nq_base_relocal(head);
            args.iter_mut().for_each(nq_base_relocal);
        }
        Expr::Throw(inner) => nq_base_relocal(inner),
        _ => {}
    }
}

/// [`splice`] from a table of placeholder names and their
/// expressions.
fn splice_with(e: &mut Expr, parts: &[(&str, Expr)]) {
    splice(e, &mut |k| {
        parts.iter().find(|(n, _)| *n == k).map(|(_, x)| x.clone())
    });
}

/// A fn arity's body as one expression.
fn arity_body(arity: &Arity) -> Expr {
    match arity.body.as_slice() {
        [one] => one.clone(),
        many => Expr::Do(many.to_vec()),
    }
}

/// Replace each `:name` keyword literal of a template's `if`/call
/// skeleton with `fill(name)` (fn bodies included).
fn splice(e: &mut Expr, fill: &mut dyn FnMut(&str) -> Option<Expr>) {
    walk_mut(e, &mut |x| {
        let Expr::Literal(Value::Keyword(k)) = x else {
            return false;
        };
        if k.namespace().is_none() {
            if let Some(new) = fill(k.name()) {
                *x = new;
            }
        }
        true
    });
}

/// A [`QueenKey`] as a literal: `0` column, `1` row, `[2 n]` an int,
/// `[3 op a b]` int arithmetic (`op` 0..5: `+ - * quot rem`).
fn queen_key_value(k: &QueenKey) -> Value {
    match k {
        QueenKey::Col => Value::Int(0),
        QueenKey::Row => Value::Int(1),
        QueenKey::Lit(n) => Value::Vector(Vector::from_vec(vec![Value::Int(2), Value::Int(*n)])),
        QueenKey::Arith(op, a, b) => Value::Vector(Vector::from_vec(vec![
            Value::Int(3),
            Value::Int(match op {
                QueenOp::Add => 0,
                QueenOp::Sub => 1,
                QueenOp::Mul => 2,
                QueenOp::Quot => 3,
                QueenOp::Rem => 4,
            }),
            queen_key_value(a),
            queen_key_value(b),
        ])),
    }
}

/// Decode [`queen_key_value`].
fn queen_key_of(v: &Value) -> Option<QueenKey> {
    match v {
        Value::Int(0) => Some(QueenKey::Col),
        Value::Int(1) => Some(QueenKey::Row),
        Value::Vector(items) => queen_vec_key(items),
        _ => None,
    }
}

/// Decode a vector-coded [`queen_key_value`]: `[2 n]` a literal,
/// `[3 op a b]` an arithmetic node.
fn queen_vec_key(items: &Vector) -> Option<QueenKey> {
    match (items.get(0)?, items.len()) {
        (Value::Int(2), 2) => match items.get(1)? {
            Value::Int(n) => Some(QueenKey::Lit(n)),
            _ => None,
        },
        (Value::Int(3), 4) => Some(QueenKey::Arith(
            queen_op_of(&items.get(1)?)?,
            Box::new(queen_key_of(&items.get(2)?)?),
            Box::new(queen_key_of(&items.get(3)?)?),
        )),
        _ => None,
    }
}

fn queen_op_of(v: &Value) -> Option<QueenOp> {
    Some(match v {
        Value::Int(0) => QueenOp::Add,
        Value::Int(1) => QueenOp::Sub,
        Value::Int(2) => QueenOp::Mul,
        Value::Int(3) => QueenOp::Quot,
        Value::Int(4) => QueenOp::Rem,
        _ => return None,
    })
}

/// A decoded n-queens shape literal: guards, the placed keys, and
/// the prune sense.
type NqLit = (SmallVec<[(usize, QueenKey); 4]>, [QueenKey; 3], bool);

fn nq_shape_of(v: &Value) -> Option<NqLit> {
    let Value::Vector(parts) = v else {
        return None;
    };
    let (Some(Value::Bool(hit)), Some(Value::Vector(conj)), Some(Value::Vector(gs))) =
        (parts.get(0), parts.get(1), parts.get(2))
    else {
        return None;
    };
    let conj: Vec<QueenKey> = conj
        .iter()
        .map(|k| queen_key_of(&k))
        .collect::<Option<_>>()?;
    let conj: [QueenKey; 3] = conj.try_into().ok()?;
    let gs: Vec<Value> = gs.iter().collect();
    let mut guards = SmallVec::new();
    for pair in gs.chunks(2) {
        let [Value::Int(set @ 0..=2), key] = pair else {
            return None;
        };
        guards.push((*set as usize, queen_key_of(key)?));
    }
    Some((guards, conj, hit))
}

/// `(__k-nq? n r cur s1 s2 s3)`: whether the kernel takes these
/// args (ints, a vector path, three sets, a row within `n`).
fn native_nq_ok(_: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    Ok(Value::Bool(match args {
        [
            Value::Int(n),
            Value::Int(r),
            Value::Vector(_),
            Value::Set(_),
            Value::Set(_),
            Value::Set(_),
        ] => r <= n,
        _ => false,
    }))
}

/// `(__k-nq n r cur s1 s2 s3 shape base-fn)`: the fused search
/// (`vm::nq_start`) with `base-fn` producing each solution's items.
fn native_nq(eval: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [a @ .., shape, base] = args else {
        return Err(NativeError::arity("clojure.core/__k-nq", args.len()));
    };
    let (guards, conj, hit) = nq_shape_of(shape).filter(|_| a.len() == 6).ok_or_else(|| {
        NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-nq: malformed shape".into(),
        )
    })?;
    let base = Arc::new(NqBase::Fn(base.clone()));
    match nq_start(eval, a, &guards, &conj, hit, &base) {
        Some(out) => out.map_err(crate::ns::signal_to_native),
        None => Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-nq: declined args".into(),
        )),
    }
}

// ---- memoized recursion --------------------------------------------

/// `(if (__k-memo-has? ID a…) (__k-memo-hit ID) (__k-memo-put ID a…
/// ORIGINAL))` for a pure self-recursive arity over symbol params
/// (see `vm::memo_rec_match`); `ID` names the program site's table.
/// A table keys only scalars and short strings (`vm::memo_keyable`):
/// an arity using a param as a collection gets no wrapper (no call
/// could key), and one reading a param as a sequence (`nth`,
/// `first`, a vector pattern…) memoizes only while each such param
/// is a string, `(if (string? a…) MEMO ORIGINAL)`: a fn threading a
/// tree or table through its calls pays an inline type test, not
/// two probes per call.
fn memo_rewrite(eval: &mut Evaluator, arity: &Arity, self_id: u64) -> Option<Expr> {
    let shape = memo_rec_match(arity, 0)?;
    if shape.self_var.id != self_id
        || arity.rest.is_some()
        || arity.fixed.is_empty()
        || !arity.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_)))
    {
        return None;
    }
    let seq_params = memo_seq_params(&arity.body, arity.fixed.len())?;
    let id = NEXT_MEMO_SITE.fetch_add(1, Ordering::Relaxed);
    let ps: Vec<String> = (0..arity.fixed.len()).map(|i| format!("a{i}")).collect();
    let ps = ps.join(" ");
    let memo = format!(
        "(if (clojure.core/__k-memo-has? {id} {ps})
           (clojure.core/__k-memo-hit {id})
           (clojure.core/__k-memo-put {id} {ps} :body))"
    );
    let guarded = match strings_test(&seq_params) {
        Some(test) => format!("(if {test} {memo} :body)"),
        None => memo,
    };
    let mut out = template_body(eval, &format!("(fn* [{ps}] {guarded})"))?;
    splice_with(&mut out, &[("body", arity_body(arity))]);
    Some(out)
}

/// Core fns whose first arg is a collection that is never a string:
/// a param passed first to one keys no memo call.
const COLL_ONLY_FNS: [&str; 18] = [
    "conj",
    "assoc",
    "dissoc",
    "disj",
    "update",
    "update-in",
    "assoc-in",
    "merge",
    "into",
    "keys",
    "vals",
    "peek",
    "pop",
    "subvec",
    "conj!",
    "assoc!",
    "transient",
    "persistent!",
];

/// Core fns reading their first arg as a sequence or by index, a
/// string included.
const SEQ_READ_FNS: [&str; 16] = [
    "nth",
    "get",
    "get-in",
    "first",
    "second",
    "last",
    "rest",
    "next",
    "nthrest",
    "nthnext",
    "butlast",
    "ffirst",
    "count",
    "seq",
    "empty?",
    "contains?",
];

/// The params (of `n`) a memo arity's `body` reads as a sequence, in
/// slot order; `None` when it uses one as a collection only (a map
/// pattern, or the first arg of a [`COLL_ONLY_FNS`] fn).
fn memo_seq_params(body: &[Expr], n: usize) -> Option<Vec<usize>> {
    let mut uses = ParamUses {
        n,
        seq: std::collections::BTreeSet::new(),
        coll: false,
    };
    for e in body {
        walk_ref(e, &mut |x| uses.visit(x));
    }
    (!uses.coll).then(|| uses.seq.into_iter().collect())
}

/// How a memo arity's body uses its `n` params (see
/// [`memo_seq_params`]).
struct ParamUses {
    n: usize,
    seq: std::collections::BTreeSet<usize>,
    coll: bool,
}

impl ParamUses {
    fn param(&self, e: &Expr) -> Option<usize> {
        match e {
            Expr::Local(i) if *i < self.n => Some(*i),
            _ => None,
        }
    }

    fn visit(&mut self, e: &Expr) {
        match e {
            Expr::Let { bindings, .. } | Expr::Loop { bindings, .. } => {
                for (pat, init) in bindings {
                    self.binding(pat, init);
                }
            }
            Expr::DirectNative(call) => self.call(call),
            _ => {}
        }
    }

    /// A pattern bound straight from a param.
    fn binding(&mut self, pat: &Pattern, init: &Expr) {
        match (pat, self.param(init)) {
            (Pattern::Map(_), Some(_)) => self.coll = true,
            (Pattern::Vec(_), Some(i)) => {
                self.seq.insert(i);
            }
            _ => {}
        }
    }

    /// A core call taking a param first.
    fn call(&mut self, call: &crate::expr::DirectCall) {
        let Some(i) = call.args.first().and_then(|a| self.param(a)) else {
            return;
        };
        let name = crate::vm_ops::core_name(call).unwrap_or_default();
        if COLL_ONLY_FNS.contains(&name) {
            self.coll = true;
        } else if SEQ_READ_FNS.contains(&name) {
            self.seq.insert(i);
        }
    }
}

/// `f` on `e` and each expression under it, parents first.
fn walk_ref<'a>(e: &'a Expr, f: &mut dyn FnMut(&'a Expr)) {
    f(e);
    for_each_child(e, &mut |c| walk_ref(c, f));
}

/// `(string? a…)` of each param in `seq`, joined by nested `if`s
/// (no `and`: its let would take the slot the body's first local
/// was analyzed in); `None` for none.
fn strings_test(seq: &[usize]) -> Option<String> {
    let (last, rest) = seq.split_last()?;
    let mut test = format!("(clojure.core/string? a{last})");
    for i in rest.iter().rev() {
        test = format!("(if (clojure.core/string? a{i}) {test} false)");
    }
    Some(test)
}

/// Memo site ids handed out by [`memo_rewrite`] (one table each).
static NEXT_MEMO_SITE: AtomicI64 = AtomicI64::new(0);

/// One memoized site's state (as `vm::try_memo_rec` keeps per
/// compiled fn): the table, the miss depth, the capacity switch.
struct MemoSite {
    table: Mutex<MemoRecTable>,
    depth: AtomicU64,
    disabled: AtomicBool,
    probes: AtomicU64,
}

/// Keyable probes a site answers as misses before its table opens: a
/// recursion of fewer calls cannot repay hashing and storing every
/// call, and one of more runs at most this many calls unmemoized
/// (memoizing a pure fn never changes its answers).
const MEMO_WARMUP: u64 = 64;

impl MemoSite {
    fn new() -> Self {
        MemoSite {
            table: Mutex::new(MemoRecTable::new()),
            depth: AtomicU64::new(0),
            disabled: AtomicBool::new(false),
            probes: AtomicU64::new(0),
        }
    }

    /// Whether the table answers and records calls: past its warm-up
    /// and under capacity.
    fn open(&self) -> bool {
        self.probes.load(Ordering::Relaxed) >= MEMO_WARMUP && !self.disabled.load(Ordering::Relaxed)
    }
}

/// Sites by id: a program's own (numbered from 0) in a fixed table,
/// read without a lock; any other id in a map of leaked sites.
static MEMO_SLOTS: [OnceLock<MemoSite>; 32] = [const { OnceLock::new() }; 32];
static MEMO_MORE: Mutex<Option<HashMap<i64, &'static MemoSite>>> = Mutex::new(None);

fn memo_site(id: i64) -> &'static MemoSite {
    if let Some(slot) = usize::try_from(id).ok().and_then(|i| MEMO_SLOTS.get(i)) {
        return slot.get_or_init(MemoSite::new);
    }
    let mut more = MEMO_MORE.lock().unwrap_or_else(|e| e.into_inner());
    more.get_or_insert_with(HashMap::new)
        .entry(id)
        .or_insert_with(|| Box::leak(Box::new(MemoSite::new())))
}

thread_local! {
    /// The answer the last `__k-memo-has?` hit found, for the
    /// `__k-memo-hit` its `if` evaluates next.
    static LAST_HIT: RefCell<Option<Value>> = const { RefCell::new(None) };
}

/// A memo call's site id and its key args, when the interpreter's
/// probe would key on every one (see `vm::memo_keyable`).
fn memo_key(args: &[Value]) -> Result<(i64, Option<&[Value]>), NativeError> {
    let [Value::Int(id), key @ ..] = args else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-memo: no site id".into(),
        ));
    };
    Ok((*id, key.iter().all(crate::vm::memo_keyable).then_some(key)))
}

/// `(__k-memo-has? id a…)`: a hit stashes its answer for
/// `__k-memo-hit`; a miss enters the site (its `put` leaves).
fn native_memo_has(_: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let (id, Some(key)) = memo_key(args)? else {
        return Ok(Value::Bool(false));
    };
    let site = memo_site(id);
    if site.probes.fetch_add(1, Ordering::Relaxed) >= MEMO_WARMUP
        && !site.disabled.load(Ordering::Relaxed)
    {
        let table = site.table.lock().unwrap_or_else(|e| e.into_inner());
        let hit = table.map.get(key).cloned();
        drop(table);
        if let Some(v) = hit {
            LAST_HIT.with(|h| *h.borrow_mut() = Some(v));
            return Ok(Value::Bool(true));
        }
    }
    site.depth.fetch_add(1, Ordering::Relaxed);
    Ok(Value::Bool(false))
}

/// `(__k-memo-hit id)`: the answer the preceding `has?` found.
fn native_memo_hit(_: &mut Evaluator, _: &[Value]) -> Result<Value, NativeError> {
    LAST_HIT.with(|h| h.borrow_mut().take()).ok_or_else(|| {
        NativeError::new(
            ThrowClass::IllegalStateException,
            "__k-memo-hit: no hit".into(),
        )
    })
}

/// `(__k-memo-put id a… v)`: leave the site, recording `v` (see
/// `vm::memo_store`); returns `v`.
fn native_memo_put(_: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [args @ .., out] = args else {
        return Err(NativeError::arity("clojure.core/__k-memo-put", 0));
    };
    let (id, Some(key)) = memo_key(args)? else {
        return Ok(out.clone());
    };
    let site = memo_site(id);
    let outermost = site.depth.fetch_sub(1, Ordering::Relaxed) == 1;
    if !site.open() {
        return Ok(out.clone());
    }
    let key = key.iter().cloned().collect();
    memo_store(&site.table, outermost, &site.disabled, key, Ok(out.clone()))
        .map_err(crate::ns::signal_to_native)
}

// ---- RED gateway ---------------------------------------------------

/// `(__k-redgw DRIVER INIT COLL SCALE M NAMES)` for a RED-gateway
/// reduce whose callees are the program's own advance/arrive defns
/// (see `vm::redgw_static_match`); `NAMES` is the program's keys,
/// verdict lines and LCG constants as a literal.
fn redgw_rewrite(
    eval: &mut Evaluator,
    call: &crate::expr::DirectCall,
    arity_of: &dyn Fn(u64) -> Option<Arity>,
) -> Option<Expr> {
    let (scale, m, names) = redgw_static_match(call, arity_of)?;
    let mut out = template_body(
        eval,
        "(fn* [] (clojure.core/__k-redgw :f :init :coll :scale :m :names))",
    )?;
    let mut items: Vec<Value> = names.keys.clone();
    items.extend([
        names.drop_s.clone(),
        names.enq_s.clone(),
        Value::Int(names.lcg.0),
        Value::Int(names.lcg.1),
    ]);
    let names = Value::Vector(Vector::from_vec(items));
    splice_with(
        &mut out,
        &[
            ("f", call.args[0].clone()),
            ("init", call.args[1].clone()),
            ("coll", call.args[2].clone()),
            ("scale", Expr::Global(scale.clone())),
            ("m", Expr::Global(m.clone())),
            ("names", Expr::Literal(names.clone())),
        ],
    );
    Some(out)
}

/// The [`RedNames`] a `__k-redgw` literal encodes (12 keys, the two
/// lines, the LCG pair).
fn red_names_of(v: &Value) -> Option<RedNames> {
    let Value::Vector(items) = v else {
        return None;
    };
    let items: Vec<Value> = items.iter().collect();
    let [keys @ .., drop_s, enq_s, Value::Int(a), Value::Int(c)] = items.as_slice() else {
        return None;
    };
    (keys.len() == 12).then(|| RedNames {
        keys: keys.to_vec(),
        drop_s: drop_s.clone(),
        enq_s: enq_s.clone(),
        lcg: (*a, *c),
    })
}

/// `(__k-redgw driver init coll scale m names)`: the kernel walk
/// (see `vm::redgw_exec`).
fn native_redgw(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [fv, acc, coll, scale, m, names] = args else {
        return Err(NativeError::arity("clojure.core/__k-redgw", args.len()));
    };
    let names = red_names_of(names).ok_or_else(|| {
        NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-redgw: malformed names".into(),
        )
    })?;
    redgw_exec(
        ev,
        fv.clone(),
        acc.clone(),
        coll.clone(),
        (scale, m),
        &names,
    )
}

// ---- probe table ---------------------------------------------------

/// A probe-table let (see `vm::probe_table_shape`): the table
/// binding becomes `(if (__k-probe-ok? E Q G P C0 J0 K0) nil INIT)`
/// and its one probe `(get t KEY)` becomes `(__k-probe-get t J0 Q C0
/// G P KEY)`, which scans the progression while the table is
/// unbuilt. The operands must be ints or locals bound before the
/// table (the interpreter reads them after every binding; here
/// the choice happens at the table's own binding).
fn probe_rewrite(
    eval: &mut Evaluator,
    bindings: &mut [(Pattern, Expr)],
    body: &mut [Expr],
) -> Option<()> {
    let base = probe_base(bindings, body)?;
    let shape = probe_table_shape(bindings, body, base)?;
    let tpos = shape.table_pos;
    let tslot = base + tpos;
    let ops = [
        shape.e, shape.q, shape.g, shape.p, shape.c0, shape.j0, shape.k0,
    ];
    if !ops.iter().all(|e| probe_early(e, tslot)) {
        return None;
    }
    let ops = ops.map(Expr::clone);
    let mut guard = template_body(
        eval,
        "(fn* [] (if (clojure.core/__k-probe-ok? :e :q :g :p :c0 :j0 :k0) nil :init))",
    )?;
    let probe = template_body(
        eval,
        "(fn* [] (clojure.core/__k-probe-get :t :j0 :q :c0 :g :p :key))",
    )?;
    let init = bindings[tpos].1.clone();
    splice(&mut guard, &mut |k| match k {
        "init" => Some(init.clone()),
        _ => probe_fill(k, &ops, tslot),
    });
    bindings[tpos].1 = guard;
    for x in body.iter_mut() {
        walk_mut(x, &mut |x| probe_get_rewrite(x, tslot, &probe, &ops));
    }
    Some(())
}

/// The probe operands' placeholder names, in `probe_rewrite`'s
/// operand order.
const PROBE_NAMES: [&str; 7] = ["e", "q", "g", "p", "c0", "j0", "k0"];

/// Whether a probe operand is an int or a local bound before the
/// table (slot `tslot`).
fn probe_early(e: &Expr, tslot: usize) -> bool {
    match e {
        Expr::Literal(Value::Int(_)) => true,
        Expr::Local(i) => *i < tslot,
        _ => false,
    }
}

/// A probe template placeholder: an operand, or `t` the table.
fn probe_fill(k: &str, ops: &[Expr; 7], tslot: usize) -> Option<Expr> {
    if k == "t" {
        return Some(Expr::Local(tslot));
    }
    let i = PROBE_NAMES.iter().position(|n| *n == k)?;
    Some(ops[i].clone())
}

/// Replace `x` when it is the table's `(get t KEY)` probe with the
/// filled `probe` template (`true` once replaced).
fn probe_get_rewrite(x: &mut Expr, tslot: usize, probe: &Expr, ops: &[Expr; 7]) -> bool {
    let Expr::DirectNative(get) = x else {
        return false;
    };
    let [Expr::Local(t), key] = get.args.as_slice() else {
        return false;
    };
    if *t != tslot || crate::vm_ops::core_name(get) != Some("get") {
        return false;
    }
    let key = key.clone();
    let mut new = probe.clone();
    splice(&mut new, &mut |k| match k {
        "key" => Some(key.clone()),
        _ => probe_fill(k, ops, tslot),
    });
    *x = new;
    true
}

/// A probe-table let's `base` slot, from its digit loop's test
/// `(>= dk e)` (`dk` is the first slot past the let's bindings;
/// the shape match checks every other index against it).
fn probe_base(bindings: &[(Pattern, Expr)], body: &[Expr]) -> Option<usize> {
    let [Expr::Loop { body: d_body, .. }] = body else {
        return None;
    };
    let [Expr::If { test, .. }] = &d_body[..] else {
        return None;
    };
    let Expr::DirectNative(ge) = test.as_ref() else {
        return None;
    };
    let Some(Expr::Local(dk)) = ge.args.first() else {
        return None;
    };
    dk.checked_sub(bindings.len())
}

/// `(__k-probe-ok? e q g p c0 j0 k0)`: whether the scan replaces
/// the table (`vm::table_probe_exact`, at most eight probes).
fn native_probe_ok(_: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let ok = match args {
        [
            Value::Int(e),
            Value::Int(_q),
            Value::Int(g),
            Value::Int(p),
            Value::Int(c0),
            Value::Int(_j0),
            Value::Int(k0),
        ] => *e <= 8 && table_probe_exact(*g, *p, *c0, *k0),
        _ => false,
    };
    Ok(Value::Bool(ok))
}

/// `(__k-probe-get t j0 q c0 g p key)`: an unbuilt (`nil`) table
/// scans the progression (`vm::table_probe_scan`); a built one is
/// `(get t key)`.
fn native_probe_get(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    match args {
        [
            Value::Nil,
            Value::Int(j0),
            Value::Int(q),
            Value::Int(c0),
            Value::Int(g),
            Value::Int(p),
            key,
        ] => Ok(match key {
            Value::Int(t) => {
                table_probe_scan(*j0, *q, *c0, *g, *p, *t).map_or(Value::Nil, Value::Int)
            }
            _ => Value::Nil,
        }),
        [t, _, _, _, _, _, key] if !matches!(t, Value::Nil) => {
            crate::coll::native_get(ev, &[t.clone(), key.clone()])
        }
        _ => Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-probe-get: declined args".into(),
        )),
    }
}

// ---- partition tree ------------------------------------------------

/// `(__k-pt pts idx SHAPE (fn* [pts idx] BODY))` for a partition
/// build arity (see `vm::pt_build_shape`) whose bisect and
/// triangle helpers are the program's own defns of the matched
/// shapes over core `min`/`max`; `SHAPE` holds the map keys and
/// flags, the callback runs the ordinary body for exotic nodes.
fn pt_rewrite(eval: &mut Evaluator, arity: &Arity, self_id: u64, fns: &ProgramFns) -> Option<Expr> {
    let shape = pt_build_shape(arity, 0)?;
    if shape.self_var.id != self_id {
        return None;
    }
    pt_helpers_ok(&shape, fns)?;
    let mut items: Vec<Value> = shape.leaf_keys.to_vec();
    items.extend([shape.leaf_flag.clone(), shape.leaf_count.clone()]);
    items.extend(shape.node_keys.iter().cloned());
    items.extend([shape.node_flag.clone(), shape.wleaf_kw.clone()]);
    let lit = Value::Vector(Vector::from_vec(items));
    let body = shifted(&arity.body[0], 2)?;
    let mut out = template_body(
        eval,
        "(fn* [a0 a1] (clojure.core/__k-pt a0 a1 :shape (fn* [b0 b1] :body)))",
    )?;
    splice_with(
        &mut out,
        &[
            ("shape", Expr::Literal(lit.clone())),
            ("body", body.clone()),
        ],
    );
    Some(out)
}

/// A partition build's helpers, defined once with their shapes: the
/// bisect, and the triangle over core `min`/`max`/`min`/`max`.
fn pt_helpers_ok(shape: &crate::vm::PtBuild, fns: &ProgramFns) -> Option<()> {
    let code = |v: &clj_value::Var| fns.get(&v.id).cloned();
    pt_bisect_shape(kd_find_arity(&code(&shape.bisect_var), 3)?)?;
    let tri_code = code(&shape.tri_var);
    let tri = pt_triangle_shape(kd_find_arity(&tri_code, 2)?)?;
    let roles = ["min", "max", "min", "max"];
    let core = tri
        .minmax
        .iter()
        .zip(roles)
        .all(|(v, r)| is_core(v) && v.sym.name() == r);
    core.then_some(())
}

/// `(__k-pt pts idx shape body-fn)`: the native partition build
/// (`vm::pt_build`), the callback for exotic nodes.
fn native_pt(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [pts, idx, Value::Vector(shape), body] = args else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-pt: declined args".into(),
        ));
    };
    let v: Vec<Value> = shape.iter().collect();
    let [
        l0,
        l1,
        l2,
        leaf_flag,
        leaf_count,
        n0,
        n1,
        n2,
        node_flag,
        wleaf,
    ] = v.as_slice()
    else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-pt: malformed shape".into(),
        ));
    };
    let ctx = PtCtx {
        pts: pts.clone(),
        leaf_keys: [l0.clone(), l1.clone(), l2.clone()],
        leaf_flag: leaf_flag.clone(),
        leaf_count: leaf_count.clone(),
        node_keys: [n0.clone(), n1.clone(), n2.clone()],
        node_flag: node_flag.clone(),
        wleaf: wleaf.clone(),
        body: KernBody::Fn(body.clone()),
    };
    pt_build(ev, &ctx, idx).map_err(crate::ns::signal_to_native)
}

// ---- kd range search -----------------------------------------------

/// `(let* [result (if (__k-kd? n q… b…) (__k-kd n q… b… SHAPE) nil)]
/// (if result result ORIGINAL))` for a kd-visit arity (see
/// `vm::kd_static_match`). The native returns nil when a runtime value
/// is outside the specialized map shape, leaving the ordinary body as
/// the fallback rather than calling back into the interpreter.
fn kd_rewrite(eval: &mut Evaluator, arity: &Arity, self_id: u64, fns: &ProgramFns) -> Option<Expr> {
    let (shape, rep) = kd_static_match(arity, &|id| fns.get(&id).cloned())?;
    if shape.self_var.id != self_id {
        return None;
    }
    let kw = |k: &clj_value::Keyword| Value::Keyword(k.clone());
    let mut items = vec![
        kw(&shape.leaf_kw),
        kw(&shape.pt_kw),
        kw(&shape.split_kw),
        kw(&shape.axis_kw),
    ];
    for arm in shape.arms.iter().flatten() {
        let mut a = vec![kw(&arm.kid_kw)];
        a.extend(
            arm.updates
                .iter()
                .map(|(slot, inc)| Value::Int(*slot as i64 * 2 + i64::from(*inc))),
        );
        items.push(Value::Vector(Vector::from_vec(a)));
    }
    items.extend([kw(&rep.leaf), kw(&rep.pt), kw(&rep.left), kw(&rep.right)]);
    let lit = Value::Vector(Vector::from_vec(items));
    let fallback = shifted_from(&arity.body[0], 9, 1)?;
    let a = "a0 a1 a2 a3 a4 a5 a6 a7 a8";
    let mut out = template_body(
        eval,
        &format!(
            "(fn* [{a}]
               (let* [kd-result
                      (if (clojure.core/__k-kd? {a})
                        (clojure.core/__k-kd {a} :shape)
                        nil)]
                 (if kd-result kd-result :fallback)))"
        ),
    )?;
    splice_with(
        &mut out,
        &[
            ("shape", Expr::Literal(lit.clone())),
            ("fallback", fallback),
        ],
    );
    Some(out)
}

/// The AOT KD kernel needs only the statically matched map fields. In
/// particular, it does not carry an evaluator callback for exotic values:
/// those make the native return nil and the generated caller runs its
/// ordinary body.
struct KdAotCtx {
    q: [i64; 4],
    leaf: Value,
    pt: Value,
    split: Value,
    axis: Value,
    arms: [[KdArmRt; 2]; 2],
    rep_leaf: Value,
    rep_pt: Value,
    rep_left: Value,
    rep_right: Value,
}

/// Read a statically matched KD keyword from an ordinary map. AOT KD
/// shapes contain only keyword keys, so avoid the general `get_of` dispatch
/// (which also links transient and lazy collection lookups into the binary).
fn kd_aot_get(node: &Value, key: &Value) -> Option<Value> {
    let Value::Map(map) = node else {
        return None;
    };
    if map.is_sorted() || !crate::vm_intrinsics::is_lookup_key(key) {
        return None;
    }
    Some(map.get(key).cloned().unwrap_or(Value::Nil))
}

/// `(__k-kd? n q… b…)`: int query bounds and int-or-nil box
/// bounds (`vm::kd_exec_regs`).
fn native_kd_ok(_: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    Ok(Value::Bool(args.len() == 9 && kd_exec_regs(args).is_some()))
}

/// The map fields and traversal arms a `__k-kd` shape literal encodes.
fn kd_ctx_of(shape: &Value, q: [i64; 4]) -> Option<KdAotCtx> {
    let Value::Vector(v) = shape else {
        return None;
    };
    (v.len() == 12).then_some(())?;
    let at = |i: usize| v.get(i).unwrap_or(Value::Nil);
    Some(KdAotCtx {
        q,
        leaf: at(0),
        pt: at(1),
        split: at(2),
        axis: at(3),
        arms: [
            [kd_arm(&at(4))?, kd_arm(&at(5))?],
            [kd_arm(&at(6))?, kd_arm(&at(7))?],
        ],
        rep_leaf: at(8),
        rep_pt: at(9),
        rep_left: at(10),
        rep_right: at(11),
    })
}

/// One shape arm `[kid update…]` (each update `2·pos + inc?`), read
/// in place: the visit decodes four per call.
fn kd_arm(a: &Value) -> Option<KdArmRt> {
    let Value::Vector(a) = a else {
        return None;
    };
    let kid = a.get(0)?;
    let mut updates = crate::vm::KdUpdates::new();
    for u in a.iter().skip(1) {
        let Value::Int(u) = u else {
            return None;
        };
        if u < 0 {
            return None;
        }
        let slot = usize::try_from(u / 2).ok()?;
        if slot >= 4 {
            return None;
        }
        updates.push((slot, u % 2 == 1));
    }
    Some(KdArmRt { kid, updates })
}

fn kd_aot_disjoint(lo: Option<i64>, hi: Option<i64>, rl: i64, rh: i64) -> bool {
    hi.is_some_and(|h| h < rl) || lo.is_some_and(|l| l > rh)
}

fn kd_aot_inside(lo: Option<i64>, hi: Option<i64>, rl: i64, rh: i64) -> bool {
    matches!((lo, hi), (Some(l), Some(h)) if l >= rl && h <= rh)
}

/// Collect a fully covered subtree using the report fields in the matched
/// shape. Return false for any value that needs the ordinary Clojure path.
fn kd_aot_report(ctx: &KdAotCtx, node: &Value, out: &mut Vec<Value>) -> bool {
    let Some(leaf) = kd_aot_get(node, &ctx.rep_leaf) else {
        return false;
    };
    if !matches!(leaf, Value::Nil | Value::Bool(false)) {
        let Some(pt) = kd_aot_get(node, &ctx.rep_pt) else {
            return false;
        };
        out.push(pt);
        return true;
    }
    for key in [&ctx.rep_left, &ctx.rep_right] {
        let Some(child) = kd_aot_get(node, key) else {
            return false;
        };
        if !kd_aot_report(ctx, &child, out) {
            return false;
        }
    }
    true
}

/// Visit one subtree. Unsupported nodes return false so the caller can
/// discard partial results and run the original body once.
fn kd_aot_visit(
    ctx: &KdAotCtx,
    node: &Value,
    bounds: [Option<i64>; 4],
    out: &mut Vec<Value>,
) -> bool {
    if kd_aot_disjoint(bounds[0], bounds[1], ctx.q[0], ctx.q[1])
        || kd_aot_disjoint(bounds[2], bounds[3], ctx.q[2], ctx.q[3])
    {
        return true;
    }
    if kd_aot_inside(bounds[0], bounds[1], ctx.q[0], ctx.q[1])
        && kd_aot_inside(bounds[2], bounds[3], ctx.q[2], ctx.q[3])
    {
        return kd_aot_report(ctx, node, out);
    }
    let Some(leaf) = kd_aot_get(node, &ctx.leaf) else {
        return false;
    };
    if matches!(leaf, Value::Nil | Value::Bool(false)) {
        return kd_aot_visit_split(ctx, node, bounds, out);
    }
    let Some(Value::Vector(point)) = kd_aot_get(node, &ctx.pt) else {
        return false;
    };
    let (Some(x), Some(y)) = (point.get_int(0), point.get_int(1)) else {
        return false;
    };
    let (Some(x2), Some(y2)) = (x.checked_mul(2), y.checked_mul(2)) else {
        return false;
    };
    if ctx.q[0] <= x2 && x2 <= ctx.q[1] && ctx.q[2] <= y2 && y2 <= ctx.q[3] {
        out.push(Value::Vector(Vector::from_vec(vec![
            Value::Int(x),
            Value::Int(y),
        ])));
    }
    true
}

fn kd_aot_visit_split(
    ctx: &KdAotCtx,
    node: &Value,
    bounds: [Option<i64>; 4],
    out: &mut Vec<Value>,
) -> bool {
    let (Some(Value::Int(split)), Some(Value::Int(axis))) =
        (kd_aot_get(node, &ctx.split), kd_aot_get(node, &ctx.axis))
    else {
        return false;
    };
    let Some(split2) = split.checked_mul(2) else {
        return false;
    };
    let arm = usize::from(axis != 0);
    for child in &ctx.arms[arm] {
        let Some(child_node) = kd_aot_get(node, &child.kid) else {
            return false;
        };
        let mut next_bounds = bounds;
        for (slot, inc) in &child.updates {
            if *slot >= next_bounds.len() {
                return false;
            }
            next_bounds[*slot] = Some(if *inc { split2 + 1 } else { split2 });
        }
        if !kd_aot_visit(ctx, &child_node, next_bounds, out) {
            return false;
        }
    }
    true
}

/// `(__k-kd n q… b… shape)`: a self-contained native walk. Nil means the
/// input tree needs the ordinary function body and does not invoke the
/// evaluator from the AOT binary.
fn native_kd(_: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let declined = || {
        NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-kd: declined args".into(),
        )
    };
    let [regs @ .., shape] = args else {
        return Err(declined());
    };
    let (node, q, b) = (regs.len() == 9)
        .then(|| kd_exec_regs(regs))
        .flatten()
        .ok_or_else(declined)?;
    let ctx = kd_ctx_of(shape, q).ok_or_else(declined)?;
    #[cfg(test)]
    KD_AOT_RAN.fetch_add(1, Ordering::Relaxed);
    let mut out = Vec::new();
    if kd_aot_visit(&ctx, &node, b, &mut out) {
        Ok(Value::Vector(Vector::from_vec(out)))
    } else {
        Ok(Value::Nil)
    }
}

// ---- loop kernels --------------------------------------------------

/// A kernel-shaped `loop` at visible count `vis`, rewritten to its
/// kernel call (see [`bfs_rewrite`]).
fn loop_rewrite(eval: &mut Evaluator, e: &Expr, vis: usize) -> Option<Expr> {
    let Expr::Loop { bindings, body } = e else {
        return prefix_rewrite(eval, e, vis).or_else(|| idiom_rewrite(eval, e, vis));
    };
    if let Ok(two) = <&[(Pattern, Expr); 2]>::try_from(bindings.as_slice()) {
        let out = bfs_rewrite(eval, two, body, vis)
            .or_else(|| ts_rewrite(eval, two, body, vis))
            .or_else(|| mrow_rewrite(eval, two, body, vis));
        if out.is_some() {
            return out;
        }
    }
    argmin_rewrite(eval, e, bindings, body, vis)
}

/// A two-binding loop's ordinary road as a callback: `(fn* [a b]
/// (loop [x a y b] BODY'))`, the loop's own slots moved past the
/// callback's params (enclosing locals stay).
fn loop_callback(
    eval: &mut Evaluator,
    bindings: &[(Pattern, Expr); 2],
    body: &[Expr],
    vis: usize,
) -> Option<Expr> {
    let [(p0, _), (p1, _)] = bindings;
    let mut inner = Vec::with_capacity(body.len());
    for x in body.iter() {
        inner.push(shifted_from(x, vis, 2)?);
    }
    let lp = Expr::Loop {
        bindings: vec![
            (p0.clone(), Expr::Local(vis)),
            (p1.clone(), Expr::Local(vis + 1)),
        ],
        body: inner.into(),
    };
    let mut out = template_body(eval, "(fn* [] (fn* [a b] :loop))")?;
    splice_with(&mut out, &[("loop", lp)]);
    Some(out)
}

/// `(__k-bfs Q0 D0 ADJ CALLBACK)` for a BFS distance loop (see
/// `vm::bfs_shape`).
fn bfs_rewrite(
    eval: &mut Evaluator,
    bindings: &[(Pattern, Expr); 2],
    body: &[Expr],
    vis: usize,
) -> Option<Expr> {
    let shape = bfs_shape(bindings, body, vis)?;
    let (q0, d0, adj) = (
        shape.q_init.clone(),
        shape.d_init.clone(),
        shape.adj.clone(),
    );
    let callback = loop_callback(eval, bindings, body, vis)?;
    let mut out = template_body(eval, "(fn* [] (clojure.core/__k-bfs :q0 :d0 :adj :cb))")?;
    splice_with(
        &mut out,
        &[
            ("q0", q0.clone()),
            ("d0", d0.clone()),
            ("adj", adj.clone()),
            ("cb", callback.clone()),
        ],
    );
    Some(out)
}

/// `(__k-bfs q0 d0 adj callback)`: the native distances
/// (`vm_ops::bfs_distances`), else the ordinary loop seeded with
/// the evaluated inits.
fn native_bfs(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [q0, d0, adj, callback] = args else {
        return Err(NativeError::arity("clojure.core/__k-bfs", args.len()));
    };
    match crate::vm_ops::bfs_distances(q0, d0, adj) {
        Some(v) => Ok(v),
        None => ev
            .call(callback, &[q0.clone(), d0.clone()])
            .map_err(crate::ns::signal_to_native),
    }
}

/// `(__k-ts Q0 ACC0 TOMB CALLBACK)` for a level-order queue loop
/// (see `vm::ts_shape`).
fn ts_rewrite(
    eval: &mut Evaluator,
    bindings: &[(Pattern, Expr); 2],
    body: &[Expr],
    vis: usize,
) -> Option<Expr> {
    let shape = ts_shape(bindings, body, vis)?;
    let (q0, acc0, tomb) = (
        shape.q_init.clone(),
        shape.acc_init.clone(),
        shape.tomb.clone(),
    );
    let callback = loop_callback(eval, bindings, body, vis)?;
    let mut out = template_body(eval, "(fn* [] (clojure.core/__k-ts :q0 :acc0 :tomb :cb))")?;
    splice_with(
        &mut out,
        &[
            ("q0", q0.clone()),
            ("acc0", acc0.clone()),
            ("tomb", Expr::Literal(tomb.clone())),
            ("cb", callback.clone()),
        ],
    );
    Some(out)
}

/// `(__k-ts q0 acc0 tomb callback)`: the native drain
/// (`vm::ts_drain`), else the ordinary loop seeded with the state
/// it reached.
fn native_ts(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [q0, acc0, tomb, callback] = args else {
        return Err(NativeError::arity("clojure.core/__k-ts", args.len()));
    };
    match ts_drain(q0.clone(), acc0.clone(), tomb) {
        TsDrain::Done(v) => Ok(v),
        TsDrain::Seed(q, acc) => ev
            .call(callback, &[q, acc])
            .map_err(crate::ns::signal_to_native),
    }
}

// ---- preorder tree build --------------------------------------------

/// `(__k-tsb toks pos NULL (fn* [toks pos] BODY))` for a preorder
/// token tree build (see `vm::ts_build_shape`).
fn tsb_rewrite(eval: &mut Evaluator, arity: &Arity, self_id: u64) -> Option<Expr> {
    let shape = ts_build_shape(arity, 0)?;
    if shape.self_var.id != self_id {
        return None;
    }
    let null = Value::Str(shape.null_tok.to_string().into());
    let body = shifted(&arity.body[0], 2)?;
    let mut out = template_body(
        eval,
        "(fn* [a0 a1] (clojure.core/__k-tsb a0 a1 :null (fn* [b0 b1] :body)))",
    )?;
    splice_with(
        &mut out,
        &[
            ("null", Expr::Literal(null.clone())),
            ("body", body.clone()),
        ],
    );
    Some(out)
}

/// `(__k-tsb toks pos null callback)`: the native build
/// (`vm::ts_build_run`) over a token vector from a non-negative
/// int position, else the ordinary body.
fn native_tsb(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [toks, pos, null, callback] = args else {
        return Err(NativeError::arity("clojure.core/__k-tsb", args.len()));
    };
    if let (Value::Vector(t), Value::Int(p), Value::Str(n)) = (toks, pos, null) {
        if let Some(v) = usize::try_from(*p).ok().and_then(|i| ts_build_run(t, i, n)) {
            return Ok(v);
        }
    }
    ev.call(callback, &[toks.clone(), pos.clone()])
        .map_err(crate::ns::signal_to_native)
}

/// A matrix-row op as an int code (`+ - * /` = 0..3) and back.
fn mat_op_code(op: crate::vm_ops::MatOp) -> i64 {
    use crate::vm_ops::MatOp;
    match op {
        MatOp::Add => 0,
        MatOp::Sub => 1,
        MatOp::Mul => 2,
        MatOp::Div => 3,
    }
}

fn mat_op_of(v: &Value) -> Option<crate::vm_ops::MatOp> {
    use crate::vm_ops::MatOp;
    Some(match v {
        Value::Int(0) => MatOp::Add,
        Value::Int(1) => MatOp::Sub,
        Value::Int(2) => MatOp::Mul,
        Value::Int(3) => MatOp::Div,
        _ => return None,
    })
}

/// `(__k-mrow J0 SEED M I K F R1 R2 OPS CALLBACK)` for a matrix-row
/// loop (see `vm::mat_row_shape`): `OPS` is `[op op2 a-first
/// f-first r1-self r2-self]` (a self row reads the seed, its
/// operand passes `nil`); the hoisted operands must read only
/// locals bound before the loop.
fn mrow_rewrite(
    eval: &mut Evaluator,
    bindings: &[(Pattern, Expr); 2],
    body: &[Expr],
    vis: usize,
) -> Option<Expr> {
    let shape = mat_row_shape(bindings, body, vis)?;
    let r = vis + 1;
    let self_row = |x: &Expr| matches!(x, Expr::Local(i) if *i == r);
    let (r1_self, r2_self) = (self_row(shape.r1), self_row(shape.r2));
    let ops = Value::Vector(Vector::from_vec(vec![
        Value::Int(mat_op_code(shape.op)),
        Value::Int(mat_op_code(shape.op2)),
        Value::Bool(shape.a_first),
        Value::Bool(shape.f_first),
        Value::Bool(r1_self),
        Value::Bool(r2_self),
    ]));
    let row = |x: &Expr, own: bool| {
        if own {
            Expr::Literal(Value::Nil)
        } else {
            x.clone()
        }
    };
    let callback = loop_callback(eval, bindings, body, vis)?;
    let parts = [
        ("cb", callback),
        ("j0", shape.j_init.clone()),
        ("seed", shape.seed.clone()),
        ("m", shape.m.clone()),
        ("i", shape.i.clone()),
        ("k", shape.k.clone()),
        ("f", shape.f.clone()),
        ("r1", row(shape.r1, r1_self)),
        ("r2", row(shape.r2, r2_self)),
        ("ops", Expr::Literal(ops)),
    ];
    let mut out = template_body(
        eval,
        "(fn* [] (clojure.core/__k-mrow :j0 :seed :m :i :k :f :r1 :r2 :ops :cb))",
    )?;
    splice_with(&mut out, &parts);
    Some(out)
}

/// `(__k-mrow j0 seed m i k f r1 r2 ops callback)`: the native row
/// recompute (`vm::mat_row_native`), else the ordinary loop seeded
/// with `(j0, seed)`.
fn native_mrow(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [j0, seed, m, i, k, fv, r1, r2, Value::Vector(ops), callback] = args else {
        return Err(NativeError::arity("clojure.core/__k-mrow", args.len()));
    };
    let ops: Vec<Value> = ops.iter().collect();
    let [
        op,
        op2,
        Value::Bool(a_first),
        Value::Bool(f_first),
        Value::Bool(r1_self),
        Value::Bool(r2_self),
    ] = ops.as_slice()
    else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-mrow: malformed ops".into(),
        ));
    };
    let (Some(op), Some(op2)) = (mat_op_of(op), mat_op_of(op2)) else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-mrow: malformed ops".into(),
        ));
    };
    let vals = [j0, seed, m, i, k, fv].map(Value::clone);
    let r1 = (!r1_self).then_some(r1);
    let r2 = (!r2_self).then_some(r2);
    match mat_row_native(vals, r1, r2, (op, op2, *a_first, *f_first)) {
        Ok(v) => Ok(v),
        Err((j0, seed)) => ev
            .call(callback, &[j0, seed])
            .map_err(crate::ns::signal_to_native),
    }
}

/// An argmin element as a literal: `[0 p]`/`[1 p]` a cell of row
/// vector `p` at `i`/`b`, `2` the counter, `3` the best, `[4 n]` an
/// int.
fn argmin_elem_value(e: &crate::vm_ops::ArgminElem) -> Value {
    use crate::vm_ops::ArgminElem as A;
    let pair =
        |tag: i64, n: i64| Value::Vector(Vector::from_vec(vec![Value::Int(tag), Value::Int(n)]));
    match e {
        A::NthI(p) => pair(0, *p as i64),
        A::NthB(p) => pair(1, *p as i64),
        A::I => Value::Int(2),
        A::B => Value::Int(3),
        A::Lit(n) => pair(4, *n),
    }
}

fn argmin_elem_of(v: &Value) -> Option<crate::vm_ops::ArgminElem> {
    use crate::vm_ops::ArgminElem as A;
    match v {
        Value::Int(2) => return Some(A::I),
        Value::Int(3) => return Some(A::B),
        _ => {}
    }
    let Value::Vector(p) = v else {
        return None;
    };
    let (Some(Value::Int(tag)), Some(Value::Int(n)), 2) = (p.get(0), p.get(1), p.len()) else {
        return None;
    };
    let pos = || usize::try_from(n).ok();
    match tag {
        0 => Some(A::NthI(pos()?)),
        1 => Some(A::NthB(pos()?)),
        4 => Some(A::Lit(n)),
        _ => None,
    }
}

/// `(if (__k-argmin? M [DONE ARRS V…] NOW SHAPE) (__k-memo-hit)
/// LOOP)` for a best-index loop (see `vm::argmin_shape`); `SHAPE`
/// is `[i0 b0 [k…] [b…]]`. The loop stays as written for a decline
/// (the interpreter reruns it whole too).
fn argmin_rewrite(
    eval: &mut Evaluator,
    e: &Expr,
    bindings: &[(Pattern, Expr)],
    body: &[Expr],
    vis: usize,
) -> Option<Expr> {
    let shape = argmin_shape(bindings, body, vis)?;
    let mut row = vec![shape.done.clone(), shape.arrs.clone()];
    row.extend(shape.elem_vecs.iter().map(|x| (*x).clone()));
    let elems = |xs: &[crate::vm_ops::ArgminElem]| {
        Value::Vector(Vector::from_vec(xs.iter().map(argmin_elem_value).collect()))
    };
    let lit = Value::Vector(Vector::from_vec(vec![
        Value::Int(shape.i0),
        Value::Int(shape.b0),
        elems(&shape.k),
        elems(&shape.b_elems),
    ]));
    let (m, now) = (shape.m.clone(), shape.now.clone());
    let row = Expr::VecLit(row, None);
    let mut out = template_body(
        eval,
        "(fn* [] (if (clojure.core/__k-argmin? :m :row :now :shape) (clojure.core/__k-memo-hit) :loop))",
    )?;
    splice_with(
        &mut out,
        &[
            ("m", m.clone()),
            ("row", row.clone()),
            ("now", now.clone()),
            ("shape", Expr::Literal(lit.clone())),
            ("loop", e.clone()),
        ],
    );
    Some(out)
}

/// `(__k-argmin? m row now shape)`: whether the native select
/// (`vm_ops::argmin_select`) answers; its answer waits for
/// `__k-memo-hit`.
fn native_argmin_ok(_: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let malformed = || {
        NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-argmin?: malformed shape".into(),
        )
    };
    let [m, Value::Vector(row), now, Value::Vector(shape)] = args else {
        return Err(malformed());
    };
    // Read in place and decoded inline: the select runs once per
    // outer step.
    let (
        Some(Value::Int(i0)),
        Some(Value::Int(b0)),
        Some(Value::Vector(k)),
        Some(Value::Vector(b)),
        4,
    ) = (
        shape.get(0),
        shape.get(1),
        shape.get(2),
        shape.get(3),
        shape.len(),
    )
    else {
        return Err(malformed());
    };
    let decode = |v: &Vector| {
        v.iter()
            .map(|x| argmin_elem_of(&x))
            .collect::<Option<SmallVec<[_; 4]>>>()
    };
    let (Some(k), Some(b), Ok(i0)) = (decode(&k), decode(&b), usize::try_from(i0)) else {
        return Err(malformed());
    };
    let Value::Int(m) = m else {
        return Ok(Value::Bool(false));
    };
    let row: SmallVec<[Value; 8]> = row.iter().collect();
    match crate::vm_ops::argmin_select(&row, now, *m, i0, b0, &k, &b) {
        Some(best) => {
            LAST_HIT.with(|h| *h.borrow_mut() = Some(Value::Int(best)));
            Ok(Value::Bool(true))
        }
        None => Ok(Value::Bool(false)),
    }
}

// ---- prefix search --------------------------------------------------

/// `(__k-prefix COLL V2 N1 N2 PART PARTS (fn* [c] (some PRED' c)))`
/// for a `(some (fn [[a …]] (= (subvec a 0 n) (subvec v2 0 n)))
/// coll)` search (see `vm::some_prefix_eq`) whose row and bounds
/// read only locals outside the predicate.
fn prefix_rewrite(eval: &mut Evaluator, e: &Expr, vis: usize) -> Option<Expr> {
    let Expr::DirectNative(call) = e else {
        return None;
    };
    let shape = some_prefix_shape(call, vis)?;
    let mut again = call.clone();
    again.args = vec![shifted_from(shape.pred, vis, 1)?, Expr::Local(vis)];
    let again = Expr::DirectNative(again);
    let mut out = template_body(
        eval,
        "(fn* [] (clojure.core/__k-prefix :coll :v2 :n1 :n2 :part :parts (fn* [c] :again)))",
    )?;
    splice_with(
        &mut out,
        &[
            ("coll", shape.coll.clone()),
            ("v2", shape.v2.clone()),
            ("n1", shape.n1.clone()),
            ("n2", shape.n2.clone()),
            ("part", Expr::Literal(Value::Int(shape.part as i64))),
            ("parts", Expr::Literal(Value::Int(shape.parts as i64))),
            ("again", again.clone()),
        ],
    );
    Some(out)
}

/// `(__k-prefix coll v2 n1 n2 part parts callback)`: the native
/// prefix search (`coll::some_prefix_search`) for equal
/// non-negative int bounds, else the ordinary `some` over the
/// evaluated `coll`.
fn native_prefix(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [
        coll,
        v2,
        n1,
        n2,
        Value::Int(part),
        Value::Int(parts),
        callback,
    ] = args
    else {
        return Err(NativeError::arity("clojure.core/__k-prefix", args.len()));
    };
    let n = match (n1, n2) {
        (Value::Int(a), Value::Int(b)) if a == b => usize::try_from(*a).ok(),
        _ => None,
    };
    let shape = (usize::try_from(*part), usize::try_from(*parts));
    if let (Some(n), (Ok(part), Ok(parts))) = (n, shape) {
        use crate::coll::PrefixOut;
        match crate::coll::some_prefix_search(ev, coll.clone(), parts, part, v2, n)? {
            PrefixOut::Hit => return Ok(Value::Bool(true)),
            PrefixOut::Miss => return Ok(Value::Nil),
            PrefixOut::Decline => {}
        }
    }
    ev.call(callback, std::slice::from_ref(coll))
        .map_err(crate::ns::signal_to_native)
}

// ---- Baum-Welch accumulate / xis ------------------------------------

/// `(__k-bwacc a… KEYS (fn* [b…] BODY))` for a Baum-Welch accumulate
/// (see `vm::bw_accumulate_shape`), or `(__k-bwxis a… (fn* [b…]
/// BODY))` for an xis loop (`vm::bw_xis_shape`) whose xi-prod helper
/// is defined once with the helper shape.
fn bw_rewrite(eval: &mut Evaluator, arity: &Arity, fns: &ProgramFns) -> Option<Expr> {
    let (name, keys) = if let Some(shape) = bw_accumulate_shape(arity, 0) {
        let keys = Value::Vector(Vector::from_vec(shape.keys.to_vec()));
        ("__k-bwacc", Some(keys))
    } else {
        let shape = bw_xis_shape(arity, 0)?;
        let helper = Some(Arc::clone(fns.get(&shape.xiprod_var.id)?));
        bw_xiprod_shape(kd_find_arity(&helper, 8)?)?;
        ("__k-bwxis", None)
    };
    let body = shifted(&arity.body[0], 5)?;
    let keys_arg = if keys.is_some() { " :keys" } else { "" };
    let mut out = template_body(
        eval,
        &format!(
            "(fn* [a0 a1 a2 a3 a4] (clojure.core/{name} a0 a1 a2 a3 a4{keys_arg} (fn* [b0 b1 b2 b3 b4] :body)))"
        ),
    )?;
    let mut parts = vec![("body", body)];
    parts.extend(keys.map(|k| ("keys", Expr::Literal(k))));
    splice_with(&mut out, &parts);
    Some(out)
}

/// `(__k-bwacc ac s obs gam xi keys callback)`: the native
/// accumulate (`vm::bw_accumulate_run`), its ordinary body the
/// callback.
fn native_bwacc(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [ac, s, obs, gam, xi, Value::Vector(keys), callback] = args else {
        return Err(NativeError::arity("clojure.core/__k-bwacc", args.len()));
    };
    let keys: Vec<Value> = keys.iter().collect();
    let Ok(keys) = <[Value; 5]>::try_from(keys) else {
        return Err(NativeError::new(
            ThrowClass::IllegalArgumentException,
            "__k-bwacc: malformed keys".into(),
        ));
    };
    let ctx = BwAccCtx {
        keys,
        body: KernBody::Fn(callback.clone()),
    };
    bw_accumulate_run(ev, &ctx, ac, s, obs, gam, xi).map_err(crate::ns::signal_to_native)
}

/// `(__k-bwxis al be a b obs callback)`: the native xis
/// (`vm::bw_xis_run`), its ordinary body the callback.
fn native_bwxis(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [al, be, a, b, obs, callback] = args else {
        return Err(NativeError::arity("clojure.core/__k-bwxis", args.len()));
    };
    let ctx = BwXisCtx {
        body: KernBody::Fn(callback.clone()),
    };
    bw_xis_run(ev, &ctx, al, be, a, b, obs).map_err(crate::ns::signal_to_native)
}

// ---- core idioms ----------------------------------------------------

/// A core-idiom call the interpreter fuses (its VM compiler's
/// `try_doseq_print`, `try_trim_vector_tail`, `try_conj_disj`,
/// `try_vec_concat`, `try_mapv_map_str` and `try_some_map_kv`),
/// rewritten to the same native road at visible count `vis`.
fn idiom_rewrite(eval: &mut Evaluator, e: &Expr, vis: usize) -> Option<Expr> {
    let Expr::DirectNative(call) = e else {
        return None;
    };
    dprint_rewrite(eval, call, vis)
        .or_else(|| trim_rewrite(eval, call))
        .or_else(|| conjdisj_rewrite(eval, call))
        .or_else(|| vconcat_rewrite(eval, call))
        .or_else(|| mapvstr_rewrite(eval, call, vis))
        .or_else(|| somekv_rewrite(eval, call, vis))
}

/// `(__k-dprint COLL MASK PARTS)` for a printable doseq `(dorun
/// (map (fn [x] (print ARG)) COLL))` (see `vm::doseq_print_shape`):
/// `ARG` is the item itself (`MASK` nil) or a `str` of the item,
/// locals bound outside the fn and literals (`MASK` one boolean per
/// part, true for the item).
fn dprint_rewrite(
    eval: &mut Evaluator,
    call: &crate::expr::DirectCall,
    vis: usize,
) -> Option<Expr> {
    let (coll, _, _, arg) = doseq_print_shape(call)?;
    let (mask, parts) = dprint_parts(arg, vis)?;
    let mut out = template_body(
        eval,
        "(fn* [] (clojure.core/__k-dprint :coll :mask :parts))",
    )?;
    splice_with(
        &mut out,
        &[
            ("coll", coll.clone()),
            ("mask", Expr::Literal(mask)),
            ("parts", parts),
        ],
    );
    Some(out)
}

/// A printable doseq's arg (`x` at slot `vis`): the mask and the
/// parts vector (see [`dprint_rewrite`]).
fn dprint_parts(arg: &Expr, vis: usize) -> Option<(Value, Expr)> {
    if matches!(arg, Expr::Local(i) if *i == vis) {
        return Some((Value::Nil, Expr::Literal(Value::Nil)));
    }
    let Expr::DirectNative(str_call) = arg else {
        return None;
    };
    (crate::vm_ops::core_name(str_call) == Some("str")).then_some(())?;
    let mut mask = Vec::with_capacity(str_call.args.len());
    let mut parts = Vec::with_capacity(str_call.args.len());
    for p in &str_call.args {
        let item = matches!(p, Expr::Local(i) if *i == vis);
        let outer = matches!(p, Expr::Local(i) if *i < vis) || matches!(p, Expr::Literal(_));
        (item || outer).then_some(())?;
        mask.push(Value::Bool(item));
        parts.push(if item {
            Expr::Literal(Value::Nil)
        } else {
            p.clone()
        });
    }
    Some((
        Value::Vector(Vector::from_vec(mask)),
        Expr::VecLit(parts, None),
    ))
}

/// `(__k-dprint coll mask parts)`: each item of `coll` printed in
/// order, as the bare item (`mask` nil) or the `str` of `parts`
/// with the item where `mask` is true (`vm::doseq_print_rows`).
fn native_dprint(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [coll, mask, parts] = args else {
        return Err(NativeError::arity("clojure.core/__k-dprint", args.len()));
    };
    let hov: Option<Vec<Option<Value>>> = match (mask, parts) {
        (Value::Vector(mask), Value::Vector(parts)) => Some(
            mask.iter()
                .zip(parts.iter())
                .map(|(m, p)| (!m.is_truthy()).then_some(p))
                .collect(),
        ),
        _ => None,
    };
    doseq_print_rows(ev, coll.clone(), hov.as_deref()).map_err(crate::ns::signal_to_native)
}

/// `(__k-trim P V (fn* [] ORIGINAL))` for a suffix trim `(vec
/// (reverse (drop-while P (reverse V))))` (see
/// `vm::trim_vector_tail_shape`).
fn trim_rewrite(eval: &mut Evaluator, call: &crate::expr::DirectCall) -> Option<Expr> {
    let (pred, input, _) = trim_vector_tail_shape(call)?;
    let mut out = template_body(
        eval,
        "(fn* [] (clojure.core/__k-trim :p :v (fn* [] :orig)))",
    )?;
    splice_with(
        &mut out,
        &[
            ("p", pred.clone()),
            ("v", input.clone()),
            ("orig", Expr::DirectNative(call.clone())),
        ],
    );
    Some(out)
}

/// `(__k-trim p v callback)`: a vector `v` trimmed from its end
/// while `p` holds (`lazy::trim_vector_tail`); anything else runs
/// the ordinary composition.
fn native_trim(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [p, v, callback] = args else {
        return Err(NativeError::arity("clojure.core/__k-trim", args.len()));
    };
    let out = match v {
        Value::Vector(v) => crate::lazy::trim_vector_tail(ev, p, v).map(Value::Vector),
        _ => ev.call(callback, &[]),
    };
    out.map_err(crate::ns::signal_to_native)
}

/// `(__k-conjdisj H K V)` for `(conj (disj H K) V)` (the VM's
/// `try_conj_disj`) whose `K` and `V` read nothing that can throw
/// or change (see [`pure_operand`]): they evaluate before the
/// removal, as the fused op reads them.
fn conjdisj_rewrite(eval: &mut Evaluator, call: &crate::expr::DirectCall) -> Option<Expr> {
    let (_, h, k, v) = conj_disj_shape(call)?;
    (pure_operand(k) && pure_operand(v)).then_some(())?;
    let mut out = template_body(eval, "(fn* [] (clojure.core/__k-conjdisj :h :k :v))")?;
    splice_with(
        &mut out,
        &[("h", h.clone()), ("k", k.clone()), ("v", v.clone())],
    );
    Some(out)
}

/// A local, a literal, or a non-empty vector literal of those (the
/// VM's `pure_src` operands).
fn pure_operand(e: &Expr) -> bool {
    match e {
        Expr::VecLit(items, None) => !items.is_empty() && items.iter().all(pure_leaf),
        other => pure_leaf(other),
    }
}

/// A local or a literal.
fn pure_leaf(e: &Expr) -> bool {
    matches!(e, Expr::Local(_) | Expr::Literal(_))
}

/// `(__k-conjdisj h k v)`, borrowing its args (see
/// [`native_conjdisj_owned`]).
fn native_conjdisj(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    native_conjdisj_owned(ev, args.iter().cloned().collect())
}

/// `(__k-conjdisj h k v)`: `(conj (disj h k) v)`, a sorted set in one
/// removal and insertion (`coll::sorted_conj_disj_at`), anything else
/// through `disj` then `conj`. A uniquely held `h` updates in place.
pub(crate) fn native_conjdisj_owned(
    ev: &mut Evaluator,
    mut args: SmallVec<[Value; 4]>,
) -> Result<Value, NativeError> {
    let n = args.len();
    let (3, Some(v), Some(k), Some(h)) = (n, args.pop(), args.pop(), args.pop()) else {
        return Err(NativeError::arity("clojure.core/__k-conjdisj", n));
    };
    match h {
        Value::Set(s) if s.is_sorted() => {
            let kpos = crate::coll::conj_disj_kpos(ev, &s, &k)?;
            crate::coll::sorted_conj_disj_at(ev, s, kpos, v).map(Value::Set)
        }
        h => {
            let rest = crate::coll::native_disj_owned(ev, smallvec::smallvec![h, k])?;
            crate::coll::native_conj_owned(ev, smallvec::smallvec![rest, v])
        }
    }
}

/// `(__k-vconcat PART…)` for `(vec (concat PART…))` (the VM's
/// `try_vec_concat`): the parts collected straight into a vector.
fn vconcat_rewrite(eval: &mut Evaluator, call: &crate::expr::DirectCall) -> Option<Expr> {
    let ([Expr::DirectNative(inner)], Some("vec")) =
        (call.args.as_slice(), crate::vm_ops::core_name(call))
    else {
        return None;
    };
    (crate::vm_ops::core_name(inner) == Some("concat")).then_some(())?;
    let names: Vec<String> = (0..inner.args.len()).map(|i| format!("p{i}")).collect();
    let holes: Vec<String> = names.iter().map(|n| format!(":{n}")).collect();
    let text = format!("(fn* [] (clojure.core/__k-vconcat {}))", holes.join(" "));
    let mut out = template_body(eval, &text)?;
    let parts: Vec<(&str, Expr)> = names
        .iter()
        .map(String::as_str)
        .zip(inner.args.iter().cloned())
        .collect();
    splice_with(&mut out, &parts);
    Some(out)
}

/// `(__k-vconcat part…)`, borrowing its args (`coll::vec_concat_owned`
/// takes them owned).
fn native_vconcat(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    crate::coll::vec_concat_owned(ev, args.iter().cloned().collect())
}

/// `(__k-mapvstr COLL KINDS PARTS F)` for `(mapv F COLL)` with `F` a
/// `(fn [[k v]] (str PART…))` (the VM's `try_mapv_map_str`): one
/// `KINDS` code per part — 0 the key, 1 the value, 2 a `(:kw v)`
/// lookup (its `PARTS` item the keyword), 3 a local bound outside
/// `F` or a literal (the item itself, read once).
fn mapvstr_rewrite(
    eval: &mut Evaluator,
    call: &crate::expr::DirectCall,
    vis: usize,
) -> Option<Expr> {
    let (coll, str_call) = mapv_map_str_shape(call)?;
    let mut kinds = Vec::with_capacity(str_call.args.len());
    let mut parts = Vec::with_capacity(str_call.args.len());
    for p in &str_call.args {
        let (kind, part) = mapvstr_part(p, vis)?;
        kinds.push(Value::Int(kind));
        parts.push(part);
    }
    let mut out = template_body(
        eval,
        "(fn* [] (clojure.core/__k-mapvstr :coll :kinds :parts :f))",
    )?;
    splice_with(
        &mut out,
        &[
            ("coll", coll.clone()),
            (
                "kinds",
                Expr::Literal(Value::Vector(Vector::from_vec(kinds))),
            ),
            ("parts", vec_expr(parts)),
            ("f", call.args[0].clone()),
        ],
    );
    Some(out)
}

/// One [`mapvstr_rewrite`] part at visible count `vis` (the entry's
/// key at slot `vis`, its value at `vis + 1`): its kind and item.
fn mapvstr_part(p: &Expr, vis: usize) -> Option<(i64, Expr)> {
    match p {
        Expr::Local(i) if *i == vis => Some((0, Expr::Literal(Value::Nil))),
        Expr::Local(i) if *i == vis + 1 => Some((1, Expr::Literal(Value::Nil))),
        Expr::Local(i) if *i < vis => Some((3, p.clone())),
        Expr::Literal(_) => Some((3, p.clone())),
        _ => crate::vm::map_kv_target(p, vis + 1).map(|kw| (2, Expr::Literal(Value::Keyword(kw)))),
    }
}

/// A vector of `items`: a constant when every item is a literal.
fn vec_expr(items: Vec<Expr>) -> Expr {
    let lits: Option<Vec<Value>> = items
        .iter()
        .map(|x| match x {
            Expr::Literal(v) => Some(v.clone()),
            _ => None,
        })
        .collect();
    match lits {
        Some(vs) => Expr::Literal(Value::Vector(Vector::from_vec(vs))),
        None => Expr::VecLit(items, None),
    }
}

/// `(__k-mapvstr coll kinds parts f)`: a map's entries as strings
/// (`vm::mapv_map_str_rows`); anything else (no map, a keyword part
/// over a value that is no map) runs `(mapv f coll)`.
fn native_mapvstr(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [coll, kinds, parts, f] = args else {
        return Err(NativeError::arity("clojure.core/__k-mapvstr", args.len()));
    };
    if let (Value::Map(m), Value::Vector(kinds), Value::Vector(parts)) = (coll, kinds, parts) {
        let (ps, hoisted) = mapvstr_parts_of(kinds, parts);
        let has_kw = ps.iter().any(|p| matches!(p, MapvStrPart::Kw(_)));
        if !has_kw || crate::vm::map_vals_lookupable(m) {
            return crate::vm::mapv_map_str_rows(ev, m, &ps, &hoisted);
        }
    }
    crate::seqs::native_mapv_owned(ev, smallvec::smallvec![f.clone(), coll.clone()])
}

/// [`native_mapvstr`]'s parts from its kinds and items.
fn mapvstr_parts_of(kinds: &Vector, parts: &Vector) -> (Vec<MapvStrPart>, Vec<Value>) {
    let mut out = Vec::with_capacity(kinds.len());
    let mut hoisted = Vec::new();
    for (k, p) in kinds.iter().zip(parts.iter()) {
        out.push(match k {
            Value::Int(0) => MapvStrPart::Key,
            Value::Int(1) => MapvStrPart::Val,
            Value::Int(2) => MapvStrPart::Kw(p.clone()),
            _ => {
                hoisted.push(p.clone());
                MapvStrPart::Hoist(hoisted.len() - 1)
            }
        });
    }
    (out, hoisted)
}

/// `(__k-somekv COLL KW X F)` for `(some F COLL)` with `F` a `(fn
/// [[k v]] (when (= (KW v) X) k))` and `X` a local bound outside
/// `F` or a literal (the VM's `try_some_map_kv`).
fn somekv_rewrite(
    eval: &mut Evaluator,
    call: &crate::expr::DirectCall,
    vis: usize,
) -> Option<Expr> {
    let (coll, _, kw, x) = some_map_kv_shape(call, vis)?;
    crate::vm::outer_operand(x, vis).then_some(())?;
    let mut out = template_body(eval, "(fn* [] (clojure.core/__k-somekv :coll :kw :x :f))")?;
    splice_with(
        &mut out,
        &[
            ("coll", coll.clone()),
            ("kw", Expr::Literal(Value::Keyword(kw))),
            ("x", x.clone()),
            ("f", call.args[0].clone()),
        ],
    );
    Some(out)
}

/// `(__k-somekv coll kw x f)`: the first key of map `coll` whose
/// value's `kw` equals `x` (`vm::some_map_kv_walk`); anything the
/// walk declines runs `(some f coll)`.
fn native_somekv(ev: &mut Evaluator, args: &[Value]) -> Result<Value, NativeError> {
    let [coll, kw, x, f] = args else {
        return Err(NativeError::arity("clojure.core/__k-somekv", args.len()));
    };
    if let Value::Map(m) = coll {
        match crate::vm::some_map_kv_walk(m, kw, x) {
            KvOut::Hit(k) => return Ok(k),
            KvOut::Miss => return Ok(Value::Nil),
            KvOut::Decline => {}
        }
    }
    crate::seqs::native_some_owned(ev, smallvec::smallvec![f.clone(), coll.clone()])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aot_front::front_end;
    use crate::env::Env;
    use crate::ns::boot as boot_full;

    /// Full boot omits AOT-only idiom vars; these tests exercise their
    /// native semantics directly as well as through the build-time rewrite.
    fn boot() -> Evaluator {
        let mut eval = boot_full();
        install_kernel_natives(&mut eval);
        eval
    }

    const PLACE: &str = "(defn place [n r path cols up down]
      (if (= r n)
        [(apply str (interpose \",\" path))]
        (mapcat (fn [c]
                  (if (or (contains? cols c) (contains? up (+ r c)) (contains? down (- r c)))
                    []
                    (place n (inc r) (conj path c) (conj cols c) (conj up (+ r c)) (conj down (- r c)))))
                (range n))))";

    /// The `__k-*` natives `e` calls, outermost and leftmost first.
    fn kernel_names(e: &Expr, out: &mut Vec<String>) {
        if let Expr::DirectNative(c) = e {
            if let Some(n) = crate::vm_ops::core_name(c).filter(|n| n.starts_with("__k-")) {
                out.push(n.to_owned());
            }
        }
        for_each_child(e, &mut |c| kernel_names(c, out));
    }

    /// Each rewritten unit's first kernel call (its kernel test).
    fn rewritten(src: &str) -> Vec<String> {
        let mut eval = boot();
        let front = front_end(&mut eval, src, "t.clj").expect("front");
        front
            .units
            .iter()
            .filter_map(|u| {
                let mut names = Vec::new();
                kernel_names(&u.expr, &mut names);
                names.into_iter().next()
            })
            .collect()
    }

    fn src_str(eval: &mut Evaluator, src: &str) -> String {
        let out = eval.eval_source(&format!("(pr-str {src})")).expect("eval");
        crate::ns::str_of(out.last().expect("a string"))
    }

    #[test]
    fn nq_rewrite_runs_the_kernel_with_the_ordinary_answers() {
        let mut eval = boot();
        let front = front_end(&mut eval, PLACE, "t.clj").expect("front");
        let unit = front
            .units
            .iter()
            .find(|u| matches!(&u.expr, Expr::Def { .. }))
            .expect("defn");
        let calls = "[(count (place 6 0 [] #{} #{} #{})) (vec (take 3 (place 8 0 [] #{} #{} #{})))
                      (place 0 0 [] #{} #{} #{}) (vec (place 4 2 [1 3] #{1 3} #{1 4} #{-1 -2}))
                      (vec (place 3 0 [] #{} #{} #{}))]";
        let mut plain = boot();
        plain.eval_source(PLACE).expect("defn");
        let want = src_str(&mut plain, calls);
        eval.eval(&unit.expr, &Env::new()).expect("rewritten defn");
        let before = crate::vm::NQ_RAN.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(src_str(&mut eval, calls), want);
        assert!(crate::vm::NQ_RAN.load(std::sync::atomic::Ordering::Relaxed) > before);
        // Declined args (a non-set seed, a row past `n`) run the
        // ordinary body.
        let odd = "[(vec (place 4 0 [] [] #{} #{})) (vec (place 2 3 [] #{} #{} #{}))]";
        let want = src_str(&mut plain, odd);
        assert_eq!(src_str(&mut eval, odd), want);
    }

    #[test]
    fn nq_rewrite_declines_rebinding_and_other_shapes() {
        assert_eq!(rewritten(PLACE), ["__k-nq?"]);
        // Any var rebinding in the program keeps every fn ordinary.
        for extra in [
            "(with-redefs [inc dec] 1)",
            "(alter-var-root #'place identity)",
            "(def f alter-var-root)",
            "(def ^:dynamic *d* 1) (binding [*d* 2] 1)",
            "(def ^:dynamic *d* 1) (set! *d* 2)",
        ] {
            assert!(rewritten(&format!("{PLACE} {extra}")).is_empty(), "{extra}");
        }
        // A second `def` of the fn, more than four guards, another
        // var's recursion, two arities, a non-fn def: ordinary.
        assert!(rewritten(&format!("{PLACE} (def place 1)")).is_empty());
        let five = PLACE.replace(
            "(or (contains? cols c)",
            "(or (contains? cols c) (contains? cols c) (contains? cols c)",
        );
        assert!(rewritten(&five).is_empty());
        let other = format!(
            "(declare other) {}",
            PLACE.replace("(place n (inc r)", "(other n (inc r)")
        );
        assert!(rewritten(&other).is_empty());
        assert!(rewritten("(defn g ([] 1) ([x] x)) (def h 2) (defn k [x] x)").is_empty());
        // Spliced library units are not the program's own.
        let with_lib = format!("(ns t (:require [clojure.set :as s])) {PLACE}");
        assert_eq!(rewritten(&with_lib), ["__k-nq?"]);
    }

    #[test]
    fn nq_entry_points_check_their_args() {
        let mut eval = boot();
        let t = |eval: &mut Evaluator, src: &str| src_str(eval, src);
        assert_eq!(
            t(
                &mut eval,
                "[(clojure.core/__k-nq? 1 0 [] #{} #{} #{})
                           (clojure.core/__k-nq? 1 2 [] #{} #{} #{})
                           (clojure.core/__k-nq? nil)]"
            ),
            "[true false false]"
        );
        assert_eq!(
            t(
                &mut eval,
                "(clojure.core/__k-nq 2 2 [0 1] #{} #{} #{} [true [0 0 0] []] (fn [b] [b]))"
            ),
            "[[0 1]]"
        );
        assert_eq!(
            t(
                &mut eval,
                "(vec (clojure.core/__k-nq 1 0 [] #{} #{} #{} [true [0 1 [3 0 0 1]] [0 0]] (fn [b] [b])))"
            ),
            "[[0]]"
        );
        for bad in [
            "(clojure.core/__k-nq 1)",
            "(clojure.core/__k-nq 1 0 [] #{} #{} #{} :x identity)",
            "(clojure.core/__k-nq 1 0 [] #{} #{} #{} [true [0 0 0]] identity)",
            "(clojure.core/__k-nq 1 0 [] #{} #{} #{} [true [0 0] []] identity)",
            "(clojure.core/__k-nq 1 0 [] #{} #{} #{} [true [0 0 9] []] identity)",
            "(clojure.core/__k-nq 1 0 [] #{} #{} #{} [true [0 0 0] [5 0]] identity)",
            "(clojure.core/__k-nq 1 0 [] #{} #{} #{} [true [0 0 0] [0]] identity)",
            "(clojure.core/__k-nq 1 0 [] #{} #{} [true [0 0 0] []] identity)",
            "(clojure.core/__k-nq 1 2 [] #{} #{} #{} [true [0 0 0] []] identity)",
            "(clojure.core/__k-nq 2 2 [] #{} #{} #{} [true [0 0 0] []] (fn [b] (throw (ex-info \"b\" {}))))",
        ] {
            assert!(eval.eval_source(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn queen_keys_round_trip() {
        let col = || Box::new(QueenKey::Col);
        for key in [
            QueenKey::Col,
            QueenKey::Row,
            QueenKey::Lit(-7),
            QueenKey::Arith(QueenOp::Add, col(), Box::new(QueenKey::Row)),
            QueenKey::Arith(QueenOp::Sub, col(), col()),
            QueenKey::Arith(QueenOp::Mul, col(), col()),
            QueenKey::Arith(QueenOp::Quot, col(), Box::new(QueenKey::Lit(2))),
            QueenKey::Arith(QueenOp::Rem, col(), col()),
        ] {
            assert_eq!(queen_key_of(&queen_key_value(&key)), Some(key));
        }
        let v = |items: Vec<Value>| Value::Vector(Vector::from_vec(items));
        let kw = Value::Keyword(clj_value::Keyword::new(None, "x"));
        for bad in [
            Value::Int(5),
            Value::Nil,
            v(vec![]),
            v(vec![Value::Int(2), kw.clone()]),
            v(vec![
                Value::Int(3),
                Value::Int(9),
                Value::Int(0),
                Value::Int(0),
            ]),
            v(vec![
                Value::Int(3),
                Value::Int(0),
                kw.clone(),
                Value::Int(0),
            ]),
            v(vec![Value::Int(3), Value::Int(0), Value::Int(0), kw]),
            v(vec![Value::Int(7)]),
        ] {
            assert_eq!(queen_key_of(&bad), None, "{bad:?}");
        }
    }

    #[test]
    fn nq_base_relocal_and_splice_walk_every_form() {
        let mut eval = boot();
        let e = analyze(
            &mut eval,
            "(fn* [a b c] (if c (do [c #{c} {c c}] (throw c)) (str c (c 1))))",
        )
        .expect("analyzed");
        let Expr::Fn(fun) = e else { panic!("fn") };
        let mut body = fun.arities[0].body[0].clone();
        nq_base_relocal(&mut body);
        let mut reads = Vec::new();
        fn locals(e: &Expr, out: &mut Vec<usize>) {
            if let Expr::Local(i) = e {
                out.push(*i);
            }
            for_each_child(e, &mut |c| locals(c, out));
        }
        locals(&body, &mut reads);
        assert!(
            !reads.is_empty() && reads.iter().all(|&i| i == 6),
            "{reads:?}"
        );
        let mut t = analyze(&mut eval, "(fn* [f] (if :a (f :a :t/a) ((fn* [] :b)) ))").expect("t");
        let mut seen = Vec::new();
        splice(&mut t, &mut |k| {
            seen.push(k.to_owned());
            (k == "a").then(|| Expr::Literal(Value::Int(1)))
        });
        seen.sort();
        assert_eq!(seen, ["a", "a", "b"]);
    }

    const MOVES: &str = "(defn moves [k a b c]
      (if (zero? k) [] (concat (moves (dec k) a c b) [(str a b)] (moves (dec k) c b a))))";

    #[test]
    fn memo_rewrite_keeps_the_ordinary_answers() {
        assert_eq!(rewritten(MOVES), ["__k-memo-has?"]);
        let mut eval = boot();
        let front = front_end(&mut eval, MOVES, "t.clj").expect("front");
        let unit = front
            .units
            .iter()
            .find(|u| matches!(&u.expr, Expr::Def { .. }))
            .expect("defn");
        let calls = "[(count (moves 12 :a :c :b)) (vec (moves 3 1 2 3)) (vec (moves 3 1 2 3))
                      (count (moves 2 (transient []) 1 2))]";
        let mut plain = boot();
        plain.eval_source(MOVES).expect("defn");
        let want = src_str(&mut plain, calls);
        eval.eval(&unit.expr, &Env::new()).expect("rewritten defn");
        assert_eq!(src_str(&mut eval, calls), want);
        // Not memoizable: another var's recursion, a destructured or
        // variadic param.
        let other = "(declare m2) (defn m1 [k] (if (zero? k) 0 (+ (m2 (dec k)) (m2 (dec k)))))";
        assert!(rewritten(other).is_empty());
        let destr = "(defn m3 [[k]] (if (zero? k) 0 (+ (m3 [(dec k)]) (m3 [(dec k)]))))";
        assert!(rewritten(destr).is_empty());
        let var = "(defn m4 [k & r] (if (zero? k) 0 (+ (m4 (dec k)) (m4 (dec k)))))";
        assert!(rewritten(var).is_empty());
    }

    #[test]
    fn memo_wrappers_follow_how_the_params_are_used() {
        // A param used as a collection keys no call: no wrapper.
        let coll = [
            "(defn mc [t k] (if (zero? k) (count t) (+ (mc (assoc t k 1) (dec k)) (mc t (dec k)))))",
            "(defn mm [t k] (let [{:keys [a]} t] (if (zero? k) a (+ (mm t (dec k)) (mm t (dec k))))))",
        ];
        for src in coll {
            assert!(rewritten(src).is_empty(), "{src}");
        }
        // Params read as sequences memoize while they are strings.
        let seq = "(defn ms [s k] (if (zero? k) (count s) (+ (ms s (dec k)) (ms s (dec k)))))
                   (defn m2 [s t k] (if (zero? k) (+ (count s) (count t)) (+ (m2 s t (dec k)) (m2 s t (dec k)))))
                   (defn mv [s k] (let [[c] s] (if (zero? k) (str c) (str (mv s (dec k)) (mv s (dec k))))))
                   (defn ml [k] (let [j (dec k)] (if (neg? j) 1 (+ (ml j) (ml j)))))";
        assert_eq!(rewritten(seq), ["__k-memo-has?"; 4]);
        same_answers(
            seq,
            &[
                "(ms \"abc\" 12)",
                "(ms [1 2] 12)",
                "(m2 \"ab\" \"c\" 12)",
                "(m2 \"ab\" [1] 12)",
                "(m2 [1] \"c\" 12)",
                "(mv \"xy\" 3)",
                "(mv [7] 3)",
                "(ml 20)",
            ],
        );
    }

    #[test]
    fn memo_sites_past_the_fixed_table_share_one_state() {
        for id in [-1, 32, 1 << 40] {
            assert!(std::ptr::eq(memo_site(id), memo_site(id)));
        }
        assert!(!std::ptr::eq(memo_site(0), memo_site(-1)));
    }

    #[test]
    fn memo_entry_points_track_depth_and_capacity() {
        let mut eval = boot();
        let t = |eval: &mut Evaluator, src: &str| src_str(eval, src);
        let id = NEXT_MEMO_SITE.fetch_add(2, Ordering::Relaxed);
        // A cold site answers misses and records nothing.
        let cold = format!(
            "[(clojure.core/__k-memo-has? {id} 7) (clojure.core/__k-memo-put {id} 7 :seven)
              (clojure.core/__k-memo-has? {id} 7) (clojure.core/__k-memo-put {id} 7 :again)]"
        );
        assert_eq!(t(&mut eval, &cold), "[false :seven false :again]");
        let warm = format!(
            "(dotimes [_ {MEMO_WARMUP}] (clojure.core/__k-memo-has? {id} -1) (clojure.core/__k-memo-put {id} -1 0))"
        );
        t(&mut eval, &warm);
        // Nested misses: the inner answer stays, the outermost
        // exit evicts lazy answers (strict ones stay).
        let nested = format!(
            "[(clojure.core/__k-memo-has? {id} 1) (clojure.core/__k-memo-has? {id} 2)
              (clojure.core/__k-memo-has? {id} 3)
              (vec (clojure.core/__k-memo-put {id} 3 (map inc [1])))
              (clojure.core/__k-memo-put {id} 2 :two) (clojure.core/__k-memo-put {id} 1 :one)
              (clojure.core/__k-memo-has? {id} 2) (clojure.core/__k-memo-hit {id})
              (clojure.core/__k-memo-has? {id} 3) (clojure.core/__k-memo-put {id} 3 :x)]"
        );
        assert_eq!(
            t(&mut eval, &nested),
            "[false false false [2] :two :one true :two false :x]"
        );
        // A transient key never memoizes.
        assert_eq!(
            t(
                &mut eval,
                &format!(
                    "(let [x (transient [])] [(clojure.core/__k-memo-has? {id} x)
                                    (clojure.core/__k-memo-put {id} x 5)])"
                )
            ),
            "[false 5]"
        );
        // Past capacity the site turns off.
        let full = id + 1;
        let fill = format!(
            "(do (clojure.core/__k-memo-has? {full} -1)
                 (dotimes [i 4200] (clojure.core/__k-memo-has? {full} i) (clojure.core/__k-memo-put {full} i i))
                 (clojure.core/__k-memo-put {full} -1 0)
                 [(clojure.core/__k-memo-has? {full} 3) (clojure.core/__k-memo-put {full} 3 7)])"
        );
        assert_eq!(t(&mut eval, &fill), "[false 7]");
        for bad in [
            "(clojure.core/__k-memo-has? :x)",
            "(clojure.core/__k-memo-put)",
            "(clojure.core/__k-memo-hit 0)",
        ] {
            assert!(eval.eval_source(bad).is_err(), "{bad}");
        }
    }

    const RED: &str = "(def SCALE 1000) (def MOD 2147483648) (defn red-advance [{:keys [wqn wqd] :as st} t] (loop [q (:q st) avg (:avg st) now (:now st)] (if (> now t) (assoc st :q q :avg avg :now now) (if (pos? q) (recur (dec q) avg (inc now)) (recur q (quot (* avg (- wqd wqn)) wqd) (inc now)))))) (defn red-arrive [{:keys [wqn wqd mn mx pn pd cap q avg count rng] :as st}] (let [avg (quot (+ (* avg (- wqd wqn)) (* wqn q SCALE)) wqd)] (cond (= q cap) [(assoc st :avg avg :count 0) \"DROP\"] (< avg (* mn SCALE)) [(assoc st :avg avg :q (inc q) :count 0) \"ENQUEUE\"] (>= avg (* mx SCALE)) [(assoc st :avg avg :count 0) \"DROP\"] :else (let [count (inc count) a (- avg (* mn SCALE)) r (* (- mx mn) SCALE)] (if (>= (* count pn a) (* pd r)) [(assoc st :avg avg :count 0) \"DROP\"] (let [rng (mod (+ (* 1103515245 rng) 12345) MOD)] (if (< (* rng (- (* pd r) (* count pn a))) (* MOD pn a)) [(assoc st :avg avg :count 0 :rng rng) \"DROP\"] [(assoc st :avg avg :q (inc q) :count count :rng rng) \"ENQUEUE\"]))))))) (def redst {:wqn 1 :wqd 64 :mn 10 :mx 40 :pn 1 :pd 20 :cap 100 :q 0 :avg 0 :count 0 :rng 4242 :now 0}) (defn redrun [st arrivals] (reduce (fn [[st o] t] (let [[st2 line] (red-arrive (red-advance st t))] [st2 (conj o line)])) [st []] arrivals))";

    /// Evaluate every front-end unit of `src` (rewrites applied) on
    /// a fresh evaluator.
    fn rewritten_eval(src: &str) -> (Evaluator, Vec<String>) {
        let mut eval = boot();
        let front = front_end(&mut eval, src, "t.clj").expect("front");
        let mut sites = Vec::new();
        for u in &front.units {
            kernel_names(&u.expr, &mut sites);
            eval.eval(&u.expr, &Env::new()).expect("unit");
        }
        // The core-idiom rewrites fire wherever their idiom appears
        // (their own tests check them).
        sites.retain(|n| !IDIOMS.contains(&n.as_str()));
        (eval, sites)
    }

    /// The core-idiom natives (see `idiom_rewrite`).
    const IDIOMS: [&str; 6] = [
        "__k-dprint",
        "__k-trim",
        "__k-conjdisj",
        "__k-vconcat",
        "__k-mapvstr",
        "__k-somekv",
    ];

    #[test]
    fn redgw_rewrite_folds_with_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(RED);
        assert_eq!(sites, ["__k-redgw"]);
        let mut plain = boot();
        plain.eval_source(RED).expect("plain");
        let before = crate::vm::REDGW_RAN.load(Ordering::Relaxed);
        for call in [
            "(redrun redst [0 1 1 1 2 5 8])",
            "(redrun (assoc redst :cap 0) [0 0 0])",
            "(try (redrun redst [0 \"x\" 1]) (catch Exception e :thrown))",
            "(redrun redst (eduction (map inc) [0 1 2]))",
        ] {
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, call),
                "{call}"
            );
        }
        assert!(crate::vm::REDGW_RAN.load(Ordering::Relaxed) > before);
        // A callee defined twice, or not a fn, keeps the reduce.
        let twice = format!("{RED} (defn red-advance [st t] st)");
        assert!(rewritten_eval(&twice).1.is_empty());
        let other = RED.replace(
            "(defn red-arrive [",
            "(def red-arrive 1) (defn red-arrive2 [",
        );
        assert!(rewritten_eval(&other).1.is_empty());
        // `binding` of a core dynamic var keeps the rewrites; of the
        // program's own var, it does not.
        let core_bind = format!("{RED} (binding [*out* *out*] 1)");
        assert_eq!(rewritten_eval(&core_bind).1, ["__k-redgw"]);
        // Other `push-thread-bindings` shapes count as rebinding.
        for odd in [
            "(push-thread-bindings {}) (pop-thread-bindings)",
            "(push-thread-bindings (array-map #'*out* *out*)) (pop-thread-bindings)",
            "(def ^:dynamic *e* 1) (push-thread-bindings (hash-map (var *out*) *out* (var *e*) 2)) (pop-thread-bindings)",
            "(alter-var-root (var *out*) identity)",
        ] {
            assert!(
                rewritten_eval(&format!("{RED} {odd}")).1.is_empty(),
                "{odd}"
            );
        }
        let own_bind = format!("(def ^:dynamic *d* 1) {RED} (binding [*d* 2] 1)");
        assert!(rewritten_eval(&own_bind).1.is_empty());
    }

    #[test]
    fn redgw_entry_point_checks_its_names() {
        let (mut eval, _) = rewritten_eval(RED);
        let names = "[:wqn :wqd :mn :mx :pn :pd :cap :q :avg :count :rng :now \"DROP\" \"ENQUEUE\" 1103515245 12345]";
        let drv = "(fn [[st o] t] (let [[st2 line] (red-arrive (red-advance st t))] [st2 (conj o line)]))";
        let want = src_str(&mut eval, "(redrun redst [0 1 2])");
        let call = |scale: &str, names: &str| {
            format!("(clojure.core/__k-redgw {drv} [redst []] [0 1 2] {scale} MOD {names})")
        };
        assert_eq!(src_str(&mut eval, &call("SCALE", names)), want);
        // A non-int scale runs the ordinary reduce.
        assert_eq!(
            src_str(&mut eval, &call("SCALE", names)),
            src_str(&mut eval, &call("1000", names))
        );
        assert_eq!(src_str(&mut eval, &call(":x", names)), want);
        // Past a non-int arrival the driver steps; `reduced` stops.
        let stop = "(clojure.core/__k-redgw (fn [a t] (reduced [:stopped t])) [redst []] [0 \"x\" 1] SCALE MOD NAMES)";
        assert_eq!(
            src_str(&mut eval, &stop.replace("NAMES", names)),
            "[:stopped \"x\"]"
        );
        for bad in [
            "(clojure.core/__k-redgw 1)".to_owned(),
            call("SCALE", "nil"),
            call("SCALE", "[:a \"DROP\" \"ENQUEUE\" 1 2]"),
            call("SCALE", &names.replace("12345]", ":c]")),
        ] {
            assert!(eval.eval_source(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn walk_mut_reaches_every_site_form() {
        let mut eval = boot();
        let mut e = analyze(
            &mut eval,
            "(fn* [x] (do (def wq :a) (let [y :b] (loop [z :c] (if :d [:e] ((fn* [] :f) (str :g))))) (try :h (catch Exception e :i) (finally :j))))",
        )
        .expect("analyzed");
        let mut seen = Vec::new();
        walk_mut(&mut e, &mut |x| {
            if let Expr::Literal(Value::Keyword(k)) = x {
                seen.push(k.name().to_owned());
            }
            false
        });
        seen.sort();
        assert_eq!(seen, ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]);
        let mut e = analyze(
            &mut eval,
            "(fn* [x] (do (def ^{:m (str x :k)} wq2 :l) (lazy-seq [:n]) (binding [*out* :o] :p) (locking :q :r) (assert :s :t) (assert :u) (time :v) (throw :w)))",
        )
        .expect("analyzed");
        let mut seen = Vec::new();
        walk_mut(&mut e, &mut |x| {
            if let Expr::Literal(Value::Keyword(k)) = x {
                seen.push(k.name().to_owned());
            }
            false
        });
        seen.sort();
        assert_eq!(
            seen,
            [
                "k", "l", "m", "n", "o", "p", "q", "r", "s", "t", "u", "v", "w"
            ]
        );
    }

    #[test]
    fn probe_rewrite_scans_with_the_ordinary_answers() {
        for (src, fires) in [
            (
                "(= (let [q 5 gamma 4 p 11 hi 9 e 1 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur) sub 0] (recur (inc k) (+ xi (* dk qk)) hcur (* qk q)))))) 3)",
                true,
            ),
            (
                "(= (let [q 5 gamma 4 p 11 hi 9 e 2 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table (if (= k 0) 9 4))] (recur (inc k) (+ xi (* dk qk)) hcur (* qk q)))))) 8)",
                true,
            ),
            (
                "(= (let [q 5 gamma 4 p 11 hi 9 e 0 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 7 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) (+ xi dk) hcur qk))))) 7)",
                true,
            ),
            (
                "(= (let [q 3 gamma 2 p 7 hi 2 e 9 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) (+ xi dk) hcur qk))))) 9)",
                true,
            ),
            (
                "(= (let [q 2 gamma 2 p 100 hi 9 e 1 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table 99)] (recur (inc k) (+ xi 100) hcur qk))))) 100)",
                true,
            ),
            (
                "(= (let [q 3 gamma 1 p 100 hi 1 e 1 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) dk hcur qk))))) 2)",
                true,
            ),
            (
                "(= (let [q 0 gamma 4 p 11 hi 9 e 1 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) (+ xi 42) hcur qk))))) 42)",
                true,
            ),
            (
                "(= (let [q 5 gamma 4 p 11 hi 9 e 1 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j)))) zzz (count table)] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) (+ xi (* dk qk) zzz) hcur qk))))) 8)",
                false,
            ),
            (
                "(= (let [table (loop [j 0 cur 1 t {}] (if (>= j 5) t (recur (inc j) (rem (* cur 4) 11) (assoc t cur j)))) z 5] (loop [k 0 xi 0 hcur 9 qk 1] (if (>= k 1) xi (let [dk (get table hcur)] (recur (inc k) (+ xi (* dk qk) z) hcur qk))))) 8)",
                true,
            ),
            (
                "(= (let [log (atom [])] [(let [q 5 gamma 4 p 11 hi 9 e 1 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table (do (swap! log conj k) hcur))] (recur (inc k) dk hcur qk))))) @log]) [3 [0]])",
                true,
            ),
            // The digit count bound after the table: ordinary.
            (
                "(= (let [q 5 gamma 4 p 11 hi 9 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j)))) e 1] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) (+ xi (* dk qk)) hcur (* qk q)))))) 3)",
                false,
            ),
            // A zero modulus declines the scan and throws as built.
            (
                "(= (try (let [q 5 gamma 4 p 0 hi 9 e 1 table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) (+ xi (* dk qk)) hcur (* qk q)))))) (catch ArithmeticException e :div0)) :div0)",
                true,
            ),
        ] {
            let (mut eval, sites) = rewritten_eval(&format!("(def probe-out {src})"));
            assert_eq!(sites.contains(&"__k-probe-get".to_owned()), fires, "{src}");
            assert_eq!(src_str(&mut eval, "probe-out"), "true", "{src}");
        }
    }

    #[test]
    fn probe_entry_points_check_their_args() {
        let mut eval = boot();
        let t = |eval: &mut Evaluator, src: &str| src_str(eval, src);
        assert_eq!(
            t(&mut eval, "[(clojure.core/__k-probe-ok? 1 5 4 11 1 0 0) (clojure.core/__k-probe-ok? 9 5 4 11 1 0 0)
                           (clojure.core/__k-probe-ok? 1 5 4 0 1 0 0) (clojure.core/__k-probe-ok? :e 5 4 11 1 0 0)]"),
            "[true false false false]"
        );
        assert_eq!(
            t(&mut eval, "[(clojure.core/__k-probe-get nil 0 5 1 4 11 9) (clojure.core/__k-probe-get nil 0 5 1 4 11 2)
                           (clojure.core/__k-probe-get nil 0 5 1 4 11 :k) (clojure.core/__k-probe-get {9 3} 0 5 1 4 11 9)]"),
            "[3 nil nil 3]"
        );
        assert!(
            eval.eval_source("(clojure.core/__k-probe-get nil 0)")
                .is_err()
        );
    }

    const PT: &str = "(defn pt-b [pts idx ax]
       (if (<= (count idx) 1) [idx]
         (let [srt (vec (sort-by (fn [i] [(nth (nth pts i) ax) (nth (nth pts i) (- 1 ax)) i]) idx))
               mid (quot (+ (count srt) 1) 2)]
           [(subvec srt 0 mid) (subvec srt mid)])))
     (defn pt-t [pts idx]
       (let [xs (map (fn [%] (nth (nth pts %) 0)) idx)
             ys (map (fn [%] (nth (nth pts %) 1)) idx)
             xmin (apply min xs) xmax (apply max xs)
             ymin (apply min ys) ymax (apply max ys)
             w (- xmax xmin) h (- ymax ymin)]
         [xmin ymin (+ xmax h 1) ymin xmin (+ ymax w 1)]))
     (defn pt-u [pts idx]
       (if (= (count idx) 1)
         {:leaf true :pt (nth pts (first idx)) :count 1}
         (let [classes (vec (mapcat (fn [c] (pt-b pts c 1)) (pt-b pts idx 0)))
               kids (mapv (fn [c] (let [u (pt-u pts c)] [(when-not (:leaf u) (pt-t pts c)) u])) classes)]
           {:leaf false :kids kids :count (count idx)})))
     (def pt-pts [[0 0] [10 0] [0 10] [10 10] [5 5] [3 7]])
     (def pt-sb sort-by)";

    #[test]
    fn pt_rewrite_builds_with_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(PT);
        assert_eq!(sites, ["__k-pt"]);
        let mut plain = boot();
        plain.eval_source(PT).expect("plain");
        let before = crate::vm::PT_RAN.load(Ordering::Relaxed);
        for call in [
            "(pt-u pt-pts [0 1 2 3])",
            "(pt-u pt-pts [0 1 2 3 4 5])",
            "(pt-u pt-pts [2])",
            "(pt-u pt-pts (quote (0 1)))",
            "(try (pt-u [[0 0] [\"a\" 1]] [0 1]) (catch Exception e (ex-message e)))",
        ] {
            let ordinary = format!("(with-redefs [sort-by (fn [f c] (pt-sb f c))] {call})");
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, &ordinary),
                "{call}"
            );
        }
        assert!(crate::vm::PT_RAN.load(Ordering::Relaxed) > before);
        // Other helpers (a non-bisect, a non-core extremum, a
        // helper defined twice) keep the ordinary build.
        for other in [
            PT.replace("[(subvec srt 0 mid) (subvec srt mid)]", "[srt]"),
            PT.replace("(apply min xs)", "(apply max xs)"),
            format!("{PT} (defn pt-t [pts idx] [])"),
        ] {
            assert!(rewritten_eval(&other).1.is_empty(), "{other}");
        }
    }

    #[test]
    fn pt_entry_point_checks_its_shape() {
        let (mut eval, _) = rewritten_eval(PT);
        for bad in [
            "(clojure.core/__k-pt pt-pts [0 1] :shape identity)",
            "(clojure.core/__k-pt pt-pts [0 1] [:leaf] identity)",
        ] {
            assert!(eval.eval_source(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn shifted_moves_every_local_or_declines() {
        let mut eval = boot();
        let e = analyze(
            &mut eval,
            "(fn* [a b] (let [c {a b}] (case a 1 #{c} (loop [d c] (recur (lazy-seq [d]))))))",
        )
        .expect("analyzed");
        let Expr::Fn(fun) = e else { panic!("fn") };
        let body = &fun.arities[0].body[0];
        assert!(shifted(body, 3).is_some());
    }

    const KD: &str = "(defn kd-d [lo hi rl rh] (or (and (some? hi) (< hi rl)) (and (some? lo) (> lo rh))))
     (defn kd-i [lo hi rl rh] (and (some? lo) (some? hi) (>= lo rl) (<= hi rh)))
     (defn kd-r [node] (if (:leaf node) [(:pt node)] (vec (concat (kd-r (:left node)) (kd-r (:right node))))))
     (defn kd-v [node qxl qxr qyl qyh xlo xhi ylo yhi]
       (cond (or (kd-d xlo xhi qxl qxr) (kd-d ylo yhi qyl qyh)) []
             (and (kd-i xlo xhi qxl qxr) (kd-i ylo yhi qyl qyh)) (kd-r node)
             (:leaf node) (let [[x y] (:pt node)] (if (and (<= qxl (* 2 x) qxr) (<= qyl (* 2 y) qyh)) [[x y]] []))
             :else (let [s2 (* 2 (:split node))]
                     (if (zero? (:axis node))
                       (vec (concat (kd-v (:left node) qxl qxr qyl qyh xlo s2 ylo yhi)
                                    (kd-v (:right node) qxl qxr qyl qyh (inc s2) xhi ylo yhi)))
                       (vec (concat (kd-v (:left node) qxl qxr qyl qyh xlo xhi ylo s2)
                                    (kd-v (:right node) qxl qxr qyl qyh xlo xhi (inc s2) yhi)))))))
     (def kd-tree {:leaf false :axis 0 :split 5
                   :left {:leaf false :axis 1 :split 4 :left {:leaf true :pt [3 2]} :right {:leaf true :pt [3 7]}}
                   :right {:leaf true :pt [8 1]}})
     (def kd-oc <)";

    #[test]
    fn kd_rewrite_visits_with_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(KD);
        assert_eq!(sites, ["__k-kd?", "__k-kd"]);
        let mut plain = boot();
        plain.eval_source(KD).expect("plain");
        let before = KD_AOT_RAN.load(Ordering::Relaxed);
        for call in [
            "(kd-v kd-tree 0 20 0 20 nil nil nil nil)",
            "(kd-v kd-tree 0 10 0 20 nil nil nil nil)",
            "(kd-v kd-tree 0 20 0 6 nil nil nil nil)",
            "(kd-v kd-tree 100 200 100 200 nil nil nil nil)",
            "(kd-v kd-tree 0 20 0 20 0 20 0 20)",
            "(kd-v {:leaf 1 :pt [3 7]} 0 20 0 20 nil nil nil nil)",
            "(kd-v (sorted-map :leaf true :pt [3 7]) 0 20 0 20 nil nil nil nil)",
            "(kd-v kd-tree 0.5 20 0 20 nil nil nil nil)",
        ] {
            let ordinary = format!("(with-redefs [< (fn [a b] (kd-oc a b))] {call})");
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, &ordinary),
                "{call}"
            );
        }
        assert!(KD_AOT_RAN.load(Ordering::Relaxed) > before);
        // A helper of another shape, or defined twice: ordinary.
        for other in [
            KD.replace("(and (some? lo) (some? hi) (>= lo rl) (<= hi rh))", "false"),
            format!("{KD} (defn kd-r [node] [])"),
        ] {
            assert!(rewritten_eval(&other).1.is_empty(), "{other}");
        }
    }

    #[test]
    fn kd_entry_points_check_their_shape() {
        let (mut eval, _) = rewritten_eval(KD);
        assert_eq!(
            src_str(
                &mut eval,
                "[(clojure.core/__k-kd? nil 0 1 0 1 nil nil nil nil) (clojure.core/__k-kd? nil 0.5 1 0 1 nil nil nil nil) (clojure.core/__k-kd? nil)]"
            ),
            "[true false false]"
        );
        let good = "[:leaf :pt :split :axis [:left 3] [:right 2] [:left 7] [:right 6] :leaf :pt :left :right]";
        let call = |node: &str, shape: &str| {
            format!("(clojure.core/__k-kd {node} 0 20 0 20 nil nil nil nil {shape})")
        };
        assert_eq!(
            src_str(&mut eval, &call("kd-tree", good)),
            "[[3 2] [3 7] [8 1]]"
        );
        assert_eq!(
            src_str(&mut eval, &call("(sorted-map :leaf true :pt [3 7])", good)),
            "nil",
            "unsupported map shapes decline to the generated caller"
        );
        for bad in [
            "(clojure.core/__k-kd)".to_owned(),
            "(clojure.core/__k-kd kd-tree 0.5 20 0 20 nil nil nil nil [])".to_owned(),
            call("kd-tree", ":x"),
            call("kd-tree", "[:leaf]"),
            call("kd-tree", &good.replace("[:left 3]", ":left")),
            call("kd-tree", &good.replace("[:left 3]", "[]")),
            call("kd-tree", &good.replace("[:left 3]", "[:left :x]")),
            call("kd-tree", &good.replace("[:left 3]", "[:left -3]")),
        ] {
            assert!(eval.eval_source(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn kd_aot_declines_malformed_shapes_and_fields() {
        let kw = |name| Value::Keyword(clj_value::Keyword::new(None, name));
        let map = |entries| Value::Map(clj_value::Map::from_kvs_last_wins(entries));
        let arm = |kid| KdArmRt {
            kid,
            updates: SmallVec::new(),
        };
        let ctx = || KdAotCtx {
            q: [0, 20, 0, 20],
            leaf: kw("leaf"),
            pt: kw("pt"),
            split: kw("split"),
            axis: kw("axis"),
            arms: [
                [arm(kw("left")), arm(kw("right"))],
                [arm(kw("left")), arm(kw("right"))],
            ],
            rep_leaf: kw("leaf"),
            rep_pt: kw("pt"),
            rep_left: kw("left"),
            rep_right: kw("right"),
        };

        assert!(
            kd_arm(&Value::Vector(Vector::from_vec(vec![
                kw("left"),
                Value::Int(8),
            ])))
            .is_none()
        );

        let mut eval = boot();
        let extension_key = eval
            .eval_source("(subvec [0] 0 1)")
            .expect("extension key")
            .pop()
            .expect("one value");
        let ordinary_map = map(vec![(kw("leaf"), Value::Bool(true))]);
        assert_eq!(
            kd_aot_get(&ordinary_map, &kw("leaf")),
            Some(Value::Bool(true))
        );
        let sorted_map = eval
            .eval_source("(sorted-map :leaf true)")
            .expect("sorted map")
            .pop()
            .expect("one value");
        assert!(kd_aot_get(&sorted_map, &kw("leaf")).is_none());
        assert!(kd_aot_get(&ordinary_map, &extension_key).is_none());

        let empty_map = map(vec![]);
        let mut native_ctx = ctx();
        native_ctx.rep_leaf = extension_key.clone();
        assert!(!kd_aot_report(&native_ctx, &empty_map, &mut Vec::new()));

        let leaf_without_point = map(vec![(kw("leaf"), Value::Bool(true))]);
        native_ctx = ctx();
        native_ctx.rep_pt = extension_key.clone();
        assert!(!kd_aot_report(
            &native_ctx,
            &leaf_without_point,
            &mut Vec::new()
        ));

        let branch_without_children = map(vec![(kw("leaf"), Value::Bool(false))]);
        native_ctx = ctx();
        native_ctx.rep_left = extension_key.clone();
        assert!(!kd_aot_report(
            &native_ctx,
            &branch_without_children,
            &mut Vec::new()
        ));

        native_ctx = ctx();
        native_ctx.q = [i64::MIN, i64::MAX, i64::MIN, i64::MAX];
        let overflowing_point = map(vec![
            (kw("leaf"), Value::Bool(true)),
            (
                kw("pt"),
                Value::Vector(Vector::from_vec(vec![Value::Int(i64::MAX), Value::Int(0)])),
            ),
        ]);
        assert!(!kd_aot_visit(
            &native_ctx,
            &overflowing_point,
            [None; 4],
            &mut Vec::new()
        ));

        let overflowing_split = map(vec![
            (kw("leaf"), Value::Bool(false)),
            (kw("split"), Value::Int(i64::MAX)),
            (kw("axis"), Value::Int(0)),
        ]);
        assert!(!kd_aot_visit(
            &ctx(),
            &overflowing_split,
            [None; 4],
            &mut Vec::new()
        ));

        let split_node = map(vec![
            (kw("leaf"), Value::Bool(false)),
            (kw("split"), Value::Int(1)),
            (kw("axis"), Value::Int(0)),
        ]);
        native_ctx = ctx();
        native_ctx.arms[0][0].kid = extension_key.clone();
        assert!(!kd_aot_visit(
            &native_ctx,
            &split_node,
            [None; 4],
            &mut Vec::new()
        ));

        native_ctx = ctx();
        native_ctx.arms[0][0].updates = smallvec::smallvec![(4, false)];
        assert!(!kd_aot_visit(
            &native_ctx,
            &split_node,
            [None; 4],
            &mut Vec::new()
        ));
    }

    const BFS: &str = "(defn bfs [adj q0 d0] (let [k 1] (loop [q q0 d d0] (if (empty? q) d (let [u (peek q) [q2 d2] (reduce (fn [[rq rd] w] (if (neg? (nth rd w)) [(conj rq w) (assoc rd w (+ k (nth rd u)))] [rq rd])) [(pop q) d] (nth adj u))] (recur q2 d2))))))";

    #[test]
    fn bfs_rewrite_keeps_the_ordinary_answers() {
        // `k` is an enclosing local the callback keeps reading.
        let src = BFS.replace("(+ k (nth rd u))", "(inc (nth rd u))");
        let (mut eval, sites) = rewritten_eval(&src);
        assert_eq!(sites, ["__k-bfs"]);
        let mut plain = boot();
        plain.eval_source(&src).expect("plain");
        let (mut evalk, _) = rewritten_eval(BFS);
        let mut plaink = boot();
        plaink.eval_source(BFS).expect("plain");
        let q = "(conj clojure.lang.PersistentQueue/EMPTY 0)";
        for call in [
            format!("(bfs [[1] [0 2] [1]] {q} [0 -1 -1])"),
            "(bfs [[1] [0 2] [1]] clojure.lang.PersistentQueue/EMPTY [7 7 7])".to_owned(),
            // Non-int distances decline the native walk.
            format!("(bfs [[1] [0 2] [1]] {q} [0.5 -1 -1])"),
        ] {
            assert_eq!(
                src_str(&mut eval, &call),
                src_str(&mut plain, &call),
                "{call}"
            );
            assert_eq!(
                src_str(&mut evalk, &call),
                src_str(&mut plaink, &call),
                "{call}"
            );
        }
        assert!(eval.eval_source("(clojure.core/__k-bfs 1)").is_err());
    }

    #[test]
    fn walk_scoped_counts_slots_like_the_compiler() {
        let mut eval = boot();
        let mut e = analyze(
            &mut eval,
            "(fn* [a b] (let [d :x [e f] :y] (loop [g :z] (do [(throw :t)] (try (if :u (:v #{:w}) :q) (finally :r)) (def wz :s) {:m :n} (recur :o)))))",
        )
        .expect("analyzed");
        let mut seen = Vec::new();
        walk_scoped(&mut e, 0, &mut |x, vis| {
            if let Expr::Literal(Value::Keyword(k)) = x {
                seen.push(format!("{}{vis}", k.name()));
            }
            false
        });
        seen.sort();
        let want = ["m", "n", "o", "q", "r", "s", "t", "u", "v", "w"].map(|k| k.to_string());
        assert!(seen.iter().any(|s| s.starts_with('x')), "{seen:?}");
        for k in want {
            assert!(seen.iter().any(|s| s.starts_with(&k)), "{k} {seen:?}");
        }
        // `x` sees the params; `z` also `d` and the `[e f]` slots.
        let x = seen.iter().find(|s| s.starts_with('x')).unwrap();
        let z = seen.iter().find(|s| s.starts_with('z')).unwrap();
        assert!(
            x[1..].parse::<usize>().unwrap() < z[1..].parse::<usize>().unwrap(),
            "{seen:?}"
        );
    }

    #[test]
    fn shifted_from_keeps_enclosing_locals() {
        let mut eval = boot();
        let e = analyze(&mut eval, "(fn* [a b] (let [c (+ a b)] [a c]))").expect("analyzed");
        let Expr::Fn(fun) = e else { panic!("fn") };
        let body = &fun.arities[0].body[0];
        let out = shifted_from(body, 1, 5).expect("shifted");
        let mut reads = Vec::new();
        fn locals(e: &Expr, out: &mut Vec<usize>) {
            if let Expr::Local(i) = e {
                out.push(*i);
            }
            for_each_child(e, &mut |c| locals(c, out));
        }
        locals(&out, &mut reads);
        assert_eq!(reads, [0, 6, 0, 7]);
    }

    const TS: &str = "(defn tsbfs [root]
       (loop [q (conj clojure.lang.PersistentQueue/EMPTY root) acc []]
         (if (empty? q) acc
           (let [u (peek q)]
             (if (nil? u)
               (recur (pop q) (conj acc \"#\"))
               (recur (conj (pop q) (nth u 1) (nth u 2)) (conj acc (str (nth u 0)))))))))";

    #[test]
    fn ts_rewrite_drains_with_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(TS);
        assert_eq!(sites, ["__k-ts"]);
        let mut plain = boot();
        plain.eval_source(TS).expect("plain");
        let before = crate::vm::TSLEVEL_RAN.load(Ordering::Relaxed);
        for call in [
            "(tsbfs [1 [2 nil nil] [3 nil nil]])",
            "(tsbfs nil)",
            "(tsbfs [\"s\" nil nil])",
            "(try (tsbfs [1 2]) (catch Exception e (ex-message e)))",
        ] {
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, call),
                "{call}"
            );
        }
        assert!(crate::vm::TSLEVEL_RAN.load(Ordering::Relaxed) > before);
        assert_eq!(
            src_str(
                &mut eval,
                "(clojure.core/__k-ts [] [] \"#\" (fn [q a] :seeded))"
            ),
            ":seeded"
        );
        assert!(eval.eval_source("(clojure.core/__k-ts 1)").is_err());
    }

    const TSB: &str = "(defn ts-build [toks pos]
       (if (= (nth toks pos) \"#\")
         [nil (inc pos)]
         (let [v (Long/parseLong (nth toks pos))
               [l p1] (ts-build toks (inc pos))
               [r p2] (ts-build toks p1)]
           [[v l r] p2])))";

    #[test]
    fn copies_recursing_into_the_original_stay_ordinary() {
        let start = KD.find("(defn kd-v").expect("kd-v");
        let end = KD.find("(def kd-tree").expect("tree");
        let copy = KD[start..end].replacen("(defn kd-v", "(defn kd-w", 1);
        let (_, sites) = rewritten_eval(&format!("{KD} {copy}"));
        assert_eq!(sites, ["__k-kd?", "__k-kd"]);
        let copy = TSB.replacen("(defn ts-build", "(defn ts-copy", 1);
        let (_, sites) = rewritten_eval(&format!("{TSB} {copy}"));
        assert_eq!(sites, ["__k-tsb"]);
    }

    #[test]
    fn tsb_rewrite_builds_with_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(TSB);
        assert_eq!(sites, ["__k-tsb"]);
        let mut plain = boot();
        plain.eval_source(TSB).expect("plain");
        let before = crate::vm::TSBUILD_RAN.load(Ordering::Relaxed);
        for call in [
            "(ts-build [\"1\" \"2\" \"#\" \"#\" \"3\" \"#\" \"#\"] 0)",
            "(ts-build [\"#\"] 0)",
            "(try (ts-build [\"x\" \"#\" \"#\"] 0) (catch Exception e (ex-message e)))",
            "(try (ts-build [\"1\" \"#\"] -1) (catch Exception e (ex-message e)))",
            "(try (ts-build (list \"1\" \"#\" \"#\") 0) (catch Exception e (ex-message e)))",
        ] {
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, call),
                "{call}"
            );
        }
        assert!(crate::vm::TSBUILD_RAN.load(Ordering::Relaxed) > before);
        assert!(eval.eval_source("(clojure.core/__k-tsb 1)").is_err());
    }

    #[test]
    fn mrow_rewrite_keeps_the_ordinary_answers() {
        let mut fired = 0;
        for src in [
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) f))))))) [[31.0 42.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] b1 [[10.0 20.0] [30.0 40.0]] b2 [[1.0 1.0] [1.0 1.0]] i 0 k 1 f 2.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth b1 i) j) (* (nth (nth b2 k) j) f))))))) [[12.0 22.0] [3.0 4.0]])",
            "(= (let [a [[1 2] [3 4]] i 0 k 1 f 10] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) f))))))) [[31 42] [3 4]])",
            "(= (let [a [[31.0 42.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (- (nth (nth r i) j) (* (nth (nth r k) j) f))))))) [[1.0 2.0] [3.0 4.0]])",
            "(= (let [a [[11.0 21.0] [3.0 4.0]] i 0 k 1 f 4.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (/ (nth (nth r k) j) f))))))) [[11.75 22.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 12.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (/ f (nth (nth r k) j)))))))) [[5.0 5.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (- (nth (nth r k) j) f))))))) [[-6.0 -4.0] [3.0 4.0]])",
            "(= (loop [[x] [0] r [[1.0]]] (if (>= x 1) r (recur [(inc x)] r))) [[1.0]])",
            "(= (let [k 0 a [[1.0 2.0] [3.0 4.0]]] (loop [j k r a] (if (>= j 2) r (recur (inc j) (assoc-in r [0 j] 9.0))))) [[9.0 9.0] [3.0 4.0]])",
            "(= (let [k 5 a [[1.0]]] (loop [j 0 r a] (if (>= k 2) r (recur (inc j) r)))) [[1.0]])",
            "(= (let [a [[1.0]]] (loop [j 0 r a] (if (>= j 2) j (recur (inc j) r)))) 2)",
            "(= (let [a [[1.0]]] (loop [j 0 r a] (if (>= j 2) r r))) [[1.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r k) j) (* (nth (nth r k) j) f))))))) [[33.0 44.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) k) (* (nth (nth r k) j) f))))))) [[32.0 42.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [j j] (+ (nth (nth r i) j) (* (nth (nth r k) j) f))))))) [[31.0 2.0] [3.0 42.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) j))))))) [[1.0 6.0] [3.0 4.0]])",
            "(= (let [a [[1.0]] q [[2.0]]] (loop [j 0 r a] (if (>= j 1) r (recur (inc j) (assoc-in q [0 j] 9.0))))) [[9.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i] (+ j 100.0)))))) [101.0 [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i k] (+ (nth (nth r i) j) (* (nth (nth r k) j) f))))))) [[1.0 71.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] 5.0))))) [[5.0 5.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j))))))) [[1.0 2.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) 5)))))) [[6.0 7.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r i) j)))))))) [[2.0 4.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) (+ f 1)))))))) [[34.0 46.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (rem (nth (nth r i) j) (* (nth (nth r k) j) f))))))) [[1.0 2.0] [3.0 4.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [j j] (+ (nth (nth r j) j) (* (nth (nth r k) j) f))))))) [[31.0 2.0] [3.0 44.0]])",
            "(= (let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1 f 10.0] (loop [j 0 r a] j (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) f))))))) [[31.0 42.0] [3.0 4.0]])",
        ] {
            let (mut eval, sites) = rewritten_eval(&format!("(def mrow-out {src})"));
            fired += usize::from(sites.contains(&"__k-mrow".to_owned()));
            assert_eq!(src_str(&mut eval, "mrow-out"), "true", "{src}");
        }
        assert!(fired > 0);
        // An operand reading the loop's own counter stays ordinary.
        let own = "(let [a [[1.0 2.0] [3.0 4.0]] i 0 k 1] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) (double j))))))))";
        assert!(!rewritten_eval(own).1.contains(&"__k-mrow".to_owned()));
        let mut eval = boot();
        for bad in [
            "(clojure.core/__k-mrow 1)",
            "(clojure.core/__k-mrow 0 [] 1 0 0 1.0 nil nil [0 0 true true] identity)",
            "(clojure.core/__k-mrow 0 [] 1 0 0 1.0 nil nil [9 0 true true true true] identity)",
        ] {
            assert!(eval.eval_source(bad).is_err(), "{bad}");
        }
    }

    const ARGMIN: &str = "(defn pick [m done arrs tags flows now]
       (loop [i 0 b -1]
         (if (>= i m)
           b
           (if (or (nth done i) (> (nth arrs i) now))
             (recur (inc i) b)
             (let [k [(nth tags i) (nth arrs i) (nth flows i) i]]
               (if (or (neg? b) (neg? (compare k [(nth tags b) (nth arrs b) (nth flows b) b])))
                 (recur (inc i) i)
                 (recur (inc i) b)))))))";

    #[test]
    fn argmin_rewrite_selects_with_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(ARGMIN);
        assert_eq!(sites, ["__k-argmin?", "__k-memo-hit"]);
        let mut plain = boot();
        plain.eval_source(ARGMIN).expect("plain");
        for call in [
            "(pick 3 [false false false] [0 0 0] [5 3 3] [0 1 0] 0)",
            "(pick 3 [false true false] [0 0 9] [5 3 3] [0 1 0] 0)",
            "(pick 3 [false false false] [0 0 0 :x] [5 3 3 :y] [0 1 0 :z] 0)",
            "(pick 3 [false false false] (vec (range 3)) [5 3 3] [0 1 0] 9)",
            "(pick 0 [] [] [] [] 0)",
            "(pick 2 [false false] [0 0] [1.5 2] [0 1] 0)",
            "(pick 2.0 [false false] [0 0] [1 2] [0 1] 0)",
            "(try (pick 3 [false] [0] [1] [0] 0) (catch Exception e (ex-message e)))",
        ] {
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, call),
                "{call}"
            );
        }
        // An operand reading the loop's own locals stays ordinary.
        let own = "(defn pick2 [m v] (loop [i 0 b -1] (if (>= i m) b (if (nth v (max i b)) (recur (inc i) b) (if (or (neg? b) (< (nth v i) (nth v b))) (recur (inc i) i) (recur (inc i) b))))))";
        assert!(!rewritten_eval(own).1.contains(&"__k-argmin?".to_owned()));
        let mut eval = boot();
        for bad in [
            "(clojure.core/__k-argmin? 1)",
            "(clojure.core/__k-argmin? 1 [] 0 [0 0 [] 1])",
            "(clojure.core/__k-argmin? 1 [] 0 [-1 0 [] []])",
            "(clojure.core/__k-argmin? 1 [] 0 [0 0 [9] []])",
            "(clojure.core/__k-argmin? 1 [] 0 [0 0 [[9 0]] []])",
            "(clojure.core/__k-argmin? 1 [] 0 [0 0 [[0 -1]] []])",
            "(clojure.core/__k-argmin? 1 [] 0 [0 0 [[0 1 2]] []])",
            "(clojure.core/__k-argmin? 1 [] 0 [0 0 [:x] []])",
        ] {
            assert!(eval.eval_source(bad).is_err(), "{bad}");
        }
        assert_eq!(
            src_str(
                &mut eval,
                "(clojure.core/__k-argmin? 1 [[false] [0] [4]] 0 [0 -1 [[0 2] [4 7] 2 3] [[1 2] [4 7] 3 3]])"
            ),
            "true"
        );
        assert_eq!(src_str(&mut eval, "(clojure.core/__k-memo-hit)"), "0");
    }

    const PREFIX: &str = "(defn hit [tlb idx lv]
       (some (fn [[vpns _]] (= (subvec vpns 0 lv) (subvec idx 0 lv))) tlb))
     (defn hit2 [tlb idx a b]
       (some (fn [[_ vpns]] (= (subvec idx 0 b) (subvec vpns 0 a))) tlb))";

    #[test]
    fn prefix_rewrite_searches_with_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(PREFIX);
        assert_eq!(sites, ["__k-prefix", "__k-prefix"]);
        let mut plain = boot();
        plain.eval_source(PREFIX).expect("plain");
        for call in [
            "(hit {[1 2 3] :a [4 5 6] :b} [4 5 9] 2)",
            "(hit {[1 2 3] :a} [4 5 9] 2)",
            "(hit [[[1 2] 0] [[3 4] 1]] [3 4] 2)",
            "(try (hit [[[1 2] 0]] (list 1 2) 1) (catch Exception e (ex-message e)))",
            "(hit [] [1] 1)",
            "(try (hit [[[1] 0]] [1 2] 2) (catch Exception e (ex-message e)))",
            "(try (hit [[[1 2] 0]] [1 2] -1) (catch Exception e (ex-message e)))",
            "(try (hit [[[1 2] 0]] [1 2] 1.0) (catch Exception e (ex-message e)))",
            "(hit2 [[0 [1 2]]] [1 2] 2 2)",
            "(hit2 [[0 [1 2]]] [1 2] 1 2)",
        ] {
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, call),
                "{call}"
            );
        }
        // A bound reading the predicate's own part stays ordinary.
        let own =
            "(defn hit3 [tlb idx] (some (fn [[v n]] (= (subvec v 0 n) (subvec idx 0 n))) tlb))";
        assert!(rewritten_eval(own).1.is_empty());
        assert!(eval.eval_source("(clojure.core/__k-prefix 1)").is_err());
        assert_eq!(
            src_str(
                &mut eval,
                "(clojure.core/__k-prefix [] [] 1 1 -1 1 (fn [c] :fell))"
            ),
            ":fell"
        );
    }

    const BWAC: &str = "(defn bwac [ac s obs gam xi]
       (let [t (count obs)
             ac (update ac :pi (fn [v] (mapv + v (nth gam 0))))
             ac (reduce (fn [ac tt]
                          (reduce (fn [ac2 i]
                                    (let [m (update-in ac2 [:ad i] + (nth (nth gam tt) i))]
                                      (reduce (fn [mm j]
                                                (update-in mm [:an i j] + (nth (nth (nth xi tt) i) j)))
                                              m (range s))))
                                  ac (range s)))
                        ac (range (dec t)))]
         (reduce (fn [ac tt]
                   (reduce (fn [ac2 j]
                             (-> ac2
                                 (update-in [:bd j] + (nth (nth gam tt) j))
                                 (update-in [:bn j (nth obs tt)] + (nth (nth gam tt) j))))
                           ac (range s)))
                 ac (range t))))
     (def bwac0 {:pi [0.0 0.0] :ad [0.0 0.0] :an [[0.0 0.0] [0.0 0.0]]
                 :bd [0.0 0.0] :bn [[0.0 0.0 0.0] [0.0 0.0 0.0]]})";

    const BWXS: &str = "(defn bwxp [al be a b obs tt i j]
       (* (* (* (nth (nth al tt) i) (nth (nth a i) j))
             (nth (nth b j) (nth obs (inc tt))))
          (nth (nth be (inc tt)) j)))
     (defn bwxs [al be a b obs]
       (let [s (count a)
             t (count obs)]
         (mapv (fn [tt]
                 (let [tot (reduce + (for [i (range s) j (range s)] (bwxp al be a b obs tt i j)))]
                   (mapv (fn [i] (mapv (fn [j] (/ (bwxp al be a b obs tt i j) tot)) (range s)))
                         (range s))))
               (range (dec t)))))";

    #[test]
    fn bw_rewrites_keep_the_ordinary_answers() {
        let (mut eval, sites) = rewritten_eval(&format!("{BWAC} {BWXS}"));
        assert_eq!(sites, ["__k-bwacc", "__k-bwxis"]);
        let mut plain = boot();
        plain.eval_source(&format!("{BWAC} {BWXS}")).expect("plain");
        let (acc0, xis0) = (
            crate::vm::BWACC_RAN.load(Ordering::Relaxed),
            crate::vm::BWXIS_RAN.load(Ordering::Relaxed),
        );
        for call in [
            "(bwac bwac0 2 [0 1] [[0.5 0.5] [0.25 0.75]] [[[0.1 0.2] [0.3 0.4]]])",
            "(bwac {:pi [1.0] :ad [2.0] :an [[3.0]] :bd [4.0] :bn [[5.0 6.0]] :extra :kept} 1 [1 0] [[0.5] [1.5]] [[[2.5]]])",
            "(try (bwac [1 2] 2 [0 1] [[0.5 0.5]] [[[0.1]]]) (catch Exception e (ex-message e)))",
            "(try (bwac bwac0 2 [0 5] [[0.5 0.5] [0.25 0.75]] [[[0.1 0.2] [0.3 0.4]]]) (catch Exception e (ex-message e)))",
            "(try (bwac bwac0 2 [] [] []) (catch Exception e (ex-message e)))",
            "(bwxs [[0.5 0.5] [0.5 0.5]] [[1.0 1.0] [1.0 1.0]] [[0.5 0.5] [0.5 0.5]] [[0.5 0.5] [0.5 0.5]] [0 1])",
            "(bwxs [[0.5 0.25] [1.0 2.0]] [[1.0 1.5] [2.0 2.5]] [[0.5 1.5] [2.5 3.5]] [[1.5 2.5 3.5] [4.5 5.5 6.5]] [2 0])",
            "(bwxs [] [] [] [] [])",
            "(try (bwxs [[\"a\"]] [[1.0]] [[1.0]] [[1.0]] [0 1]) (catch Exception e (ex-message e)))",
            "(try (bwxs [[0.5]] [[1.0]] [[0.5]] [[0.5]] [0 9]) (catch Exception e (ex-message e)))",
        ] {
            assert_eq!(
                src_str(&mut eval, call),
                src_str(&mut plain, call),
                "{call}"
            );
        }
        assert!(crate::vm::BWACC_RAN.load(Ordering::Relaxed) > acc0);
        assert!(crate::vm::BWXIS_RAN.load(Ordering::Relaxed) > xis0);
        // An xis whose helper is not the xi-prod shape stays ordinary.
        let other = BWXS.replace("(nth (nth be (inc tt)) j)))", "(nth (nth be tt) j)))");
        assert!(rewritten_eval(&other).1.is_empty());
        for bad in [
            "(clojure.core/__k-bwacc 1)",
            "(clojure.core/__k-bwacc 1 2 3 4 5 [:a] identity)",
            "(clojure.core/__k-bwxis 1)",
        ] {
            assert!(eval.eval_source(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn template_body_takes_fn_templates_only() {
        let mut eval = boot();
        assert!(template_body(&mut eval, ":not-a-fn").is_none());
        assert!(template_body(&mut eval, "(fn* [])").is_none());
        assert!(template_body(&mut eval, "(fn* [] 1)").is_some());
        assert_eq!(
            probe_fill("zz", &std::array::from_fn(|_| Expr::Literal(Value::Nil)), 0).map(|_| ()),
            None
        );
    }

    /// One-node mutants of a program: each symbol becomes `nil`,
    /// `0`, a one-item vector of itself (a destructure, in a binding)
    /// or any other symbol of its top-level form; each number grows,
    /// becomes `0`, changes type or becomes a string; keywords and
    /// strings change; each list, vector or map becomes `nil`; each
    /// list or vector gains a `nil`, loses one item or swaps kind,
    /// and a list also sits in a `do`; each `fn` or `defn` gains a
    /// second arity or a rest param.
    const MUTATE: &str = "(defn mut-kids [x] (if (map? x) (vec (mapcat identity x)) (vec x)))
(defn mut-at [x p] (reduce (fn [y i] (nth (mut-kids y) i)) x p))
(defn mut-put [x p v]
  (if (empty? p)
    v
    (let [items (mut-kids x) items (assoc items (first p) (mut-put (nth items (first p)) (rest p) v))]
      (cond (vector? x) items (map? x) (apply array-map items) :else (apply list items)))))
(defn mut-paths [x p]
  (cons p (when (or (seq? x) (vector? x) (map? x))
            (mapcat (fn [y i] (mut-paths y (conj p i))) (mut-kids x) (range)))))
(defn mut-syms [form]
  (vec (distinct (filter symbol? (tree-seq #(or (seq? %) (vector? %) (map? %)) mut-kids form)))))
(defn mut-fn [x]
  (let [[head params & body] x
        [_ nm params2 & body2] x]
    (cond
      (and (#{'fn 'fn*} head) (vector? params))
      [(list head (cons params body) (cons (conj params 'zz9) body))
       (apply list head (conj params '& 'zz9) body)]
      (and (= 'defn head) (vector? params2))
      [(list head nm (cons params2 body2) (cons (conj params2 'zz9) body2))
       (apply list head nm (conj params2 '& 'zz9) body2)])))
(defn mut-alts [x syms]
  (cond (symbol? x) (into [nil 0 [x]] (remove #{x} syms))
        (integer? x) [(inc x) 0 (+ x 0.5) (str x)]
        (float? x) [(+ x 1.0) 0 (long x)]
        (keyword? x) [:zz]
        (string? x) [\"zz\" 0]
        (map? x) [nil]
        (vector? x) (into [nil (conj x nil) (apply list x)]
                          (map (fn [i] (into (subvec x 0 i) (subvec x (inc i)))) (range (count x))))
        (seq? x) (-> [nil (concat x [nil]) (list 'do x)]
                     (into (mut-fn x))
                     (into (map (fn [i] (concat (take i x) (drop (inc i) x))) (range (count x)))))
        :else [nil]))
(defn mutants [src]
  (let [forms (read-string (str \"[\" src \"]\"))
        syms (mapv mut-syms forms)]
    (distinct
     (for [p (rest (mut-paths forms [])) alt (mut-alts (mut-at forms p) (syms (first p)))]
       (apply str (interpose \" \" (map pr-str (mut-put forms p alt))))))))";

    fn mutants(src: &str) -> Vec<String> {
        let mut eval = boot();
        eval.eval_source(MUTATE).expect("mutator");
        let quoted = format!("\"{}\"", src.replace('\\', "\\\\").replace('"', "\\\""));
        let out = eval
            .eval_source(&format!(
                "(apply str (interpose (char 1) (mutants {quoted})))"
            ))
            .expect("mutants");
        let all = crate::ns::str_of(out.last().expect("a string"));
        all.split('\u{1}').map(str::to_owned).collect()
    }

    /// The `__k-*` natives a front end's rewrite of `src` calls
    /// (`None`: `src` does not analyze). Each program analyzes in a
    /// namespace of its own, so a mutant's `def` cannot shadow a
    /// name for the next one.
    fn kernels_of(eval: &mut Evaluator, src: &str) -> Option<Vec<String>> {
        static NS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let ns = NS.fetch_add(1, Ordering::Relaxed);
        let front = front_end(eval, &format!("(ns kmut{ns}) {src}"), "t.clj").ok()?;
        let mut out = Vec::new();
        for u in &front.units {
            kernel_names(&u.expr, &mut out);
        }
        Some(out)
    }

    /// How a mutant runs: plainly, through the VM's kernels, or
    /// through the build-time rewrite.
    #[derive(Clone, Copy, Debug)]
    enum Road {
        Plain,
        Kernels,
        Rewritten,
    }

    /// `s` with each printed identity (`0x` and hex digits) blanked.
    fn without_addresses(s: &str) -> String {
        hex_after(&hex_after(s, "0x"), "@")
    }

    /// `s` without the hex digits after each `mark` (an object's
    /// address or identity hash, which depend on what ran before).
    fn hex_after(s: &str, mark: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut rest = s;
        while let Some(at) = rest.find(mark) {
            out.push_str(&rest[..at + mark.len()]);
            rest = rest[at + mark.len()..].trim_start_matches(|c: char| c.is_ascii_hexdigit());
        }
        out.push_str(rest);
        out
    }

    /// `src` then `calls` on a fresh evaluator, printed (a throw
    /// prints its class). `None`: no answer within a minute.
    fn answer(src: &str, calls: &str, road: Road) -> Option<String> {
        let (src, calls) = (src.to_owned(), calls.to_owned());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn(move || {
                crate::vm::NO_KERNELS.with(|k| k.set(!matches!(road, Road::Kernels)));
                let mut eval = boot();
                let defined = match road {
                    Road::Rewritten => front_end(&mut eval, &src, "t.clj").is_ok_and(|front| {
                        front
                            .units
                            .iter()
                            .all(|u| eval.eval(&u.expr, &Env::new()).is_ok())
                    }),
                    _ => eval.eval_source(&src).is_ok(),
                };
                let call = format!(
                    "(try (pr-str {calls}) (catch Throwable e (str \"ERR \" (.getName (class e)))))"
                );
                let out = match eval.eval_source(&call).map(|mut v| v.pop()) {
                    Ok(Some(Value::Str(s))) => s.to_string(),
                    other => format!("{other:?}"),
                };
                let _ = tx.send(format!("{defined} {}", without_addresses(&out)));
            })
            .expect("thread");
        rx.recv_timeout(std::time::Duration::from_secs(60)).ok()
    }

    /// Every one-node mutant of a kernel's inputs answers the same
    /// plainly, through the VM's kernels and through the rewrite.
    /// Every one-node mutant of its program runs through the
    /// build-time matchers, and where the rewrite still fires, the
    /// mutant answers the same all three ways too.
    fn mutants_keep_the_answers(src: &str, calls: &str, kernel: &str) {
        let mut eval = boot();
        let own = kernels_of(&mut eval, src).expect("the program analyzes");
        assert!(own.iter().any(|k| k == kernel), "{own:?}");
        // The kernel's inputs vary too: odd ones take its declines.
        for c in mutants(calls) {
            let want = answer(src, &c, Road::Plain).unwrap_or_else(|| panic!("no answer: {c}"));
            for road in [Road::Kernels, Road::Rewritten] {
                let got = answer(src, &c, road);
                assert_eq!(got.as_deref(), Some(want.as_str()), "{road:?} {c}");
            }
        }
        let (mut fewer, mut kept) = (0, 0);
        for m in mutants(src) {
            let Some(names) = kernels_of(&mut eval, &m) else {
                continue;
            };
            fewer += usize::from(names.len() < own.len());
            if names.is_empty() {
                continue;
            }
            kept += 1;
            let want = answer(&m, calls, Road::Plain).unwrap_or_else(|| panic!("no answer: {m}"));
            for road in [Road::Kernels, Road::Rewritten] {
                let got = answer(&m, calls, road);
                assert_eq!(got.as_deref(), Some(want.as_str()), "{road:?} {m}");
            }
        }
        assert!(fewer > 0 && kept > 0, "{fewer} {kept}");
    }

    /// Plain, kernel and rewritten runs of `src` print the same
    /// answers for `calls` (a throw prints its class).
    fn same_answers(src: &str, calls: &[&str]) {
        same_answers_on(src, calls, &[Road::Kernels, Road::Rewritten]);
    }

    /// [`same_answers`] for the interpreter's kernels only: calls
    /// that redefine a program's own fn (a build-time rewrite holds
    /// for programs that never redefine theirs).
    fn same_vm_answers(src: &str, calls: &[&str]) {
        same_answers_on(src, calls, &[Road::Kernels]);
    }

    fn same_answers_on(src: &str, calls: &[&str], roads: &[Road]) {
        let calls: Vec<String> = calls
            .iter()
            .map(|c| format!("(try {c} (catch Throwable e (.getName (class e))))"))
            .collect();
        let calls = format!("[{}]", calls.join(" "));
        let want = answer(src, &calls, Road::Plain).expect("plain");
        for road in roads {
            let got = answer(src, &calls, *road);
            assert_eq!(got.as_deref(), Some(want.as_str()), "{road:?} {calls}");
        }
    }

    /// The end (exclusive) of the form starting at `start`.
    fn form_end(s: &str, start: usize) -> usize {
        let mut depth = 0;
        let close = s[start..].char_indices().find_map(|(i, c)| {
            depth += match c {
                '(' | '[' | '{' => 1,
                ')' | ']' | '}' => -1,
                _ => 0,
            };
            (depth == 0).then_some(start + i + 1)
        });
        close.expect("a whole form")
    }

    /// Each kernel re-checks, per call, the core fns its shape
    /// relies on and the program's own fns: a wrapper (same
    /// answers) or a redefinition runs the ordinary code.
    #[test]
    fn kernels_fall_back_when_their_fns_change() {
        let wrap1 = |f: &str, call: &str| {
            format!("(let [o {f}] (with-redefs [{f} (fn [& a] (apply o a))] {call}))")
        };
        same_vm_answers(
            PLACE,
            &[
                "(do (def old-place place) (defn place [& _] [:r]) (vec (old-place 4 0 [] #{} #{} #{})))",
            ],
        );
        same_answers(
            KD,
            &[&wrap1("concat", "(kd-v kd-tree 0 20 0 20 nil nil nil nil)")],
        );
        same_answers(PT, &[&wrap1("count", "(pt-u pt-pts [0 1 2 3])")]);
        same_vm_answers(
            TSB,
            &[
                "(with-redefs [clojure.core/__static* (fn [& a] 7)] (ts-build [\"1\" \"#\" \"#\"] 0))",
                "(do (def old-tsb ts-build) (defn ts-build [t p] [:r p]) (old-tsb [\"1\" \"#\" \"#\"] 0))",
            ],
        );
        let bwac = "(bwac bwac0 2 [0 1] [[0.5 0.5] [0.25 0.75]] [[[0.1 0.2] [0.3 0.4]]])";
        same_answers(BWAC, &[&wrap1("update-in", bwac)]);
        let bwxs = "(bwxs [[0.5 0.25] [1.0 2.0]] [[1.0 1.5] [2.0 2.5]] [[0.5 1.5] [2.5 3.5]] [[1.5 2.5 3.5] [4.5 5.5 6.5]] [2 0])";
        same_answers(BWXS, &[&wrap1("mapv", bwxs), &wrap1("nth", bwxs)]);
        let pick = "(pick 3 [false false false] [0 0 0] [5 3 3] [0 1 0] 0)";
        same_answers(ARGMIN, &[&wrap1("nth", pick)]);
        same_answers(PREFIX, &[&wrap1("subvec", "(hit [[[4 5] 0]] [4 5 9] 2)")]);
        let red = "(redrun redst [0 1 2])";
        same_answers(
            RED,
            &[
                &wrap1("conj", red),
                &format!(
                    "(let [a red-advance] (with-redefs [red-advance (fn ([st t] (a st t)) ([st] st))] {red}))"
                ),
                &format!(
                    "(let [a red-arrive] (with-redefs [red-arrive (fn ([st] (a st)) ([st x] st))] {red}))"
                ),
            ],
        );
    }

    /// Inputs each kernel declines at run time, and program
    /// variants its shape declines (or still matches).
    #[test]
    fn kernel_declines_keep_the_answers() {
        // Baum-Welch.
        let tail = "[[0.5 0.5] [0.25 0.75]] [[[0.1 0.2] [0.3 0.4]]])";
        same_answers(
            BWAC,
            &[
                &format!("(bwac bwac0 -1 [0 1] {tail}"),
                &format!("(bwac bwac0 2 [0 -1] {tail}"),
            ],
        );
        let calls = [format!("(bwac bwac0 2 [0 1] {tail}").as_str().to_owned()];
        let minus = BWAC.replace("(range (dec t))", "(range (- t 1))");
        assert!(fires(&minus, "__k-bwacc"));
        same_answers(&minus, &[calls[0].as_str()]);
        for (from, to) in [
            ("(range (dec t))", "(range (- t 2))"),
            ("(update ac :pi", "(update ac (keyword \"pi\")"),
            ("(update-in ac2 [:ad i]", "(update-in ac2 []"),
        ] {
            assert_eq!(BWAC.matches(from).count(), 1, "{from}");
            assert!(!fires(&BWAC.replace(from, to), "__k-bwacc"), "{to}");
        }
        let total = "(for [i (range s) j (range s)] (bwxp al be a b obs tt i j))";
        let by_hand =
            "(mapcat (fn [i] (map (fn [j] (bwxp al be a b obs tt i j)) (range s))) (range s))";
        assert_eq!(BWXS.matches(total).count(), 1);
        let hand = BWXS.replace(total, by_hand);
        assert!(fires(&hand, "__k-bwxis"));
        for (from, to) in [
            ("(fn [i] (map (fn", "(fn [[i]] (map (fn"),
            ("(fn [i] (map (fn", "(fn [i] nil (map (fn"),
            ("(fn [j] (bwxp", "(fn [[j]] (bwxp"),
            ("(fn [j] (bwxp", "(fn [j] nil (bwxp"),
        ] {
            assert_eq!(hand.matches(from).count(), 1, "{from}");
            assert!(!fires(&hand.replace(from, to), "__k-bwxis"), "{to}");
        }
        for (from, to) in [
            ("(fn [i] (mapv", "(fn [[i]] (mapv"),
            ("(fn [i] (mapv", "(fn [i] nil (mapv"),
            ("(fn [j] (/", "(fn [[j]] (/"),
            ("(fn [j] (/", "(fn [j] nil (/"),
        ] {
            assert_eq!(BWXS.matches(from).count(), 1, "{from}");
            assert!(!fires(&BWXS.replace(from, to), "__k-bwxis"), "{to}");
        }
        // kd: a report fn recursing into another fn.
        let kd = format!(
            "(defn kd-r2 [node] [(:pt node)]) {}",
            KD.replace(
                "(concat (kd-r (:left node))",
                "(concat (kd-r2 (:left node))"
            )
        );
        assert!(!fires(&kd, "__k-kd"));
        // Matrix row: a negative row, and the accumulator after the
        // product.
        let mr = "(defn mr [a i k f] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) f)))))))";
        let swapped = mr.replace(
            "(+ (nth (nth r i) j) (* (nth (nth r k) j) f))",
            "(+ (* (nth (nth r k) j) f) (nth (nth r i) j))",
        );
        for src in [mr, swapped.as_str()] {
            assert!(fires(src, "__k-mrow"), "{src}");
            same_answers(
                src,
                &[
                    "(mr [[1.0 2.0] [3.0 4.0]] 0 1 10.0)",
                    "(mr [[1.0 2.0] [3.0 4.0]] -1 1 10.0)",
                ],
            );
        }
        // Best index.
        let pick = "(pick 3 [false false false] [0 0 0] [5 3 3] [0 1 0] 0)";
        same_answers(
            ARGMIN,
            &["(pick 3 [false false false] [0 0 0] [5 3 3] [0 1 0] 1.5)"],
        );
        for (from, to, fire) in [
            ("(loop [i 0 b -1]", "(loop [i -1 b -1]", false),
            (
                "(nth tags i) (nth arrs i)",
                "(nth (vec tags) i) (nth arrs i)",
                false,
            ),
            ("(loop [i 0 b -1]", "(loop [i 0 b 5]", true),
            (
                "(compare k [(nth tags b) (nth arrs b) (nth flows b) b])",
                "(compare [(nth tags b) (nth arrs b) (nth flows b) b] k)",
                true,
            ),
            (
                "[(nth tags i) (nth arrs i) (nth flows i) i]]",
                "[(nth tags i) 7 (nth flows i) i]]",
                true,
            ),
        ] {
            assert_eq!(ARGMIN.matches(from).count(), 1, "{from}");
            let v = ARGMIN.replace(from, to);
            assert_eq!(fires(&v, "__k-argmin?"), fire, "{v}");
            same_answers(&v, &[pick]);
        }
        let lit = ARGMIN
            .replace(
                "[(nth tags i) (nth arrs i) (nth flows i) i]]",
                "[(nth tags i) 7 (nth flows i) i]]",
            )
            .replace(
                "[(nth tags b) (nth arrs b) (nth flows b) b]",
                "[(nth tags b) 7 (nth flows b) b]",
            );
        assert!(fires(&lit, "__k-argmin?"));
        same_answers(&lit, &[pick]);
        let mut eval = boot();
        for call in [
            "(clojure.core/__k-argmin? 1 [[false]] 0 [0 -1 [2] [3]])",
            "(clojure.core/__k-argmin? 1 [[false] [0]] 0 [0 -1 [2] []])",
            "(clojure.core/__k-argmin? 1 [[false] [0]] 0 [0 -1 [[0 0]] [[1 0]]])",
            "(clojure.core/__k-argmin? 1 [[false] [0]] 1.5 [0 -1 [2] [3]])",
            "(clojure.core/__k-argmin? 1 [[false] [0]] 0 [0 5 [2] [3]])",
            "(clojure.core/__k-argmin? 1 [false [0]] 0 [0 -1 [2] [3]])",
        ] {
            assert_eq!(src_str(&mut eval, call), "false", "{call}");
        }
        // RED gateway: arithmetic edges, the shape's declines.
        same_answers(
            RED,
            &[
                "(redrun (assoc redst :mn 0 :mx 1000 :pd 1000000 :rng -5) [0 0 0 0])",
                "(redrun (assoc redst :avg 9223372036854775807) [5])",
                "(redrun (assoc redst :wqd 0) [0])",
                "(redrun (assoc redst :wqd 0 :now 5) [0])",
                "(redrun (assoc redst :mn 0 :mx 1000 :pd 0) [0 0])",
                "(redrun (assoc redst :mn 0 :mx 1000 :pd 1) (vec (repeat 60 0)))",
            ],
        );
        same_answers(
            &RED.replace("[st []] arrivals", "[st] arrivals"),
            &["(redrun redst [0 1 2])"],
        );
        let else_at = RED.find(":else (let [count").expect(":else");
        let else_end = form_end(RED, else_at + ":else ".len());
        let no_else = format!("{}{}", &RED[..else_at], &RED[else_end..]);
        let after_else = format!("{} :zz nil{}", &RED[..else_end], &RED[else_end..]);
        let mut variants = vec![no_else, after_else];
        for (from, to) in [
            (
                "{:keys [wqn wqd] :as st}",
                "{:keys [wqn wqd] :or {wqn 1} :as st}",
            ),
            ("{:keys [wqn wqd] :as st}", "{:strs [wqn wqd] :as st}"),
            ("wqd)] (cond", "wqd) zz 1] (cond"),
            ("(red-advance st t))]", "(red-advance st t)) zz 1]"),
            ("r (* (- mx mn) SCALE)]", "r (* (- mx mn) SCALE) zz 1]"),
            ("12345) MOD)]", "12345) MOD) zz 1]"),
            (
                ":avg avg :count 0 :rng rng)",
                "\"avg\" avg :count 0 :rng rng)",
            ),
            (":else (let [count", "true (let [count"),
        ] {
            assert_eq!(RED.matches(from).count(), 1, "{from}");
            variants.push(RED.replace(from, to));
        }
        variants.push(
            RED.replace(
                "(loop [q (:q st) avg (:avg st) now (:now st)]",
                "(loop [q (:q st) avg (:avg st) now (:now st) zz 0]",
            )
            .replace(
                "(recur (dec q) avg (inc now))",
                "(recur (dec q) avg (inc now) zz)",
            )
            .replace(
                "(recur q (quot (* avg (- wqd wqn)) wqd) (inc now))",
                "(recur q (quot (* avg (- wqd wqn)) wqd) (inc now) zz)",
            ),
        );
        for v in &variants {
            assert!(!fires(v, "__k-redgw"), "{v}");
        }
    }

    /// Whether the build-time rewrite of `src` calls `kernel`.
    fn fires(src: &str, kernel: &str) -> bool {
        let mut eval = boot();
        let names = kernels_of(&mut eval, src).expect("analyzes");
        names.iter().any(|k| k == kernel)
    }

    #[test]
    fn prefix_kernel_reads_every_vector_kind() {
        same_answers(
            PREFIX,
            &[
                "(hit [[(subvec [4 5 9] 0 2) 0]] [4 5 9] 2)",
                "(hit [[(subvec [4 5 9] 0 1) 0]] [4 5] 2)",
                "(hit [[\"ab\" 0]] [4 5] 1)",
                "(hit [[(vector-of :long 4 5) 0]] [4 5] 2)",
                "(hit [[(first {4 5}) 0]] [4 5] 2)",
                "(hit [[[4 5] 0]] (subvec [4 5 9] 0 2) 2)",
                "(hit [[[4 5] 0]] (subvec [4 5 9] 0 1) 2)",
            ],
        );
    }

    #[test]
    fn printable_doseqs_print_alike() {
        let src = "(defn dp1 [xs] (doseq [x xs] (print x)))
                   (defn dp2 [xs s] (doseq [x xs] (print (str \"<\" x s \">\"))))
                   (defn dp3 [xs] (doseq [x xs] (print (str))))";
        assert!(fires(src, "__k-dprint"));
        same_answers(
            src,
            &[
                "(with-out-str (dp1 [nil [\"a\"] \"b\" \\c 1.5]))",
                "(with-out-str (dp1 '(1 (2) \"x\")))",
                "(with-out-str (dp2 [nil [\"a\"] 1] \"!\"))",
                "(with-out-str (dp2 (range 3) nil))",
                "(with-out-str (dp2 {:a 1} 0))",
                "(with-out-str (dp3 [1 2]))",
                "(dp1 5)",
                "(dp2 [1] (Object.))",
            ],
        );
        // A part read per item, an arg that is no `str`, a part the
        // fn computes: the ordinary road.
        for body in [
            "(print (inc x))",
            "(print [x])",
            "(print (str (inc x)))",
            "(let [y x] (print y))",
        ] {
            let src = format!("(defn dp4 [xs] (doseq [x xs] {body}))");
            assert!(!fires(&src, "__k-dprint"), "{body}");
            same_answers(&src, &["(with-out-str (dp4 [1 2]))"]);
        }
    }

    #[test]
    fn suffix_trims_answer_alike() {
        let src = "(defn tr [v p] (vec (reverse (drop-while p (reverse v)))))
                   (defn tr2 [v] (vec (reverse (drop-while #(= % \"#\") (reverse v)))))";
        assert!(fires(src, "__k-trim"));
        same_answers(
            src,
            &[
                "(tr2 [\"1\" \"#\" \"2\" \"#\" \"#\"])",
                "(tr2 [])",
                "(tr2 '(\"1\" \"#\"))",
                "(tr2 nil)",
                "(tr [1 2 nil] nil?)",
                "(tr [1 2] 5)",
                "(tr [1 :a] (fn [x] (inc x)))",
                "(meta (tr (with-meta [1] {:m 1}) nil?))",
                "(tr 5 nil?)",
            ],
        );
    }

    #[test]
    fn idiom_natives_check_their_arity() {
        same_answers(
            "",
            &[
                "(clojure.core/__k-dprint [1])",
                "(clojure.core/__k-trim nil? [1])",
                "(clojure.core/__k-conjdisj #{1} 1)",
                "(apply clojure.core/__k-conjdisj [(sorted-set 1 2) 1 3])",
                "(apply clojure.core/__k-vconcat [[1] '(2)])",
                "(clojure.core/__k-mapvstr {1 2} 1)",
                "(clojure.core/__k-mapvstr {1 2} 5 [] str)",
                "(clojure.core/__k-mapvstr {1 2} [9 0] [\"x\" nil] str)",
                "(clojure.core/__k-somekv {1 2} :a)",
            ],
        );
    }

    #[test]
    fn conj_disjs_answer_alike() {
        let src = "(defn cd [h k v] (conj (disj h k) v))
                   (defn cd2 [h a b] (conj (disj h [a b]) [b a]))
                   (defn cd3 [h] (loop [h h i 0]
                                   (if (= i 5)
                                     h
                                     (let [[l j] (first h)]
                                       (recur (conj (disj h [l j]) [(+ l 3) j]) (inc i))))))";
        assert!(fires(src, "__k-conjdisj"));
        same_answers(
            src,
            &[
                "(cd (sorted-set 1 2 3) 2 5)",
                "(cd (sorted-set 1 2 3) 1 9)",
                "(cd (sorted-set 1 2 3) 7 0)",
                "(cd (sorted-set 1 2 3) 2 3)",
                "(cd (sorted-set 1 2 3) 2 2)",
                "(cd (sorted-set-by > 1 2 3) 3 0)",
                "(cd #{1 2} 1 3)",
                "(cd nil 1 2)",
                "(cd (sorted-set 1 2) :a 3)",
                "(cd (sorted-set 1 2) 1 :a)",
                "(cd [1 2] 1 3)",
                "(meta (cd (with-meta (sorted-set 1 2) {:m 1}) 1 3))",
                "(cd2 (sorted-set [0 0] [0 1]) 0 0)",
                "(cd3 (sorted-set [0 0] [0 1] [0 2]))",
            ],
        );
        // An operand that computes: the ordinary road.
        let src = "(defn cd4 [h k] (conj (disj h (inc k)) k))";
        assert!(!fires(src, "__k-conjdisj"));
        same_answers(src, &["(cd4 (sorted-set 1 2) 0)"]);
    }

    #[test]
    fn vec_concats_answer_alike() {
        let src = "(defn vc [a b] (vec (concat a b)))
                   (defn vc0 [] (vec (concat)))
                   (defn vc3 [v k n] (vec (concat (subvec v 0 k) (range n) nil)))";
        assert!(fires(src, "__k-vconcat"));
        same_answers(
            src,
            &[
                "(vc [1 2] '(3))",
                "(vc nil nil)",
                "(vc {:a 1} \"xy\")",
                "(vc 1 [2])",
                "(vc0)",
                "(vc3 [1 2 3] 2 3)",
                "(meta (vc (with-meta [1] {:m 1}) []))",
                "(vc [1.5] (repeat 2 0.0))",
                "(vc (subvec [1.0 2.0 3.0] 1) [4.5])",
                "(vc (vec \"ab\") (repeat 2 \\c))",
                "(vc [1 2] [1.5])",
                "(vc [] [])",
            ],
        );
    }

    #[test]
    fn map_str_rows_answer_alike() {
        let src = "(defn ms [m sep] (mapv (fn [[k v]] (str k sep v \"!\")) m))
                   (defn ms2 [m] (mapv (fn [[k v]] (str k \" \" (:a v) \" \" (:b v))) m))";
        assert!(fires(src, "__k-mapvstr"));
        same_answers(
            src,
            &[
                "(ms {1 2 :x \"y\"} \"=\")",
                "(ms (sorted-map 2 1 1 2) nil)",
                "(ms [[1 2] [3 4]] \"-\")",
                "(ms nil \"-\")",
                "(ms {} \"-\")",
                "(ms2 {1 {:a 1 :b \"x\"} 2 nil 3 {}})",
                "(ms2 {1 5})",
                "(ms2 (sorted-map 1 {:a [1]}))",
            ],
        );
        // A part the fn computes, a lookup with a default, a `get`:
        // the ordinary road.
        for body in ["(str (inc k))", "(str (:a v 0))", "(str k (get v :a))"] {
            let src = format!("(defn ms3 [m] (mapv (fn [[k v]] {body}) m))");
            assert!(!fires(&src, "__k-mapvstr"), "{body}");
            same_answers(&src, &["(ms3 {1 {:a 2}})"]);
        }
    }

    #[test]
    fn map_kv_searches_answer_alike() {
        let src = "(defn sk [m x] (some (fn [[k v]] (when (= (:s v) x) k)) m))
                   (defn sk2 [m] (some (fn [[k v]] (when (= \"FG\" (:s v)) k)) m))";
        assert!(fires(src, "__k-somekv"));
        same_answers(
            src,
            &[
                "(sk {1 {:s 2} 3 {:s 4}} 4)",
                "(sk (sorted-map 1 {:s 2} 3 {:s 2}) 2)",
                "(sk {1 {:s 2}} 9)",
                "(sk {1 nil 2 {:s nil}} nil)",
                "(sk {1 5} 5)",
                "(sk {1 {:s 1}} 1.0)",
                "(sk [[1 {:s 2}]] 2)",
                "(sk nil 1)",
                "(sk2 {1 {:s \"BG\"} 2 {:s \"FG\"}})",
            ],
        );
        // A compared form the fn computes or reads per entry: the
        // ordinary road.
        for test in ["(= (:s v) (inc 1))", "(= (:s v) v)", "(= (:s v) k)"] {
            let src = format!("(defn sk3 [m] (some (fn [[k v]] (when {test} k)) m))");
            assert!(!fires(&src, "__k-somekv"), "{test}");
            same_answers(&src, &["(sk3 {1 {:s 2} 2 {:s {:s 2}} 3 {:s 3}})"]);
        }
    }

    #[test]
    fn nq_keys_take_any_checked_arithmetic() {
        let src = PLACE
            .replace("(+ r c)", "(rem (inc (+ r c)) 97)")
            .replace("(- r c)", "(* (dec (- r c)) 3)");
        assert!(fires(&src, "__k-nq"));
        same_answers(
            &src,
            &[
                "(count (place 6 0 [] #{} #{} #{}))",
                "(vec (place 4 0 [] #{} #{} #{}))",
            ],
        );
        // A solution that throws unplaces its queens first.
        let src = PLACE.replace(
            "[(apply str (interpose \",\" path))]",
            "[(quot 10 (- (count path) 4))]",
        );
        assert!(fires(&src, "__k-nq"));
        same_answers(
            &src,
            &[
                "(vec (place 4 0 [] #{} #{} #{}))",
                "(vec (place 5 0 [] #{} #{} #{}))",
            ],
        );
        // A solution that is no seq.
        let src = PLACE.replace("[(apply str (interpose \",\" path))]", "(count path)");
        assert!(fires(&src, "__k-nq"));
        same_answers(&src, &["(vec (place 4 0 [] #{} #{} #{}))"]);
    }

    #[test]
    fn pt_kernel_declines_keep_the_answers() {
        same_answers(
            PT,
            &[
                "(pt-u pt-pts [0 -1])",
                "(pt-u pt-pts [-1])",
                "(pt-u pt-pts [0 1.0])",
                "(pt-u [[0 0] (list 1 1)] [0 1])",
                "(pt-u [[0 0] [1.5 1]] [0 1])",
                "(pt-u [[0 9] [1 5] [2 1] [3 0] [4 8] [5 2]] [0 1 2 3 4 5])",
                "(with-redefs [min max] (pt-u pt-pts [0 1 2 3]))",
            ],
        );
        let plain_if = PT.replace(
            "(when-not (:leaf u) (pt-t pts c))",
            "(if (:leaf u) nil (pt-t pts c))",
        );
        assert!(fires(&plain_if, "__k-pt"));
        same_answers(&plain_if, &["(pt-u pt-pts [0 1 2 3 4 5])"]);
        let leaf = "{:leaf true :pt (nth pts (first idx)) :count 1}";
        let node = "{:leaf false :kids kids :count (count idx)}";
        for (from, to) in [
            (leaf, "{:leaf true :pt (nth pts (first idx))}"),
            (
                leaf,
                "{(keyword \"leaf\") true :pt (nth pts (first idx)) :count 1}",
            ),
            (
                leaf,
                "{:leaf (not false) :pt (nth pts (first idx)) :count 1}",
            ),
            (
                leaf,
                "{:leaf true :pt (nth pts (first idx)) :count (inc 0)}",
            ),
            (node, "{:leaf false :kids kids}"),
            (
                node,
                "{(keyword \"leaf\") false :kids kids :count (count idx)}",
            ),
            (node, "{:leaf (not true) :kids kids :count (count idx)}"),
            (
                "(when-not (:leaf u) (pt-t pts c))",
                "(when-not (:leaf u) nil (pt-t pts c))",
            ),
        ] {
            assert_eq!(PT.matches(from).count(), 1, "{from}");
            let v = PT.replace(from, to);
            assert!(!fires(&v, "__k-pt"), "{v}");
        }
    }

    /// Operands a kernel evaluates once, outside its fn or loop,
    /// that read the fn's params or the loop's locals: no kernel,
    /// the ordinary answers.
    #[test]
    fn hoisted_operands_reading_inner_locals_stay_ordinary() {
        let src = format!(
            "{} {} (defn hit3 [tlb idx] (some (fn [[vpns _]] (= (subvec vpns 0 (count vpns)) (subvec idx 0 2))) tlb))
             (defn hit4 [tlb lv] (some (fn [[vpns _]] (= (subvec vpns 0 lv) (subvec (vec vpns) 0 lv))) tlb))",
            ARGMIN.replace("(>= i m)", "(>= i (- m i))"),
            ARGMIN.replace("(defn pick ", "(defn pick0 "),
        );
        let mut eval = boot();
        let own = kernels_of(&mut eval, &src).expect("analyzes");
        assert_eq!(own, ["__k-argmin?", "__k-memo-hit"], "only pick0 fires");
        let calls = "[(pick 4 [false false false false] [0 0 0 0] [5 3 3 1] [0 1 0 0] 0)
                      (hit3 [[[4 5] 0]] [4 5 9]) (hit3 [[[4 5 6] 0]] [4 5 9])
                      (hit4 [[[4 5] 0] [[1 2] 1]] 2) (hit4 [[[4] 0]] 1)]";
        let want = answer(&src, calls, Road::Plain).expect("plain");
        assert!(want.ends_with(" [1 true nil true true]"), "{want}");
        for road in [Road::Kernels, Road::Rewritten] {
            assert_eq!(
                answer(&src, calls, road).as_deref(),
                Some(want.as_str()),
                "{road:?}"
            );
        }
    }

    #[test]
    fn nq_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            PLACE,
            "[(count (place 5 0 [] #{} #{} #{})) (vec (place 4 0 [] #{} #{} #{}))]",
            "__k-nq",
        );
    }

    #[test]
    fn memo_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            MOVES,
            "[(count (moves 6 :a :c :b)) (vec (moves 2 1 2 3))]",
            "__k-memo-has?",
        );
    }

    #[test]
    fn redgw_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            RED,
            "[(redrun redst [0 1 1 1 2 5 8]) (redrun (assoc redst :cap 0) [0 0 0])]",
            "__k-redgw",
        );
    }

    #[test]
    fn pt_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            PT,
            "[(pt-u pt-pts [0 1 2 3 4 5]) (pt-u pt-pts [2])]",
            "__k-pt",
        );
    }

    #[test]
    fn kd_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            KD,
            "[(kd-v kd-tree 0 20 0 20 nil nil nil nil) (kd-v kd-tree 0 10 0 20 0 20 0 20)]",
            "__k-kd",
        );
    }

    #[test]
    fn bfs_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            &BFS.replace("(+ k (nth rd u))", "(inc (nth rd u))"),
            "[(bfs [[1] [0 2] [1]] (conj clojure.lang.PersistentQueue/EMPTY 0) [0 -1 -1])]",
            "__k-bfs",
        );
    }

    #[test]
    fn ts_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            TS,
            "[(tsbfs [1 [2 nil nil] [3 nil [4 nil nil]]]) (tsbfs nil)]",
            "__k-ts",
        );
        mutants_keep_the_answers(
            TSB,
            "[(ts-build [\"1\" \"2\" \"#\" \"#\" \"3\" \"#\" \"#\"] 0) (ts-build [\"#\"] 0)]",
            "__k-tsb",
        );
    }

    #[test]
    fn argmin_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            ARGMIN,
            "[(pick 3 [false false false] [0 0 0] [5 3 3] [0 1 0] 0) (pick 3 [false true false] [0 0 9] [5 3 3] [0 1 0] 0)]",
            "__k-argmin?",
        );
    }

    #[test]
    fn prefix_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            PREFIX,
            "[(hit {[1 2 3] :a [4 5 6] :b} [4 5 9] 2) (hit [[[1 2] 0] [[3 4] 1]] [3 4] 2)]",
            "__k-prefix",
        );
    }

    #[test]
    fn bw_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            BWAC,
            "[(bwac bwac0 2 [0 1] [[0.5 0.5] [0.25 0.75]] [[[0.1 0.2] [0.3 0.4]]])]",
            "__k-bwacc",
        );
        mutants_keep_the_answers(
            BWXS,
            "[(bwxs [[0.5 0.25] [1.0 2.0]] [[1.0 1.5] [2.0 2.5]] [[0.5 1.5] [2.5 3.5]] [[1.5 2.5 3.5] [4.5 5.5 6.5]] [2 0])]",
            "__k-bwxis",
        );
    }

    #[test]
    fn site_mutants_keep_the_answers() {
        mutants_keep_the_answers(
            "(defn go [q gamma p hi e] (let [table (loop [j 0 cur 1 t {}] (if (>= j q) t (recur (inc j) (rem (* cur gamma) p) (assoc t cur j))))] (loop [k 0 xi 0 hcur hi qk 1] (if (>= k e) xi (let [dk (get table hcur)] (recur (inc k) (+ xi (* dk qk)) hcur (* qk q)))))))",
            "[(go 5 4 11 9 1) (go 5 4 11 9 2) (go 3 2 7 2 9)]",
            "__k-probe-ok?",
        );
        mutants_keep_the_answers(
            "(defn go [a i k f] (loop [j 0 r a] (if (>= j 2) r (recur (inc j) (assoc-in r [i j] (+ (nth (nth r i) j) (* (nth (nth r k) j) f)))))))",
            "[(go [[1.0 2.0] [3.0 4.0]] 0 1 10.0) (go [[1 2] [3 4]] 1 0 2)]",
            "__k-mrow",
        );
    }
}
