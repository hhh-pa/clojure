// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! The register VM (#226): analyzed [`Expr`] trees compile to nested
//! closures ([`Exec`]) over flat per-call register frames.
//!
//! The tree evaluator keeps every local in a linked chain of shared
//! frames (one allocation per `let`/call, a chain walk per read) so
//! closures can capture the chain. Here each fn arity runs over one
//! flat register array sized at compile time: params, `let` and
//! `loop` locals are register writes, `recur` rewrites the loop's
//! registers in place, and closures capture the values they use
//! (Clojure locals are immutable, so a value snapshot is the same
//! observable state the shared frame gave). An analyzed local is an
//! absolute lexical index; the compiler maps each to a register, a
//! captured slot ([`Loc::Up`]), or a `letfn` sibling ([`Loc::Rec`]).
//!
//! Forms the VM does not compile run on the tree evaluator
//! ([`escape`]): the visible locals are copied into a fresh [`Env`]
//! at their lexical indexes, so the tree evaluator sees exactly the
//! frame it would have built. A `recur` from such a subtree arrives
//! as the ordinary `Signal::Recur(values)`; the VM's own `recur`
//! writes the target registers first and signals with an empty
//! vector (no allocation).

use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use clj_value::{Map, Symbol, ThrowClass, Throwable, Value, Var, Vector};
use smallvec::SmallVec;

use crate::env::{Env, SharedRegistry};
use crate::error::{NativeError, Signal};
use crate::eval::Evaluator;
use crate::expr::{
    Arity, CaseTest, Catch, DirectCall, Expr, FunExpr, InlineCall, Pattern, VecPattern,
    pattern_count,
};
use crate::ext::{Closure, FastArith};
use clj_reader::Span;

/// Compiled code producing a `T` against the running frame.
pub(crate) type Code<T> =
    Box<dyn for<'f> Fn(&mut Evaluator, &mut Frame<'f>) -> Result<T, Signal> + Send + Sync>;

/// One compiled node: evaluate against the running frame.
pub(crate) type Exec = Code<Value>;

/// A compiled branch test: a form's truthiness (comparisons and
/// boolean intrinsics answer without a boolean `Value`).
pub(crate) type Test = Code<bool>;

/// A running frame: this call's registers, the closure's captured
/// values, and its `letfn` group (empty when none).
pub(crate) struct Frame<'f> {
    pub(crate) regs: &'f mut [Value],
    pub(crate) up: &'f [Value],
    pub(crate) rec: &'f [Value],
}

impl Frame<'_> {
    pub(crate) fn get(&self, loc: Loc) -> &Value {
        match loc {
            Loc::Reg(r) => &self.regs[r],
            Loc::Up(u) => &self.up[u],
            Loc::Rec(j) => &self.rec[j],
        }
    }
}

/// Where a lexical local lives at run time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Loc {
    Reg(usize),
    Up(usize),
    Rec(usize),
}

/// A compiled fn: the closure's code plus the analyzed source (the
/// `Closure::arities` every closure over it shares).
pub(crate) struct CompiledFun {
    pub(crate) display: Arc<str>,
    pub(crate) source: Arc<[Arity]>,
    /// The lexical index of the first param (locals below it are
    /// captured or the fn's own `letfn` names).
    pub(crate) base: usize,
    arities: Box<[CompiledArity]>,
    scalar_scope: Option<Box<ScalarScope>>,
}

impl std::fmt::Debug for CompiledFun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledFun")
            .field("display", &self.display)
            .finish_non_exhaustive()
    }
}

/// An arity's binding preamble as one exec (destructuring steps
/// run before the body).
fn arity_bind(binds: Vec<Exec>) -> Option<Exec> {
    match binds.len() {
        0 => None,
        _ => Some(Box::new(move |ev, f| {
            for b in &binds {
                b(ev, f)?;
            }
            Ok(Value::Nil)
        })),
    }
}

/// One compiled arity: params arrive in registers `0..fixed` (the
/// rest seq at `fixed` when variadic); `bind` destructures them into
/// their names' registers before every body run (initial and after
/// each `recur`).
pub(crate) struct CompiledArity {
    fixed: usize,
    variadic: bool,
    nregs: usize,
    bind: Option<Exec>,
    body: Exec,
    scalar: Option<Box<ScalarArity>>,
}

/// Capture indexes shared by the function's scalar arities.
struct ScalarScope {
    rec: Box<[usize]>,
    captures: Box<[usize]>,
}

/// A fixed arity compiles to scalar code once it runs enough calls
/// or is used as a reducer over a counted range.
struct ScalarArity {
    arity: usize,
    calls: AtomicU32,
    program: OnceLock<Option<Box<crate::vm_scalar::ScalarFunction>>>,
}

/// A VM closure's run-time half: the code, the captured values, and
/// the `letfn` group (set once every sibling exists).
#[derive(Clone)]
pub(crate) struct VmCode {
    pub(crate) fun: Arc<CompiledFun>,
    pub(crate) captured: Arc<[Value]>,
    pub(crate) rec: Option<Arc<OnceLock<Box<[Value]>>>>,
}

impl std::fmt::Debug for VmCode {
    /// The group is cyclic (a named fn is its own sibling), so only
    /// its size shows.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VmCode")
            .field("fun", &self.fun)
            .field("captured", &self.captured)
            .field(
                "rec",
                &self.rec.as_ref().and_then(|g| g.get()).map(|g| g.len()),
            )
            .finish()
    }
}

impl VmCode {
    fn recursive_bindings(&self) -> &[Value] {
        self.rec
            .as_ref()
            .and_then(|g| g.get())
            .map_or(&[][..], |g| &g[..])
    }
}

/// A compiled top-level form and its register count.
pub(crate) struct TopCode {
    nregs: usize,
    exec: Exec,
}

/// One inlined HOF parameter (see
/// [`Compiler::bind_inline_param`]): the register taking the raw
/// value each iteration plus, for a destructured pattern, the
/// step unpacking it into the pattern's registers.
struct InlineParam {
    raw: usize,
    bind: Option<Exec>,
}

/// One fused `for` level's coll: an indexed vector or a counted
/// long range (`None`: walk as a seq).
enum ForInput {
    Vec(Vector, usize),
    Range(i64, i64, usize),
}

/// A fused `for` level's coll when directly indexable.
fn for_input(coll: &Value) -> Option<ForInput> {
    if let Value::Vector(v) = coll {
        return Some(ForInput::Vec(v.clone(), v.len()));
    }
    let (cur, step, n) = crate::seqs::long_range(coll)?;
    Some(ForInput::Range(
        cur,
        step,
        usize::try_from(n).unwrap_or(usize::MAX),
    ))
}

impl ForInput {
    /// The level's item count.
    fn len(&self) -> usize {
        match self {
            ForInput::Vec(_, len) => *len,
            ForInput::Range(_, _, n) => *n,
        }
    }

    /// The level's `k`th item in order (like `walk_direct`'s).
    fn at(&self, k: usize) -> Value {
        match self {
            ForInput::Vec(v, _) => v.get(k).unwrap_or(Value::Nil),
            ForInput::Range(cur, step, _) => Value::Int(cur + (k as i64) * step),
        }
    }
}

/// A matched two-level `for` comprehension (see `for_nest_shape`):
/// an outer `mapcat` stage over an inner `map`/`__for-keep*`
/// stage, with the pieces the fused walk compiles. Anything else
/// (other arities, named/rest/multi-arity fns, deeper nests,
/// `:while`, a computed skip) falls back.
struct ForNest<'e> {
    mapcat: &'e DirectCall,
    inner: &'e DirectCall,
    outer_pat: &'e Pattern,
    inner_pat: &'e Pattern,
    inner_coll: &'e Expr,
    inner_body: &'e [Expr],
    skip: Option<&'e Expr>,
}

/// Snapshot a for-nest's three call sites (a rebound op falls
/// back).
fn nest_sites(calls: [&DirectCall; 3]) -> [crate::vm_ops::Site; 3] {
    calls.map(|c| crate::vm_ops::Site::new(site_of(c)))
}

/// A for-nest's liveness body: the inner body plus trailing
/// synthetic uses keeping the outer params live (they rebind
/// per outer item, not per inner one, so the inner body must
/// never move them).
fn nest_live_body(inner_body: &[Expr], outer_pat: &Pattern, base: usize) -> Vec<Expr> {
    let mut live_body = inner_body.to_vec();
    live_body.extend((0..pattern_count(outer_pat)).map(|k| Expr::Local(base + k)));
    live_body
}

/// One `try_for_count` item: bind it, run the body, and answer
/// whether it counts (not dropped by the skip identity).
fn for_count_item(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    head: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
) -> Result<bool, Signal> {
    set_reg(&mut f.regs[raw], head);
    if let Some(bind) = bind {
        bind(ev, f)?;
    }
    let mut out = Value::Nil;
    for step in body.iter() {
        out = step(ev, f)?;
    }
    let dropped = match skip_val {
        Some(skip) => crate::lazy::keep_dropped(&out, Some(skip)),
        None => false,
    };
    Ok(!dropped)
}

/// A `try_for_count` direct inner walk: index and count.
#[allow(clippy::too_many_arguments)]
fn for_count_direct(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    inner_walk: &ForInput,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
    n: &mut usize,
) -> Result<(), Signal> {
    for k in 0..inner_walk.len() {
        let head = inner_walk.at(k);
        if for_count_item(ev, f, head, raw, bind, body, skip_val)? {
            *n += 1;
        }
    }
    Ok(())
}

/// A `try_for_count` seq inner walk: step and count.
#[allow(clippy::too_many_arguments)]
fn for_count_seq(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    inner_coll: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
    n: &mut usize,
) -> Result<(), Signal> {
    use crate::ns::signal_to_native;
    use crate::seqs::{Walk, walk_seq};
    walk_seq(ev, inner_coll, |ev, head| {
        if for_count_item(ev, f, head.clone(), raw, bind, body, skip_val)
            .map_err(signal_to_native)?
        {
            *n += 1;
        }
        Ok(Walk::Continue)
    })
    .map_err(|e| ev.throw(e))?;
    Ok(())
}

/// A `try_for_count` walk: the outer level direct, each inner
/// coll direct or stepped.
#[allow(clippy::too_many_arguments)]
fn for_count_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    outer_walk: &ForInput,
    outer_raw: usize,
    outer_bind: &Option<Exec>,
    inner_coll_op: &Operand,
    inner_raw: usize,
    inner_bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        let mut n: usize = 0;
        for oi in 0..outer_walk.len() {
            let outer_head = outer_walk.at(oi);
            set_reg(&mut f.regs[outer_raw], outer_head);
            if let Some(bind) = outer_bind {
                bind(ev, f)?;
            }
            let inner_coll = inner_coll_op.eval(ev, f)?;
            match for_input(&inner_coll) {
                Some(inner_walk) => {
                    for_count_direct(
                        ev,
                        f,
                        &inner_walk,
                        inner_raw,
                        inner_bind,
                        body,
                        skip_val,
                        &mut n,
                    )?;
                }
                None => {
                    for_count_seq(
                        ev, f, inner_coll, inner_raw, inner_bind, body, skip_val, &mut n,
                    )?;
                }
            }
        }
        Ok(Value::Int(n as i64))
    })
}

/// Evaluate an optional operand.
fn eval_opt_operand(
    op: &Option<Operand>,
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
) -> Result<Option<Value>, Signal> {
    match op {
        Some(op) => Ok(Some(op.eval(ev, f)?)),
        None => Ok(None),
    }
}

/// A foldable for-reduce (see `try_for_reduce`): `(reduce f
/// [init] for-form)` over a two-level nest. Returns `f`, the
/// init, the form, and the nest.
fn for_reduce_shape<'e>(
    call: &'e DirectCall,
) -> Option<(&'e Expr, Option<&'e Expr>, &'e Expr, ForNest<'e>)> {
    let (args, Some("reduce")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
        return None;
    };
    let (f, init, for_form) = match args {
        [f, init, for_form] => (f, Some(init), for_form),
        [f, for_form] => (f, None, for_form),
        _ => return None,
    };
    let nest = for_nest_shape(for_form)?;
    Some((f, init, for_form, nest))
}

/// One `try_for_reduce` native fallback: the ordinary reduce on
/// the evaluated values.
fn for_reduce_native(
    ev: &mut Evaluator,
    span: Span,
    f_val: Value,
    acc_val: Option<Value>,
    for_val: Value,
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        let mut args: SmallVec<[Value; 4]> = SmallVec::new();
        args.push(f_val);
        if let Some(init) = acc_val {
            args.push(init);
        }
        args.push(for_val);
        crate::seqs::native_reduce_owned(ev, args).map_err(|e| ev.throw(e))
    })
}

/// One `try_for_reduce` fold step: combine `out` into the
/// accumulator (a `reduced` output stops the walk with its
/// value, like the native).
fn for_reduce_fold(
    ev: &mut Evaluator,
    out: Value,
    acc: &mut Option<Value>,
    prep: &Option<Prepared<'_>>,
    f_val: &Value,
) -> Result<bool, Signal> {
    match acc.take() {
        Some(taken) => {
            let stepped = match prep {
                Some(p) => p.call2(ev, taken, out)?,
                None => {
                    let mut step_args: SmallVec<[Value; 4]> = SmallVec::new();
                    step_args.push(taken);
                    step_args.push(out);
                    crate::seqs::call_checked_owned(ev, f_val, step_args)
                        .map_err(|e| ev.throw(e))?
                }
            };
            if let Some(inner) = crate::core::as_reduced(&stepped) {
                *acc = Some(inner.clone());
                return Ok(true);
            }
            *acc = Some(stepped);
        }
        None => *acc = Some(out),
    }
    Ok(false)
}

/// One `try_for_reduce` item: bind it, run the body, and
/// answer the output unless the skip identity drops it.
fn for_reduce_item(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    head: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
) -> Result<Option<Value>, Signal> {
    set_reg(&mut f.regs[raw], head);
    if let Some(bind) = bind {
        bind(ev, f)?;
    }
    let mut out = Value::Nil;
    for step in body.iter() {
        out = step(ev, f)?;
    }
    if let Some(skip) = skip_val {
        if crate::lazy::keep_dropped(&out, Some(skip)) {
            return Ok(None);
        }
    }
    Ok(Some(out))
}

/// A `try_for_reduce` direct inner walk: fold indexed items
/// (answers whether a `reduced` stopped the walk).
#[allow(clippy::too_many_arguments)]
fn for_reduce_direct(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    inner_walk: &ForInput,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
    acc: &mut Option<Value>,
    prep: &Option<Prepared<'_>>,
    f_val: &Value,
) -> Result<bool, Signal> {
    for k in 0..inner_walk.len() {
        let head = inner_walk.at(k);
        let Some(out) = for_reduce_item(ev, f, head, raw, bind, body, skip_val)? else {
            continue;
        };
        if for_reduce_fold(ev, out, acc, prep, f_val)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A `try_for_reduce` seq inner walk: fold stepped items
/// (answers whether a `reduced` stopped the walk).
#[allow(clippy::too_many_arguments)]
fn for_reduce_seq(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    inner_coll: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
    acc: &mut Option<Value>,
    prep: &Option<Prepared<'_>>,
    f_val: &Value,
) -> Result<bool, Signal> {
    use crate::ns::signal_to_native;
    use crate::seqs::{Walk, walk_seq};
    let mut stopped = false;
    walk_seq(ev, inner_coll, |ev, head| {
        let Some(out) = for_reduce_item(ev, f, head.clone(), raw, bind, body, skip_val)
            .map_err(signal_to_native)?
        else {
            return Ok(Walk::Continue);
        };
        if for_reduce_fold(ev, out, acc, prep, f_val).map_err(signal_to_native)? {
            stopped = true;
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })
    .map_err(|e| ev.throw(e))?;
    Ok(stopped)
}

/// A `try_for_reduce` walk: the outer level direct, each inner
/// coll direct or stepped, folding through `f` (the two-arg
/// form seeds from the first item, like the native).
#[allow(clippy::too_many_arguments)]
fn for_reduce_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    outer_walk: &ForInput,
    outer_raw: usize,
    outer_bind: &Option<Exec>,
    inner_coll_op: &Operand,
    inner_raw: usize,
    inner_bind: &Option<Exec>,
    body: &[Exec],
    skip_val: &Option<Value>,
    acc_val: Option<Value>,
    prep: &Option<Prepared<'_>>,
    f_val: &Value,
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        let mut acc = acc_val;
        'outer: for oi in 0..outer_walk.len() {
            let outer_head = outer_walk.at(oi);
            set_reg(&mut f.regs[outer_raw], outer_head);
            if let Some(bind) = outer_bind {
                bind(ev, f)?;
            }
            let inner_coll = inner_coll_op.eval(ev, f)?;
            match for_input(&inner_coll) {
                Some(inner_walk) => {
                    if for_reduce_direct(
                        ev,
                        f,
                        &inner_walk,
                        inner_raw,
                        inner_bind,
                        body,
                        skip_val,
                        &mut acc,
                        prep,
                        f_val,
                    )? {
                        break 'outer;
                    }
                }
                None => {
                    if for_reduce_seq(
                        ev, f, inner_coll, inner_raw, inner_bind, body, skip_val, &mut acc, prep,
                        f_val,
                    )? {
                        break 'outer;
                    }
                }
            }
        }
        match acc {
            Some(v) => Ok(v),
            None => crate::seqs::call_checked(ev, f_val, &[]).map_err(|e| ev.throw(e)),
        }
    })
}

/// A one-param anonymous fn literal's arity: single arity, no
/// rest (see [`Compiler::try_mapv_inline`]'s shape rules).
fn fn_arity_shape(f: &Expr) -> Option<&Arity> {
    anon_fn_arity(f).map(|(_, arity)| arity)
}

/// An anonymous fn literal with one fixed arity (no rest): the fn
/// and that arity.
fn anon_fn_arity(f: &Expr) -> Option<(&FunExpr, &Arity)> {
    let Expr::Fn(fun) = f else {
        return None;
    };
    // Anonymous only: named fns analyze to `LetFn`, so the display
    // arm never fires alone — it rides the rest check's line.
    let anon = fun.display.contains("/fn--");
    let [arity] = &fun.arities[..] else {
        return None;
    };
    if !anon || arity.rest.is_some() {
        return None;
    }
    Some((fun, arity))
}

/// Match `(mapcat (fn [i] INNER) r1)` with `INNER` a single map
/// or keep stage over a literal fn, as `for` expands two
/// bindings (see `for_nest_shape`).
fn for_nest_shape(for_form: &Expr) -> Option<ForNest<'_>> {
    let Expr::DirectNative(mapcat) = for_form else {
        return None;
    };
    if crate::vm_ops::core_name(mapcat) != Some("mapcat") {
        return None;
    }
    let [outer_fn, _] = mapcat.args.as_slice() else {
        return None;
    };
    let outer_arity = fn_arity_shape(outer_fn)?;
    let [outer_pat] = outer_arity.fixed.as_slice() else {
        return None;
    };
    let [inner_form] = outer_arity.body.as_slice() else {
        return None;
    };
    let Expr::DirectNative(inner) = inner_form else {
        return None;
    };
    match crate::vm_ops::core_name(inner) {
        Some("map") => {
            let [inner_fn, inner_coll] = inner.args.as_slice() else {
                return None;
            };
            let inner_arity = fn_arity_shape(inner_fn)?;
            let (inlineable, _) = mapv_inlineable_strict(&inner_arity.body);
            if !inlineable {
                return None;
            }
            let [inner_pat] = inner_arity.fixed.as_slice() else {
                return None;
            };
            Some(ForNest {
                mapcat,
                inner,
                outer_pat,
                inner_pat,
                inner_coll,
                inner_body: &inner_arity.body,
                skip: None,
            })
        }
        Some("__for-keep*") => {
            let [inner_fn, inner_coll, skip] = inner.args.as_slice() else {
                return None;
            };
            if !matches!(skip, Expr::Global(_) | Expr::Quote(_) | Expr::Literal(_)) {
                return None;
            }
            let inner_arity = fn_arity_shape(inner_fn)?;
            let (inlineable, _) = mapv_inlineable_strict(&inner_arity.body);
            if !inlineable {
                return None;
            }
            let [inner_pat] = inner_arity.fixed.as_slice() else {
                return None;
            };
            Some(ForNest {
                mapcat,
                inner,
                outer_pat,
                inner_pat,
                inner_coll,
                inner_body: &inner_arity.body,
                skip: Some(skip),
            })
        }
        _ => None,
    }
}

/// A shared nil for borrowed map-kv lookups.
const MAP_KV_NIL: Value = Value::Nil;

/// One `try_mapv_map_str` part: the key, the value, a `(:kw
/// v)` lookup, or a hoisted read.
enum MapvStrPart {
    Key,
    Val,
    Kw(Value),
    Hoist(usize),
}

/// A mappable map-str (see `try_mapv_map_str`): `(mapv (fn
/// [[k v]] (str ...)) coll)`. Returns the collection and the
/// `str` call.
fn mapv_map_str_shape(call: &DirectCall) -> Option<(&Expr, &DirectCall)> {
    let ([pred, coll], Some("mapv")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
    else {
        return None;
    };
    let Expr::Fn(fun) = pred else {
        return None;
    };
    // Anonymous only: named fns analyze to `LetFn`, so the display
    // arm never fires alone — it rides the rest check's line.
    let anon = fun.display.contains("/fn--");
    let [arity] = &fun.arities[..] else {
        return None;
    };
    if !anon || arity.rest.is_some() {
        return None;
    }
    let [elem_pat] = arity.fixed.as_slice() else {
        return None;
    };
    let Pattern::Vec(vp) = elem_pat else {
        return None;
    };
    pat_vec_syms(vp, 2)?;
    let [body] = arity.body.as_slice() else {
        return None;
    };
    let Expr::DirectNative(str_call) = body else {
        return None;
    };
    if crate::vm_ops::core_name(str_call) != Some("str") {
        return None;
    }
    if str_call.args.is_empty() {
        return None;
    }
    Some((coll, str_call))
}

/// `try_mapv_map_str` parts over the pair params: keys, values,
/// keyword lookups, and hoisted reads. Returns the parts, the
/// hoisted operands, and whether any keyword part reads values.
fn mapv_map_str_parts(
    compiler: &mut Compiler,
    args: &[Expr],
    base: usize,
) -> Option<(Vec<MapvStrPart>, Vec<crate::vm_ops::InPlace>, bool)> {
    let mut parts: Vec<MapvStrPart> = Vec::with_capacity(args.len());
    let mut hoists: Vec<crate::vm_ops::InPlace> = Vec::new();
    let mut has_kw = false;
    for p in args {
        if let Expr::Local(i) = p {
            if *i == base {
                parts.push(MapvStrPart::Key);
                continue;
            }
            if *i == base + 1 {
                parts.push(MapvStrPart::Val);
                continue;
            }
        }
        if let Some(kw) = map_kv_target(p, base + 1) {
            has_kw = true;
            parts.push(MapvStrPart::Kw(Value::Keyword(kw)));
            continue;
        }
        parts.push(MapvStrPart::Hoist(hoists.len()));
        hoists.push(compiler.in_place(p)?);
    }
    Some((parts, hoists, has_kw))
}

/// One `try_mapv_map_str` walk: each entry's parts through the
/// same `str` builder.
#[allow(clippy::too_many_arguments)]
fn mapv_map_str_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    fallback: &Exec,
    m: &Map,
    parts: &[MapvStrPart],
    hoisted: &[Value],
    has_kw: bool,
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        let mut out = Vec::with_capacity(m.iter().size_hint().0);
        for (k, v) in m.iter() {
            if has_kw && !matches!(v, Value::Map(_) | Value::Nil) {
                return fallback(ev, f);
            }
            let mut s = String::new();
            for p in parts {
                let pv: &Value = match p {
                    MapvStrPart::Key => k,
                    MapvStrPart::Val => v,
                    MapvStrPart::Kw(kv) => match v {
                        Value::Map(vm) => vm.get(kv).unwrap_or(&MAP_KV_NIL),
                        _ => &MAP_KV_NIL,
                    },
                    MapvStrPart::Hoist(i) => &hoisted[*i],
                };
                crate::core::str_push(&mut s, ev, pv).map_err(|e| ev.throw(e))?;
            }
            out.push(Value::Str(s.into()));
        }
        Ok(Value::Vector(Vector::from_vec(out)))
    })
}

/// One `try_some_map_kv` walk outcome: a hit key, a miss, or a
/// decline (the ordinary call).
enum KvOut {
    Hit(Value),
    Miss,
    Decline,
}

/// Walk one `try_some_map_kv` map: the first key whose value
/// equals `x` under the keyword.
fn some_map_kv_walk(m: &Map, kw: &Value, x: &Value) -> KvOut {
    for (k, v) in m.iter() {
        let kv: &Value = match v {
            Value::Map(vm) => vm.get(kw).unwrap_or(&MAP_KV_NIL),
            Value::Nil => &MAP_KV_NIL,
            _ => return KvOut::Decline,
        };
        match map_kv_plain_eq(kv, x) {
            Some(true) => return KvOut::Hit(k.clone()),
            Some(false) => continue,
            None => return KvOut::Decline,
        }
    }
    KvOut::Miss
}

/// A `try_some_map_kv` returned local: the key param, allowing a
/// one-form `do` around it.
fn some_map_kv_ret(then: &Expr, base: usize) -> Option<()> {
    let returned = match then {
        Expr::Local(i) => i,
        Expr::Do(body) => match body.as_slice() {
            [Expr::Local(i)] => i,
            _ => return None,
        },
        _ => return None,
    };
    if *returned != base {
        return None;
    }
    Some(())
}

/// A searchable map-kv (see `try_some_map_kv`): `(some (fn [[k
/// v]] (when (= (:kw v) x) k)) coll)`. Returns the collection,
/// the `=` call, the keyword, and the compared form.
fn some_map_kv_shape(
    call: &DirectCall,
    base: usize,
) -> Option<(&Expr, &DirectCall, clj_value::Keyword, &Expr)> {
    let ([pred, coll], Some("some")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
    else {
        return None;
    };
    let Expr::Fn(fun) = pred else {
        return None;
    };
    // Anonymous only: named fns analyze to `LetFn`, so the display
    // arm never fires alone — it rides the arity check's line.
    let anon = fun.display.contains("/fn--");
    if !anon || fun.arities.len() != 1 {
        return None;
    }
    let arity = &fun.arities[0];
    if arity.rest.is_some() {
        return None;
    }
    let [elem_pat] = arity.fixed.as_slice() else {
        return None;
    };
    let Pattern::Vec(vp) = elem_pat else {
        return None;
    };
    if vp.rest.is_some() || vp.as_sym.is_some() {
        return None;
    }
    if vp.fixed.len() != 2 || !vp.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_))) {
        return None;
    }
    let [body] = arity.body.as_slice() else {
        return None;
    };
    let Expr::If { test, then, els } = body else {
        return None;
    };
    let Expr::Literal(Value::Nil) = els.as_ref() else {
        return None;
    };
    // `when` wraps its body in a `do`.
    some_map_kv_ret(then.as_ref(), base)?;
    let Expr::DirectNative(eq) = test.as_ref() else {
        return None;
    };
    if crate::vm_ops::core_name(eq) != Some("=") {
        return None;
    }
    let [a, b] = eq.args.as_slice() else {
        return None;
    };
    let (kw, x_expr) = map_kv_target(a, base + 1)
        .map(|kw| (kw, b))
        .or_else(|| map_kv_target(b, base + 1).map(|kw| (kw, a)))?;
    Some((coll, eq, kw, x_expr))
}

/// A `(:kw v)` one-arg keyword lookup of local `v`: the keyword
/// (`None` for any other shape, including a fallback arg).
fn map_kv_target(e: &Expr, v: usize) -> Option<clj_value::Keyword> {
    let Expr::Invoke { head, args, .. } = e else {
        return None;
    };
    let Expr::Literal(Value::Keyword(kw)) = head.as_ref() else {
        return None;
    };
    let [target] = args.as_slice() else {
        return None;
    };
    let Expr::Local(i) = target else {
        return None;
    };
    if *i != v {
        return None;
    }
    Some(kw.clone())
}

/// Same-variant scalar equality (`None`: look the pair up the
/// ordinary way — cross-type numerics and exotic values keep
/// `=`'s semantics, including any user-defined equality).
fn map_kv_plain_eq(a: &Value, b: &Value) -> Option<bool> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x == y),
        (Value::Double(x), Value::Double(y)) => Some(x == y),
        (Value::Bool(x), Value::Bool(y)) => Some(x == y),
        (Value::Char(x), Value::Char(y)) => Some(x == y),
        (Value::Str(x), Value::Str(y)) => Some(x == y),
        (Value::Keyword(x), Value::Keyword(y)) => Some(x == y),
        (Value::Symbol(x), Value::Symbol(y)) => Some(x == y),
        (Value::Nil, Value::Nil) => Some(true),
        _ => None,
    }
}

/// An inlined call site's scalar tier-up state: the boxed walk
/// starts fast, and past the native's own hot threshold a primed
/// scalar program (fused, unboxed) takes over through the native.
#[derive(Default)]
struct InlineTier {
    /// The program check: 0 = unknown, 1 = primed, 2 = walk.
    ready: AtomicU8,
    /// Items walked inline so far.
    items: AtomicU64,
}

/// A tiered inline walk's hot path: past the threshold with a
/// primed scalar program, the native (fused, unboxed) beats the
/// boxed walk. `Some` (hit or error) finishes the call.
fn inline_tier_up(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    tier_kit: &Option<(Operand, Arc<CompiledFun>, Arc<InlineTier>)>,
    cur: &Value,
    native: fn(&mut Evaluator, SmallVec<[Value; 4]>) -> Result<Value, crate::error::NativeError>,
) -> Option<Result<Value, Signal>> {
    let (fun_op, fun, tier) = tier_kit.as_ref()?;
    tier.items.fetch_add(walk_len(cur), Ordering::Relaxed);
    if tier_native(ev, tier, fun, 1) {
        return Some(fun_op.eval(ev, f).and_then(|f_val| {
            ev.with_native_span(span, |ev| {
                let mut args: SmallVec<[Value; 4]> = SmallVec::new();
                args.push(f_val);
                args.push(cur.clone());
                native(ev, args).map_err(|e| ev.throw(e))
            })
        }));
    }
    None
}

/// A `try_mapv_inline` boxed walk: the body per item into a
/// transient (the native's own walk; only the per-item call is
/// inlined).
fn mapv_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    cur: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        use crate::ns::signal_to_native;
        use crate::seqs::{Walk, walk_seq};
        let mut tv = clj_value::TransientVector::new();
        walk_seq(ev, cur, |ev, head| {
            set_reg(&mut f.regs[raw], head.clone());
            if let Some(bind) = bind {
                bind(ev, f).map_err(signal_to_native)?;
            }
            let mut out = Value::Nil;
            for step in body.iter() {
                out = step(ev, f).map_err(signal_to_native)?;
            }
            tv.conj(out).expect("fresh transient accepts conj");
            Ok(Walk::Continue)
        })
        .map_err(|e| ev.throw(e))?;
        Ok(Value::Vector(
            tv.persistent().expect("fresh transient is valid at freeze"),
        ))
    })
}

/// A `try_every_inline` boxed walk: the body per item until
/// the first falsy (the native's own walk; only the per-item
/// call is inlined).
fn every_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    cur: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        use crate::ns::signal_to_native;
        use crate::seqs::{Walk, walk_seq};
        let mut all = true;
        walk_seq(ev, cur, |ev, head| {
            set_reg(&mut f.regs[raw], head.clone());
            if let Some(bind) = bind {
                bind(ev, f).map_err(signal_to_native)?;
            }
            let mut out = Value::Nil;
            for step in body.iter() {
                out = step(ev, f).map_err(signal_to_native)?;
            }
            if !out.is_truthy() {
                all = false;
                return Ok(Walk::Stop);
            }
            Ok(Walk::Continue)
        })
        .map_err(|e| ev.throw(e))?;
        Ok(Value::Bool(all))
    })
}

/// One `try_mapv_multi` direct input: a vector (plus length)
/// or a counted range.
enum MultiInput {
    Vec(Vector, usize),
    Range(i64, i64, usize),
}

/// A multi-coll mapv (see `try_mapv_multi`): `(mapv f c1 c2
/// ...)` over an inlineable multi-arg anonymous fn. Returns
/// `f`, the colls, and the arity.
fn mapv_multi_shape(call: &DirectCall) -> Option<(&FunExpr, &[Expr], &Arity)> {
    let (args, Some("mapv")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
        return None;
    };
    if args.len() < 3 {
        return None;
    }
    let f = &args[0];
    let colls = &args[1..];
    let Expr::Fn(fun) = f else {
        return None;
    };
    // Anonymous only: named fns analyze to `LetFn`, so the display
    // arm never fires alone — it rides the arity check's line.
    let anon = fun.display.contains("/fn--");
    let [arity] = &fun.arities[..] else {
        return None;
    };
    if !anon || arity.rest.is_some() || arity.fixed.len() != colls.len() {
        return None;
    }
    let (inlineable, _) = mapv_inlineable_nested(&arity.body);
    if !inlineable {
        return None;
    }
    Some((fun, colls, arity))
}

/// A `try_mapv_multi` native fallback: unless every coll is a
/// vector or counted range, the ordinary call on the evaluated
/// values (no re-eval). `Some` (hit or error) finishes the
/// call.
fn mapv_multi_native(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    fun_op: &Operand,
    colls: &SmallVec<[Value; 4]>,
) -> Result<Option<Value>, Signal> {
    let direct = colls
        .iter()
        .all(|coll| matches!(coll, Value::Vector(_)) || crate::seqs::long_range(coll).is_some());
    if direct {
        return Ok(None);
    }
    // The operand is a fn literal (infallible), but its type is
    // fallible, so the error propagates from this same line.
    let f_val = fun_op.eval(ev, f)?;
    Ok(Some(ev.with_native_span(span, |ev| {
        let mut args: SmallVec<[Value; 4]> = SmallVec::new();
        args.push(f_val);
        args.extend(colls.iter().cloned());
        crate::seqs::native_mapv_owned(ev, args).map_err(|e| ev.throw(e))
    })?))
}

/// One `try_mapv_multi` item: bind the `k`th heads, run the
/// body.
fn mapv_multi_item(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    k: usize,
    params: &[InlineParam],
    inputs: &[MultiInput],
    body: &[Exec],
) -> Result<Value, Signal> {
    for (param, input) in params.iter().zip(inputs) {
        let head = match input {
            MultiInput::Vec(v, _) => v.get(k).unwrap_or(Value::Nil),
            MultiInput::Range(cur, step, _) => Value::Int(cur + (k as i64) * step),
        };
        set_reg(&mut f.regs[param.raw], head);
        if let Some(bind) = &param.bind {
            bind(ev, f)?;
        }
    }
    let mut out = Value::Nil;
    for step in body.iter() {
        out = step(ev, f)?;
    }
    Ok(out)
}

/// A `try_mapv_multi` direct walk: index the colls in lockstep
/// to the shortest, collecting into a transient.
fn mapv_multi_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    colls: &SmallVec<[Value; 4]>,
    params: &[InlineParam],
    body: &[Exec],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        let mut inputs: SmallVec<[MultiInput; 4]> = SmallVec::new();
        for coll in colls {
            if let Value::Vector(v) = coll {
                inputs.push(MultiInput::Vec(v.clone(), v.len()));
            } else {
                // Non-vectors are counted ranges here (the direct
                // check is total): the default only satisfies the
                // type, like the assert below.
                let (cur, step, n) = crate::seqs::long_range(coll).unwrap_or((0, 1, 0));
                inputs.push(MultiInput::Range(
                    cur,
                    step,
                    usize::try_from(n).unwrap_or(usize::MAX),
                ));
            }
        }
        debug_assert_eq!(inputs.len(), colls.len(), "the direct check is total");
        let mut tv = clj_value::TransientVector::new();
        let bound = inputs
            .iter()
            .map(|input| match input {
                MultiInput::Vec(_, len) => *len,
                MultiInput::Range(_, _, n) => *n,
            })
            .min()
            .unwrap_or(0);
        for k in 0..bound {
            let out = mapv_multi_item(ev, f, k, params, &inputs, body)?;
            tv.conj(out).expect("fresh transient accepts conj");
        }
        Ok(Value::Vector(
            tv.persistent().expect("fresh transient is valid at freeze"),
        ))
    })
}

/// A `try_some_inline` map walk: entries direct, like the
/// native (no seq between the map and its realization; an
/// early hit never builds the rest).
fn some_walk_map(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    m: &Map,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
) -> Result<Value, Signal> {
    let mut found = Value::Nil;
    for (key, value) in m.iter() {
        let entry = clj_value::map_entry(key.clone(), value.clone());
        set_reg(&mut f.regs[raw], entry);
        if let Some(bind) = bind {
            bind(ev, f)?;
        }
        let mut out = Value::Nil;
        for step in body {
            out = step(ev, f)?;
        }
        if out.is_truthy() {
            found = out;
            break;
        }
    }
    Ok(found)
}

/// A `try_some_inline` seq walk: the body per item until the
/// first truthy.
fn some_walk_seq(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    cur: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
) -> Result<Value, Signal> {
    use crate::ns::signal_to_native;
    use crate::seqs::{Walk, walk_seq};
    let mut found = Value::Nil;
    walk_seq(ev, cur, |ev, head| {
        set_reg(&mut f.regs[raw], head.clone());
        if let Some(bind) = bind {
            bind(ev, f).map_err(signal_to_native)?;
        }
        let mut out = Value::Nil;
        for step in body.iter() {
            out = step(ev, f).map_err(signal_to_native)?;
        }
        if out.is_truthy() {
            found = out;
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })
    .map_err(|e| ev.throw(e))?;
    Ok(found)
}

/// A `try_some_inline` boxed walk: maps direct, seqs stepped
/// (only the per-item call is inlined).
fn some_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    cur: Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        if let Value::Map(m) = &cur {
            return some_walk_map(ev, f, m, raw, bind, body);
        }
        some_walk_seq(ev, f, cur, raw, bind, body)
    })
}

/// An inlineable reduce's parts (see `try_reduce_inline`).
struct ReduceInline<'e> {
    /// The `f` form and its anonymous fn.
    f: &'e Expr,
    fun: &'e FunExpr,
    init: &'e Expr,
    coll: &'e Expr,
    body: &'e [Expr],
    acc_pat: &'e Pattern,
    elem_pat: &'e Pattern,
    /// Whether the body may tier.
    tiered: bool,
}

/// An inlineable reduce (see `try_reduce_inline`): `(reduce
/// f init coll)` over a two-arg anonymous fn.
fn reduce_inline_shape(call: &DirectCall) -> Option<ReduceInline<'_>> {
    let ([f, init, coll], Some("reduce")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
    else {
        return None;
    };
    let (fun, arity) = anon_fn_arity(f)?;
    let [acc_pat, elem_pat] = arity.fixed.as_slice() else {
        return None;
    };
    let (inlineable, has_call) = mapv_inlineable_strict(&arity.body);
    if !inlineable {
        return None;
    }
    let tiered =
        has_call && matches!(acc_pat, Pattern::Symbol(_)) && matches!(elem_pat, Pattern::Symbol(_));
    Some(ReduceInline {
        f,
        fun,
        init,
        coll,
        body: &arity.body,
        acc_pat,
        elem_pat,
        tiered,
    })
}

/// A `try_reduce_inline` eduction: eductions complete through
/// the native on the evaluated values. `Some` (hit or error)
/// finishes the call.
fn reduce_eduction(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    fun_op: &Operand,
    acc_val: &Value,
    cur: &Value,
) -> Option<Result<Value, Signal>> {
    crate::xform::Eduction::parts(cur)
        .is_some()
        .then(|| reduce_native(ev, f, span, fun_op, acc_val, cur))
}

/// `(reduce f acc cur)` through the native on evaluated values.
fn reduce_native(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    fun_op: &Operand,
    acc_val: &Value,
    cur: &Value,
) -> Result<Value, Signal> {
    fun_op.eval(ev, f).and_then(|f_val| {
        ev.with_native_span(span, |ev| {
            let mut args: SmallVec<[Value; 4]> = SmallVec::new();
            args.push(f_val);
            args.push(acc_val.clone());
            args.push(cur.clone());
            crate::seqs::native_reduce_owned(ev, args).map_err(|e| ev.throw(e))
        })
    })
}

/// A `try_reduce_inline` long range: the scalar tier when it
/// takes, else the inline walk. Returns whether the range road
/// ran plus a finished call, if any.
fn reduce_ranged(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    fun_op: &Operand,
    acc_val: &Value,
    cur: &Value,
) -> (bool, Option<Result<Value, Signal>>) {
    // `long_range` clamps its count at zero (it fits a `usize`).
    let Some((start, step, n)) = crate::seqs::long_range(cur)
        .and_then(|(start, step, count)| Some((start, step, usize::try_from(count).ok()?)))
        .filter(|&(_, _, n)| n >= 8)
    else {
        return (false, None);
    };
    let done = fun_op
        .eval(ev, f)
        .map(|f_val| reduce_range(ev, &f_val, acc_val, start, step, n));
    (true, done.transpose())
}

/// A `try_reduce_inline` tier-up: other colls past the hot
/// threshold run the native (declined ranges walk inline).
/// `Some` (hit or error) finishes the call.
#[allow(clippy::too_many_arguments)]
fn reduce_tier_up(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    tier_kit: &Option<(Arc<CompiledFun>, Arc<InlineTier>)>,
    fun_op: &Operand,
    acc_val: &Value,
    cur: &Value,
    ranged: bool,
) -> Option<Result<Value, Signal>> {
    if ranged {
        return None;
    }
    let (fun, tier) = tier_kit.as_ref()?;
    tier.items.fetch_add(walk_len(cur), Ordering::Relaxed);
    if tier_native(ev, tier, fun, 2) {
        return Some(fun_op.eval(ev, f).and_then(|f_val| {
            ev.with_native_span(span, |ev| {
                let mut args: SmallVec<[Value; 4]> = SmallVec::new();
                args.push(f_val);
                args.push(acc_val.clone());
                args.push(cur.clone());
                crate::seqs::native_reduce_owned(ev, args).map_err(|e| ev.throw(e))
            })
        }));
    }
    None
}

/// A `try_reduce_inline` boxed walk: the body per item with the
/// accumulator threaded through registers (a `reduced` step
/// stops the walk with its value, like the native).
#[allow(clippy::too_many_arguments)]
fn reduce_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    acc_val: Value,
    cur: Value,
    acc_raw: usize,
    acc_bind: &Option<Exec>,
    elem_raw: usize,
    elem_bind: &Option<Exec>,
    body: &[Exec],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        use crate::ns::signal_to_native;
        use crate::seqs::{Walk, walk_seq};
        set_reg(&mut f.regs[acc_raw], acc_val);
        walk_seq(ev, cur, |ev, head| {
            if let Some(bind) = acc_bind {
                bind(ev, f).map_err(signal_to_native)?;
            }
            set_reg(&mut f.regs[elem_raw], head.clone());
            if let Some(bind) = elem_bind {
                bind(ev, f).map_err(signal_to_native)?;
            }
            let mut out = Value::Nil;
            for step in body.iter() {
                out = step(ev, f).map_err(signal_to_native)?;
            }
            if let Some(inner) = crate::core::as_reduced(&out) {
                set_reg(&mut f.regs[acc_raw], inner.clone());
                return Ok(Walk::Stop);
            }
            set_reg(&mut f.regs[acc_raw], out);
            Ok(Walk::Continue)
        })
        .map_err(|e| ev.throw(e))?;
        Ok(std::mem::replace(&mut f.regs[acc_raw], Value::Nil))
    })
}

/// A tuple-accumulator inline reduce (see [`tuple_tails`]): the
/// compiled init (or a literal init's items), coll, fn value (for an
/// eduction, which completes through the native), the accumulator's
/// raw register, unpack step and pattern registers, the item's
/// register and unpack, and the rewritten body.
struct TupleReduce {
    site: crate::vm_ops::Site,
    fallback: Exec,
    frozen: Vec<(usize, usize, usize)>,
    init: Operand,
    items: Option<Vec<Operand>>,
    coll: Operand,
    fun: Operand,
    span: Span,
    acc: (usize, Option<Exec>, Arc<[usize]>),
    elem: (usize, Option<Exec>),
    body: Vec<Exec>,
}

/// A tuple reduce's starting accumulator: a value to unpack, or a
/// literal init's items for the pattern's registers.
enum TupleInit {
    Value(Value),
    Items(SmallVec<[Value; 4]>),
}

impl TupleReduce {
    fn run(&self, ev: &mut Evaluator, f: &mut Frame<'_>) -> Result<Value, Signal> {
        if !self.site.valid(ev) {
            return (self.fallback)(ev, f);
        }
        freeze_regs(f, &self.frozen);
        let init = match &self.items {
            Some(ops) => {
                let mut vals = SmallVec::new();
                for op in ops {
                    vals.push(op.eval(ev, f)?);
                }
                TupleInit::Items(vals)
            }
            None => TupleInit::Value(self.init.eval(ev, f)?),
        };
        let cur = self.coll.eval(ev, f)?;
        if crate::xform::Eduction::parts(&cur).is_some() {
            let acc_val = match init {
                TupleInit::Value(v) => v,
                TupleInit::Items(vals) => Value::Vector(Vector::from_vec(vals.into_vec())),
            };
            return reduce_native(ev, f, self.span, &self.fun, &acc_val, &cur);
        }
        let (acc_raw, acc_bind, regs) = &self.acc;
        let (elem_raw, elem_bind) = &self.elem;
        let acc = (*acc_raw, acc_bind, &regs[..]);
        reduce_walk_tuple(
            ev, f, self.span, init, cur, acc, *elem_raw, elem_bind, &self.body,
        )
    }
}

/// [`reduce_walk`] over a tuple accumulator (see [`tuple_tails`]): a
/// tail that builds the next tuple writes the pattern's registers and
/// signals `recur`, so the next item skips the unpack; any other tail
/// value (a `reduced` one included) takes the general path and unpacks
/// before the next item. A walk ending on a written tuple answers it as
/// the vector the literal would have built.
#[allow(clippy::too_many_arguments)]
fn reduce_walk_tuple(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    init: TupleInit,
    cur: Value,
    (acc_raw, acc_bind, regs): (usize, &Option<Exec>, &[usize]),
    elem_raw: usize,
    elem_bind: &Option<Exec>,
    body: &[Exec],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        use crate::ns::signal_to_native;
        use crate::seqs::{Walk, walk_seq};
        let mut written = tuple_seed(f, init, acc_raw, regs);
        walk_seq(ev, cur, |ev, head| {
            if let (false, Some(bind)) = (written, acc_bind) {
                bind(ev, f).map_err(signal_to_native)?;
            }
            set_reg(&mut f.regs[elem_raw], head.clone());
            if let Some(bind) = elem_bind {
                bind(ev, f).map_err(signal_to_native)?;
            }
            let Some(out) = tuple_body(ev, f, body)? else {
                written = true;
                return Ok(Walk::Continue);
            };
            written = false;
            Ok(tuple_acc(f, acc_raw, out))
        })
        .map_err(|e| ev.throw(e))?;
        if written {
            let items = regs
                .iter()
                .map(|r| std::mem::replace(&mut f.regs[*r], Value::Nil));
            return Ok(Value::Vector(Vector::from_vec(items.collect())));
        }
        Ok(std::mem::replace(&mut f.regs[acc_raw], Value::Nil))
    })
}

/// Seed a tuple reduce (see [`reduce_walk_tuple`]): a value into the
/// accumulator's raw register, or a literal init's items into the
/// pattern's registers (`true`: written).
fn tuple_seed(f: &mut Frame<'_>, init: TupleInit, acc_raw: usize, regs: &[usize]) -> bool {
    match init {
        TupleInit::Value(v) => {
            set_reg(&mut f.regs[acc_raw], v);
            false
        }
        TupleInit::Items(vals) => {
            for (r, v) in regs.iter().zip(vals) {
                set_reg(&mut f.regs[*r], v);
            }
            true
        }
    }
}

/// Run a tuple reduce's body once: `None` when a tail wrote the
/// tuple (its `recur`), else the tail's value.
fn tuple_body(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    body: &[Exec],
) -> Result<Option<Value>, NativeError> {
    let mut out = Value::Nil;
    for step in body {
        match step(ev, f) {
            Ok(v) => out = v,
            Err(Signal::Recur(_)) => return Ok(None),
            Err(e) => return Err(crate::ns::signal_to_native(e)),
        }
    }
    Ok(Some(out))
}

/// A tuple reduce's general tail value into the accumulator's raw
/// register: a `reduced` one stops the walk with its value.
fn tuple_acc(f: &mut Frame<'_>, acc_raw: usize, out: Value) -> crate::seqs::Walk {
    use crate::seqs::Walk;
    let stop = crate::core::as_reduced(&out).cloned();
    let walk = if stop.is_some() {
        Walk::Stop
    } else {
        Walk::Continue
    };
    set_reg(&mut f.regs[acc_raw], stop.unwrap_or(out));
    walk
}

/// A reduce fn body over a `[s1 .. sn]` accumulator (plain symbols, no
/// rest or `:as`) with each tail `n`-item vector literal rewritten as a
/// `recur` into the pattern's registers: the scalar replacement of the
/// tuple (no vector built per item, no unpack of it on the next).
/// `None` when no tail builds such a tuple.
fn tuple_tails(pat: &Pattern, body: &[Expr]) -> Option<(usize, Vec<Expr>)> {
    let Pattern::Vec(v) = pat else {
        return None;
    };
    let plain = v.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_)));
    if !plain || v.rest.is_some() || v.as_sym.is_some() {
        return None;
    }
    let n = v.fixed.len();
    let mut body = body.to_vec();
    let mut hits = 0;
    if let Some(last) = body.last_mut() {
        retail(last, n, &mut hits);
    }
    (hits > 0).then_some((n, body))
}

/// Rewrite `e`'s tail `n`-item vector literals as `recur`s (see
/// [`tuple_tails`]). Inline reduce bodies never recur themselves
/// (`mapv_inlineable_strict`), so every `recur` here is a rewrite.
fn retail(e: &mut Expr, n: usize, hits: &mut usize) {
    debug_assert!(!matches!(e, Expr::Recur(_)), "inline bodies do not recur");
    match e {
        Expr::VecLit(items, None) if items.len() == n => {
            *e = Expr::Recur(std::mem::take(items));
            *hits += 1;
        }
        Expr::If { then, els, .. } => {
            retail(then, n, hits);
            retail(els, n, hits);
        }
        Expr::Do(body) | Expr::Let { body, .. } => {
            if let Some(last) = body.last_mut() {
                retail(last, n, hits);
            }
        }
        Expr::CaseStar { default, cases, .. } => {
            retail(default, n, hits);
            for (_, _, then) in cases.iter_mut() {
                retail(then, n, hits);
            }
        }
        _ => {}
    }
}

/// One `try_doseq_print` part: the row item or a hoisted
/// read.
enum DoseqPart {
    Item,
    Hoist(crate::vm_ops::InPlace),
}

/// A printable doseq (see `try_doseq_print`): `(dorun (map
/// (fn [x] (print arg)) coll))`. Returns the collection, the
/// print call, and the printed arg.
fn doseq_print_shape(call: &DirectCall) -> Option<(&Expr, &DirectCall, &DirectCall, &Expr)> {
    let ([for_form], Some("dorun")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
        return None;
    };
    let Expr::DirectNative(map) = for_form else {
        return None;
    };
    if crate::vm_ops::core_name(map) != Some("map") {
        return None;
    }
    let [pred, coll] = map.args.as_slice() else {
        return None;
    };
    let arity = fn_arity_shape(pred)?;
    let [pat] = arity.fixed.as_slice() else {
        return None;
    };
    if !matches!(pat, Pattern::Symbol(_)) {
        return None;
    }
    let [body] = arity.body.as_slice() else {
        return None;
    };
    // The expansion wraps the body in a `do`.
    let body = match body {
        Expr::Do(inner) => match inner.as_slice() {
            [one] => one,
            _ => return None,
        },
        other => other,
    };
    let Expr::DirectNative(print) = body else {
        return None;
    };
    if crate::vm_ops::core_name(print) != Some("print") {
        return None;
    }
    let [arg] = print.args.as_slice() else {
        return None;
    };
    Some((coll, map, print, arg))
}

/// `try_doseq_print` parts: a bare item or `(str ...)` parts
/// over the item and hoisted reads. Returns the parts and the
/// `str` call, if any.
fn doseq_print_parts<'e>(
    compiler: &mut Compiler,
    arg: &'e Expr,
    base: usize,
) -> Option<(Vec<DoseqPart>, Option<&'e DirectCall>)> {
    let mut parts: Vec<DoseqPart> = Vec::new();
    let mut str_call: Option<&DirectCall> = None;
    if let Expr::DirectNative(scall) = arg {
        if crate::vm_ops::core_name(scall) != Some("str") {
            return None;
        }
        str_call = Some(scall);
        for p in &scall.args {
            if let Expr::Local(i) = p {
                if *i == base {
                    parts.push(DoseqPart::Item);
                    continue;
                }
            }
            parts.push(DoseqPart::Hoist(compiler.in_place(p)?));
        }
    } else if let Expr::Local(i) = arg {
        if *i != base {
            return None;
        }
        parts.push(DoseqPart::Item);
    } else {
        return None;
    }
    Some((parts, str_call))
}

/// `try_doseq_print` hoisted values in part order (items
/// resolve per row).
fn doseq_hov(f: &Frame<'_>, parts: &[DoseqPart]) -> Vec<Option<Value>> {
    let mut hov: Vec<Option<Value>> = Vec::with_capacity(parts.len());
    for p in parts {
        match p {
            DoseqPart::Item => hov.push(None),
            DoseqPart::Hoist(ip) => hov.push(Some(ip.get(f).clone())),
        }
    }
    hov
}

/// Print one `try_doseq_print` row: the parts through the `str`
/// builder (an empty part list still walks, printing nothing).
fn doseq_push_row(
    ev: &mut Evaluator,
    line: &mut String,
    hov: &[Option<Value>],
    head: &Value,
    do_print: bool,
) -> Result<(), Signal> {
    line.clear();
    for pv in hov {
        let v = match pv {
            None => head,
            Some(v) => v,
        };
        crate::core::str_push(line, ev, v).map_err(|e| ev.throw(e))?;
    }
    if do_print {
        crate::io::print_str(ev, line).map_err(|e| ev.throw(e))?;
    }
    Ok(())
}

/// One `try_doseq_print` walk: each row printed (vectors read
/// direct, seqs stepped).
fn doseq_print_walk(
    ev: &mut Evaluator,
    span: Span,
    coll: Value,
    parts: &[DoseqPart],
    hov: &[Option<Value>],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        use crate::seqs::{Walk, walk_seq};
        let mut line = String::new();
        let do_print = !parts.is_empty();
        if let Value::Vector(v) = &coll {
            let len = v.len();
            let mut i = 0;
            while i < len {
                let step = v.read_at(i, |entry| {
                    Some(doseq_push_row(ev, &mut line, hov, entry, do_print))
                });
                // `i < len`, so the read always lands.
                step.unwrap_or(Ok(()))?;
                i += 1;
            }
        } else {
            use crate::ns::signal_to_native;
            walk_seq(ev, coll, |ev, head| {
                doseq_push_row(ev, &mut line, hov, head, do_print).map_err(signal_to_native)?;
                Ok(Walk::Continue)
            })
            .map_err(|e| ev.throw(e))?;
        }
        Ok(Value::Nil)
    })
}

/// A walk's estimated item count (O(1), never forcing): counted
/// colls report their size, anything else counts one walk.
fn walk_len(coll: &Value) -> u64 {
    match coll {
        Value::Vector(v) => v.len() as u64,
        Value::Map(m) => m.len_opt().unwrap_or(1) as u64,
        Value::Str(s) => s.len() as u64,
        _ => crate::seqs::long_range(coll).map_or(1, |(_, _, n)| n.max(0) as u64),
    }
}

/// Whether the site runs natively: [`HOT`] items already walked
/// inline (the native's own hot threshold, in items) and the fn's
/// scalar program primed. Priming compiles the native path's own
/// program (cached in the arity), so tiering up skips its warmup;
/// cold sites never prime.
fn tier_native(ev: &Evaluator, tier: &InlineTier, fun: &CompiledFun, argc: usize) -> bool {
    if tier.items.load(Ordering::Relaxed) < u64::from(HOT) {
        return false;
    }
    let mut ready = tier.ready.load(Ordering::Relaxed);
    if ready == 0 {
        let primed = fun
            .arities
            .first()
            .and_then(|a| a.scalar.as_ref())
            .and_then(|s| s.program(ev, fun, argc))
            .is_some();
        ready = if primed { 1 } else { 2 };
        tier.ready.store(ready, Ordering::Relaxed);
    }
    ready == 1
}

/// A countable filter (see `try_count_filter`): `(count (filter
/// pred coll))` over a one-arg anonymous fn with an inlineable
/// body. Returns the filter call, the element pattern, the
/// collection, and the predicate body.
fn count_filter_shape(call: &DirectCall) -> Option<(&DirectCall, &Pattern, &Expr, &[Expr])> {
    let ([filtered], Some("count")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
        return None;
    };
    let filter = core_call(filtered, "filter", 2)?;
    // Two args: `core_call` pinned the arity.
    let (pred, coll) = (&filter.args[0], &filter.args[1]);
    let arity = fn_arity_shape(pred)?;
    let [elem_pat] = arity.fixed.as_slice() else {
        return None;
    };
    let (inlineable, _) = mapv_inlineable_strict(&arity.body);
    if !inlineable {
        return None;
    }
    Some((filter, elem_pat, coll, &arity.body))
}

/// Count `coll`'s items whose inlined `body` is truthy (see
/// `try_count_filter`): maps walk entries direct, like the native;
/// everything else walks its seq.
fn count_filter_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    cur: Value,
    raw: usize,
    bind: Option<&Exec>,
    body: &[Exec],
) -> Result<usize, crate::error::NativeError> {
    use crate::ns::signal_to_native;
    use crate::seqs::{Walk, walk_seq};
    let mut run_body =
        |ev: &mut Evaluator, item: Value| -> Result<bool, crate::error::NativeError> {
            set_reg(&mut f.regs[raw], item);
            if let Some(bind) = bind {
                bind(ev, f).map_err(signal_to_native)?;
            }
            let mut out = Value::Nil;
            for step in body.iter() {
                out = step(ev, f).map_err(signal_to_native)?;
            }
            Ok(out.is_truthy())
        };
    if let Value::Map(m) = &cur {
        let mut n: usize = 0;
        for (key, value) in m.iter() {
            let entry = clj_value::map_entry(key.clone(), value.clone());
            if run_body(ev, entry)? {
                n += 1;
            }
        }
        return Ok(n);
    }
    let mut n: usize = 0;
    walk_seq(ev, cur, |ev, head| {
        if run_body(ev, head.clone())? {
            n += 1;
        }
        Ok(Walk::Continue)
    })?;
    Ok(n)
}

/// A count-eq's compared sides: one element-param read and one
/// hoistable form, in `(x, e)` order.
fn count_eq_sides<'e>(
    a: &'e Expr,
    b: &'e Expr,
    base: usize,
    total: usize,
) -> Option<(&'e Expr, &'e Expr)> {
    let in_range = |e: &Expr| matches!(e, Expr::Local(i) if *i >= base && *i < base + total);
    if in_range(a) && count_eq_hoistable(b, base, total) {
        Some((a, b))
    } else if in_range(b) && count_eq_hoistable(a, base, total) {
        Some((b, a))
    } else {
        None
    }
}

/// Whether `e` may hoist out of a count-eq body: locals outside
/// the element params, literals, and side-effect-free calls over
/// those (arithmetic, casts, bit ops, comparisons, predicates — no
/// invokes, loops, IO, or seq-forcing). Anything else evaluates per
/// item on the inline road instead.
fn count_eq_hoistable(e: &Expr, base: usize, total: usize) -> bool {
    match e {
        Expr::Local(i) => *i < base || *i >= base + total,
        Expr::Literal(_) => true,
        Expr::DirectNative(call) => {
            let Some(name) = crate::vm_ops::core_name(call) else {
                return false;
            };
            if !matches!(
                name,
                "char"
                    | "int"
                    | "long"
                    | "double"
                    | "float"
                    | "short"
                    | "byte"
                    | "boolean"
                    | "+"
                    | "-"
                    | "*"
                    | "/"
                    | "quot"
                    | "rem"
                    | "mod"
                    | "inc"
                    | "dec"
                    | "min"
                    | "max"
                    | "="
                    | "not="
                    | "<"
                    | ">"
                    | "<="
                    | ">="
                    | "zero?"
                    | "pos?"
                    | "neg?"
                    | "even?"
                    | "odd?"
                    | "nil?"
                    | "some?"
                    | "true?"
                    | "false?"
                    | "string?"
                    | "keyword?"
                    | "symbol?"
                    | "char?"
                    | "int?"
                    | "number?"
                    | "bit-and"
                    | "bit-or"
                    | "bit-xor"
                    | "bit-not"
                    | "bit-shift-left"
                    | "bit-shift-right"
                    | "unsigned-bit-shift-right"
                    | "bit-clear"
                    | "bit-set"
                    | "bit-flip"
                    | "bit-test"
            ) {
                return false;
            }
            call.args.iter().all(|a| count_eq_hoistable(a, base, total))
        }
        _ => false,
    }
}

/// A count-eq `E`'s resolution: unevaluated, a char, or not.
#[derive(Clone, Copy)]
enum EqResolve {
    Pending,
    Char(char),
    Other,
}

/// One `count_eq_walk` item: bind it, resolve `E` on the first
/// one, and count direct char hits. `false` (a non-char `E`)
/// stops the walk for the count-filter road.
#[allow(clippy::too_many_arguments)]
fn count_eq_item(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    item: Value,
    raw: usize,
    bind: Option<&Exec>,
    x: &crate::vm_ops::InPlace,
    e_op: &Operand,
    resolve: &mut EqResolve,
    n: &mut usize,
) -> Result<bool, crate::error::NativeError> {
    use crate::ns::signal_to_native;
    set_reg(&mut f.regs[raw], item);
    if let Some(bind) = bind {
        bind(ev, f).map_err(signal_to_native)?;
    }
    if matches!(*resolve, EqResolve::Pending) {
        match e_op.eval(ev, f).map_err(signal_to_native)? {
            Value::Char(ch) => *resolve = EqResolve::Char(ch),
            _ => {
                *resolve = EqResolve::Other;
                return Ok(false);
            }
        }
    }
    // `E` resolved to a char above (anything else returned).
    let hit = matches!((*resolve, x.get(f)), (EqResolve::Char(ch), Value::Char(c)) if *c == ch);
    *n += usize::from(hit);
    Ok(true)
}

/// Count `coll`'s items equal to the hoisted `E` (see `try_count_eq`):
/// `E` evaluates lazily on the first item (an empty coll never
/// evaluates it), a char `E` counts by direct comparison, and
/// anything else runs the count-filter road over the same value.
#[allow(clippy::too_many_arguments)]
fn count_eq_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    cur: Value,
    raw: usize,
    bind: Option<&Exec>,
    x: &crate::vm_ops::InPlace,
    e_op: &Operand,
    body: &[Exec],
) -> Result<usize, crate::error::NativeError> {
    use crate::seqs::{Walk, walk_seq};
    let backup = cur.clone();
    let mut resolve = EqResolve::Pending;
    let mut n: usize = 0;
    if let Value::Map(m) = &cur {
        for (key, value) in m.iter() {
            let entry = clj_value::map_entry(key.clone(), value.clone());
            if !count_eq_item(ev, f, entry, raw, bind, x, e_op, &mut resolve, &mut n)? {
                break;
            }
        }
    } else {
        walk_seq(ev, cur, |ev, head| {
            if count_eq_item(
                ev,
                f,
                head.clone(),
                raw,
                bind,
                x,
                e_op,
                &mut resolve,
                &mut n,
            )? {
                Ok(Walk::Continue)
            } else {
                Ok(Walk::Stop)
            }
        })?;
    }
    match resolve {
        EqResolve::Other => count_filter_walk(ev, f, backup, raw, bind, body),
        _ => Ok(n),
    }
}

/// Compile one analyzed top-level form.
pub(crate) fn compile_top(expr: &Expr) -> TopCode {
    let mut c = Compiler {
        scopes: vec![Scope::new(0, Vec::new())],
        in_inline_body: false,
    };
    c.scopes[0].last = crate::vm_live::last_uses(std::slice::from_ref(expr), 0, 0);
    let exec = c.compile(expr);
    TopCode {
        nregs: c.scopes[0].nregs,
        exec,
    }
}

/// Run a compiled top-level form (no captured values, no group).
pub(crate) fn run_top(eval: &mut Evaluator, code: &TopCode) -> Result<Value, Signal> {
    let mut regs: SmallVec<[Value; 8]> = SmallVec::new();
    regs.resize(code.nregs, Value::Nil);
    let mut frame = Frame {
        regs: &mut regs,
        up: &[],
        rec: &[],
    };
    (code.exec)(eval, &mut frame)
}

/// The arity a call with `argc` args runs (an exact fixed arity
/// first, else the variadic one), like the tree evaluator.
fn select(code: &VmCode, argc: usize) -> Option<&CompiledArity> {
    let mut variadic: Option<&CompiledArity> = None;
    for arity in &code.fun.arities {
        if !arity.variadic && arity.fixed == argc {
            return Some(arity);
        }
        if arity.variadic {
            variadic = Some(arity);
        }
    }
    variadic.filter(|a| argc >= a.fixed)
}

fn arity_error(eval: &mut Evaluator, closure: &Closure, argc: usize) -> Signal {
    eval.throw(crate::error::NativeError::arity(&closure.display, argc))
}

/// Apply a VM closure to borrowed args (natives calling back).
pub(crate) fn apply(
    eval: &mut Evaluator,
    closure: &Closure,
    code: &VmCode,
    args: &[Value],
) -> Result<Value, Signal> {
    let Some(arity) = select(code, args.len()) else {
        return Err(arity_error(eval, closure, args.len()));
    };
    let mut regs: SmallVec<[Value; 8]> = SmallVec::new();
    regs.extend(args[..arity.fixed].iter().cloned());
    if arity.variadic {
        regs.push(crate::eval::rest_list(&args[arity.fixed..]));
    }
    run_arity(eval, code, arity, &mut regs)
}

/// Apply a VM closure to owned args, moving them into registers
/// (the VM's own calls; depth-guarded like `apply_closure`).
pub(crate) fn apply_moved(
    eval: &mut Evaluator,
    closure: &Closure,
    code: &VmCode,
    args: &mut SmallVec<[Value; 4]>,
) -> Result<Value, Signal> {
    let Some(arity) = select(code, args.len()) else {
        return Err(arity_error(eval, closure, args.len()));
    };
    let mut regs: SmallVec<[Value; 8]> = SmallVec::new();
    reserve_regs(&mut regs, arity.nregs);
    if arity.variadic {
        let rest: Vec<Value> = args.drain(arity.fixed..).collect();
        move_into(&mut regs, args);
        regs.push(if rest.is_empty() {
            Value::Nil
        } else {
            Value::List(clj_value::List::from_vec(rest))
        });
    } else {
        move_into(&mut regs, args);
    }
    eval.guarded_call(|ev| run_arity(ev, code, arity, &mut regs))
}

/// Make room for `nregs` in a fresh register file. Callers build
/// the file in place (`SmallVec::new()` then this): returning one
/// from a helper — or `with_capacity` — moves the inline buffer by
/// value, a 528-byte copy per call.
#[inline(always)]
fn reserve_regs(regs: &mut SmallVec<[Value; 8]>, nregs: usize) {
    if nregs > regs.inline_size() {
        regs.reserve_exact(nregs);
    }
}

/// Move every arg into the next register (the buffer keeps `nil`s).
#[inline(always)]
fn move_into(regs: &mut SmallVec<[Value; 8]>, args: &mut SmallVec<[Value; 4]>) {
    for v in args.iter_mut() {
        regs.push(std::mem::replace(v, Value::Nil));
    }
}

/// Call a fixed arity over borrowed args (natives calling back:
/// each arg clones straight into its register).
pub(crate) fn call_borrowed(
    ev: &mut Evaluator,
    code: &VmCode,
    arity: &CompiledArity,
    args: &[Value],
) -> Result<Value, Signal> {
    let mut regs: SmallVec<[Value; 8]> = SmallVec::new();
    reserve_regs(&mut regs, arity.nregs);
    for a in args {
        regs.push(clone_value(a));
    }
    ev.guarded_call(|ev| run_arity(ev, code, arity, &mut regs))
}

/// A callee resolved once, for natives that call the same fn per
/// item (`reduce`, `mapv`, …): a VM closure's fixed arity takes its
/// args straight into registers; a native runs its entry directly
/// (an `Int` pair through a tagged arith native computes inline).
pub(crate) enum Prepared<'c> {
    Vm {
        code: &'c VmCode,
        arity: &'c CompiledArity,
    },
    Native(&'c crate::ext::NativeFn),
}

pub(crate) fn vm_call1(
    ev: &mut Evaluator,
    code: &VmCode,
    arity: &CompiledArity,
    a: Value,
) -> Result<Value, Signal> {
    let mut regs: SmallVec<[Value; 8]> = SmallVec::new();
    reserve_regs(&mut regs, arity.nregs);
    regs.push(a);
    ev.guarded_call(|ev| run_arity(ev, code, arity, &mut regs))
}

pub(crate) fn vm_call2(
    ev: &mut Evaluator,
    code: &VmCode,
    arity: &CompiledArity,
    a: Value,
    b: Value,
) -> Result<Value, Signal> {
    let mut regs: SmallVec<[Value; 8]> = SmallVec::new();
    reserve_regs(&mut regs, arity.nregs);
    regs.push(a);
    regs.push(b);
    ev.guarded_call(|ev| run_arity(ev, code, arity, &mut regs))
}

pub(crate) fn reduce_range(
    eval: &mut Evaluator,
    f: &Value,
    acc: &Value,
    start: i64,
    step: i64,
    n: usize,
) -> Option<Value> {
    let (code, arity) = fixed_target(f, 2)?;
    let plan = arity.scalar.as_ref()?;
    let program = plan.program(eval, &code.fun, arity.fixed)?;
    let mut locals = [Value::Nil, Value::Nil];
    let frame = Frame {
        regs: &mut locals,
        up: &code.captured,
        rec: code.recursive_bindings(),
    };
    crate::vm_scalar::run_reduce(eval, &frame, program, acc, start, step, n)
}

pub(crate) fn reduce_reversed_doubles(
    eval: &mut Evaluator,
    f: &Value,
    acc: &Value,
    items: &[f64],
) -> Option<Value> {
    let (code, arity) = fixed_target(f, 2)?;
    let program = arity
        .scalar
        .as_ref()?
        .hot_program(eval, &code.fun, arity.fixed)?;
    let mut locals = [Value::Nil, Value::Nil];
    let frame = Frame {
        regs: &mut locals,
        up: &code.captured,
        rec: code.recursive_bindings(),
    };
    crate::vm_scalar::run_reverse_fold(eval, &frame, program, acc, items)
}

impl<'c> Prepared<'c> {
    /// `callee` prepared for `argc` args: a VM closure without
    /// conveyed bindings with a fixed arity for the count, or a
    /// native (`None`: call generally).
    pub(crate) fn of(callee: &'c Value, argc: usize) -> Option<Self> {
        if let Some((code, arity)) = fixed_target(callee, argc) {
            return Some(Prepared::Vm { code, arity });
        }
        crate::ext::as_native(callee).map(Prepared::Native)
    }

    /// Call with one arg.
    pub(crate) fn call1(&self, ev: &mut Evaluator, a: Value) -> Result<Value, Signal> {
        match self {
            Prepared::Vm { code, arity } => {
                let Some(hooks) = ev.lazy_hooks else {
                    return Err(ev.throw(NativeError::new(
                        ThrowClass::UnsupportedOperationException,
                        "VM closure invocation requires full boot".to_owned(),
                    )));
                };
                (hooks.vm_call1)(ev, code, arity, a)
            }
            Prepared::Native(n) => {
                // A genuine `inc`/`dec` on a long or double runs inline (#271);
                // overflow and every other operand take the native.
                if let Some(v) = fast_arith1(n.fast, &a) {
                    return Ok(v);
                }
                let direct = n.compiled.as_ref().filter(|c| c.fixed == 1);
                if let (Some(c), Some(call)) = (direct, crate::ext::in_place_call()) {
                    return call(ev, c.code, &c.captured, &mut [a]).map_err(|e| ev.throw(e));
                }
                call_native(ev, n, smallvec::smallvec![a])
            }
        }
    }

    /// Call with two args.
    pub(crate) fn call2(&self, ev: &mut Evaluator, a: Value, b: Value) -> Result<Value, Signal> {
        match self {
            Prepared::Vm { code, arity } => {
                let Some(hooks) = ev.lazy_hooks else {
                    return Err(ev.throw(NativeError::new(
                        ThrowClass::UnsupportedOperationException,
                        "VM closure invocation requires full boot".to_owned(),
                    )));
                };
                (hooks.vm_call2)(ev, code, arity, a, b)
            }
            Prepared::Native(n) => {
                if let Some(v) = fast_arith2(n.fast, &a, &b) {
                    return Ok(v);
                }
                let direct = n.compiled.as_ref().filter(|c| c.fixed == 2);
                if let (Some(c), Some(call)) = (direct, crate::ext::in_place_call()) {
                    return call(ev, c.code, &c.captured, &mut [a, b]).map_err(|e| ev.throw(e));
                }
                call_native(ev, n, smallvec::smallvec![a, b])
            }
        }
    }
}

fn fast_arith1(op: FastArith, a: &Value) -> Option<Value> {
    match (op, a) {
        (FastArith::Inc, Value::Int(x)) => x.checked_add(1).map(Value::Int),
        (FastArith::Dec, Value::Int(x)) => x.checked_sub(1).map(Value::Int),
        (FastArith::Inc, Value::Double(x)) => Some(Value::Double(x + 1.0)),
        (FastArith::Dec, Value::Double(x)) => Some(Value::Double(x - 1.0)),
        _ => None,
    }
}

/// Apply one fused `(update coll k f x)` (see
/// `try_update_arith`): the old value through a native arithmetic
/// `f` inline, else the native's own tail (general call plus
/// assoc) on the evaluated values.
fn update_arith_apply(
    ev: &mut Evaluator,
    mut m: Value,
    k: &Value,
    fv: &Value,
    x: Value,
) -> Result<Value, Signal> {
    let old = crate::coll::take_lookup(ev, &mut m, k).map_err(|e| ev.throw(e))?;
    let fast = match (&old, crate::ext::as_native(fv)) {
        (Some(o), Some(n)) => fast_arith2(n.fast, o, &x),
        _ => None,
    };
    let new = match fast {
        Some(v) => v,
        None => {
            let mut cargs: SmallVec<[Value; 4]> = SmallVec::new();
            cargs.push(old.unwrap_or(Value::Nil));
            cargs.push(x);
            ev.call_owned(fv, cargs)?
        }
    };
    crate::coll::assoc3(ev, m, k, new).map_err(|e| ev.throw(e))
}

/// A fused `update-in`'s operands (see `try_update_in_arith`).
struct UpdateInOps {
    coll: Operand,
    keys: Vec<Operand>,
    f: Operand,
    x: Option<Operand>,
}

impl UpdateInOps {
    /// The call's values in its own order: a computed collection
    /// first, a local one last (it may move out; see `upd_native`).
    #[allow(clippy::type_complexity)]
    fn eval(
        &self,
        ev: &mut Evaluator,
        f: &mut Frame<'_>,
    ) -> Result<(Value, SmallVec<[Value; 4]>, Value, Option<Value>), Signal> {
        let computed_first = matches!(self.coll, Operand::Exec(_));
        let mut m = if computed_first {
            self.coll.eval(ev, f)?
        } else {
            Value::Nil
        };
        let mut ks = SmallVec::new();
        for k in &self.keys {
            ks.push(k.eval(ev, f)?);
        }
        let fv = self.f.eval(ev, f)?;
        let x = self.x.as_ref().map(|x| x.eval(ev, f)).transpose()?;
        if !computed_first {
            m = self.coll.eval(ev, f)?;
        }
        Ok((m, ks, fv, x))
    }
}

/// Apply one fused `(update-in coll [k ...] f [x])` (see
/// `try_update_in_arith`): like the native's recursion, each level's
/// child comes out of its owned parent and goes back by `assoc`; the
/// leaf's old value goes through a native arithmetic `f` inline, else
/// the general call.
fn update_in_arith_apply(
    ev: &mut Evaluator,
    mut m: Value,
    ks: &[Value],
    fv: &Value,
    x: Option<Value>,
) -> Result<Value, Signal> {
    let (k, rest) = ks.split_first().expect("a non-empty literal path");
    let old = crate::coll::take_lookup(ev, &mut m, k).map_err(|e| ev.throw(e))?;
    let new = if rest.is_empty() {
        let fast = match (&old, crate::ext::as_native(fv), &x) {
            (Some(o), Some(n), Some(x)) => fast_arith2(n.fast, o, x),
            (Some(o), Some(n), None) => fast_arith1(n.fast, o),
            _ => None,
        };
        match fast {
            Some(v) => v,
            None => {
                let mut cargs: SmallVec<[Value; 4]> = SmallVec::new();
                cargs.push(old.unwrap_or(Value::Nil));
                cargs.extend(x);
                ev.call_owned(fv, cargs)?
            }
        }
    } else {
        update_in_arith_apply(ev, old.unwrap_or(Value::Nil), rest, fv, x)?
    };
    crate::coll::assoc3(ev, m, k, new).map_err(|e| ev.throw(e))
}

fn fast_arith2(op: FastArith, a: &Value, b: &Value) -> Option<Value> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Evaluator::fast_int2(op, *x, *y),
        (Value::Double(x), Value::Double(y)) => Evaluator::fast_double2(op, *x, *y),
        (Value::Double(x), Value::Int(y))
            if matches!(
                op,
                FastArith::Add | FastArith::Sub | FastArith::Mul | FastArith::Div
            ) =>
        {
            Evaluator::fast_double2(op, *x, *y as f64)
        }
        (Value::Int(x), Value::Double(y))
            if matches!(
                op,
                FastArith::Add | FastArith::Sub | FastArith::Mul | FastArith::Div
            ) =>
        {
            Evaluator::fast_double2(op, *x as f64, *y)
        }
        _ => None,
    }
}

/// A native over owned args: the owned entry takes the buffer, the
/// borrow entry borrows it (like `invoke_args`; the native call
/// span is the caller's already).
fn call_native(
    ev: &mut Evaluator,
    n: &crate::ext::NativeFn,
    args: SmallVec<[Value; 4]>,
) -> Result<Value, Signal> {
    n.call_owned(ev, args).map_err(|e| ev.throw(e))
}

/// Run an arity over its loaded params (`regs` grows to the
/// arity's register count), looping on `recur`.
fn run_arity(
    eval: &mut Evaluator,
    code: &VmCode,
    arity: &CompiledArity,
    regs: &mut SmallVec<[Value; 8]>,
) -> Result<Value, Signal> {
    if let Some(result) = scalar_call(eval, code, arity, regs) {
        return Ok(result);
    }
    // A push loop, not `resize` (an out-of-line call per run).
    while regs.len() < arity.nregs {
        regs.push(Value::Nil);
    }
    let mut frame = Frame {
        regs,
        up: &code.captured,
        rec: code.recursive_bindings(),
    };
    let params = arity.fixed + usize::from(arity.variadic);
    loop {
        if let Some(bind) = &arity.bind {
            bind(eval, &mut frame)?;
        }
        match (arity.body)(eval, &mut frame) {
            // The VM's own `recur` wrote the params already (empty
            // values); a tree-evaluated one carries them.
            Err(Signal::Recur(values)) if values.is_empty() => {}
            Err(Signal::Recur(values)) => {
                (0..params).zip(values).for_each(|(r, v)| frame.regs[r] = v);
            }
            other => return other,
        }
    }
}

/// A VM closure's fixed arity for `argc` args (the one [`select`]
/// picks first), when the callee is a VM closure without conveyed
/// bindings.
#[inline]
pub(crate) fn fixed_target(callee: &Value, argc: usize) -> Option<(&VmCode, &CompiledArity)> {
    let closure = crate::ext::as_closure(callee)?;
    let code = closure.vm.as_ref().filter(|_| closure.conveyed.is_none())?;
    let arity = code
        .fun
        .arities
        .iter()
        .find(|a| !a.variadic && a.fixed == argc)?;
    Some((code, arity))
}

/// A destructuring pattern the VM binds inline on its common value
/// shape (#226: the general binder cost ~3K instructions a bind),
/// leaving every other shape to the general binder.
enum Unpack {
    /// Lookups (`{a :a}`, `:keys`/`:strs`/`:syms`, then `:as`) on an
    /// unsorted map: the `get` of each scalar key, in bind order.
    Map { keys: Vec<Value>, whole: bool },
    /// Positions (`[a b]`, then `:as`) on a vector or a map entry:
    /// `nth` with a `nil` default.
    Vec { n: usize, whole: bool },
}

/// The inline binding for `pat`, when it has one: only symbol locals,
/// no `:or`/required keys/1.13 outlets/`&`, scalar lookup keys.
fn inline_unpack(pat: &Pattern) -> Option<Unpack> {
    match pat {
        Pattern::Map(m) => inline_map(m).map(|keys| Unpack::Map {
            keys,
            whole: m.as_sym.is_some(),
        }),
        Pattern::Vec(v)
            if v.rest.is_none() && v.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_))) =>
        {
            Some(Unpack::Vec {
                n: v.fixed.len(),
                whole: v.as_sym.is_some(),
            })
        }
        _ => None,
    }
}

/// A plain map pattern's lookup keys in bind order (`None` for
/// anything the inline binding does not cover).
fn inline_map(m: &crate::expr::MapPattern) -> Option<Vec<Value>> {
    let outlets = [&m.select, &m.all, &m.excess, &m.missing];
    if !m.or.is_empty() || !m.extra_keys.is_empty() || outlets.iter().any(|o| o.is_some()) {
        return None;
    }
    let entries = m
        .entries
        .iter()
        .map(|(local, key, _, req)| (matches!(local, Pattern::Symbol(_)) && !req).then_some(key));
    let keys = m.keys.iter().map(|k| (!k.required).then_some(&k.key));
    let keys: Option<Vec<Value>> = entries.chain(keys).map(|k| k.cloned()).collect();
    keys.filter(|ks| ks.iter().all(crate::vm_intrinsics::is_scalar_key))
}

/// Bind `v` through `u` into `regs` (`false`, binding nothing, when
/// `v`'s shape needs the general binder).
fn unpack_inline(u: &Unpack, v: &Value, regs: &[usize], f: &mut Frame<'_>) -> bool {
    let n = match (u, v) {
        (Unpack::Map { keys, .. }, Value::Map(m)) if !m.is_sorted() => {
            for (r, k) in regs.iter().zip(keys) {
                f.regs[*r] = m.get(k).cloned().unwrap_or(Value::Nil);
            }
            keys.len()
        }
        (Unpack::Vec { n, .. }, Value::Vector(x)) => {
            for (i, r) in regs.iter().take(*n).enumerate() {
                f.regs[*r] = x.get(i).unwrap_or(Value::Nil);
            }
            *n
        }
        (Unpack::Vec { n, .. }, Value::MapEntry { key, val, .. }) => {
            let items = [&**key, &**val];
            for (i, r) in regs.iter().take(*n).enumerate() {
                f.regs[*r] = items.get(i).map_or(Value::Nil, |x| (*x).clone());
            }
            *n
        }
        _ => return false,
    };
    if let (Unpack::Map { whole: true, .. } | Unpack::Vec { whole: true, .. }, Some(r)) =
        (u, regs.get(n))
    {
        f.regs[*r] = v.clone();
    }
    true
}

/// Call a fixed arity: each arg evaluates straight into the
/// callee's next register (depth-guarded like `apply_moved`).
fn call_fixed(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &VmCode,
    arity: &CompiledArity,
    args: &[Operand],
) -> Result<Value, Signal> {
    let mut regs: SmallVec<[Value; 8]> = SmallVec::new();
    reserve_regs(&mut regs, arity.nregs);
    for a in args {
        regs.push(a.eval(ev, f)?);
    }
    ev.guarded_call(|ev| run_arity(ev, code, arity, &mut regs))
}

/// Invoke an evaluated callee with owned args: VM closures (without
/// conveyed bindings) take them by move, everything else goes the
/// general road.
fn call_value(
    ev: &mut Evaluator,
    callee: &Value,
    args: &mut SmallVec<[Value; 4]>,
    span: Span,
) -> Result<Value, Signal> {
    if let Some(closure) = crate::ext::as_closure(callee) {
        if let (Some(code), None) = (&closure.vm, &closure.conveyed) {
            return apply_moved(ev, closure, code, args);
        }
    }
    if let Some(v) = invoke_lookup(callee, args) {
        return Ok(v);
    }
    ev.invoke_args(callee, std::mem::take(args), span)
}

/// `(m k)`, `(m k nf)`, `(:k m)`, `(:k m nf)`, `(v i)`, `(s k)`, and
/// `(s k nf)` inline (`None` leaves whatever the inline lookup does
/// not cover — other shapes, arities and their errors — to the
/// general invoke).
pub(crate) fn invoke_lookup(callee: &Value, args: &[Value]) -> Option<Value> {
    use crate::vm_intrinsics::get_of;
    match (callee, args) {
        (Value::Map(_) | Value::Set(_), [k]) => get_of(callee, k, None),
        (Value::Map(_) | Value::Set(_), [k, nf]) => get_of(callee, k, Some(nf)),
        (Value::Keyword(_), [m]) => get_of(m, callee, None),
        (Value::Keyword(_), [m, nf]) => get_of(m, callee, Some(nf)),
        (Value::Vector(v), [Value::Int(n)]) => usize::try_from(*n).ok().and_then(|i| v.get(i)),
        _ => None,
    }
}

/// A fresh VM closure value over `fun`.
fn make_closure(
    eval: &mut Evaluator,
    fun: &Arc<CompiledFun>,
    captured: Arc<[Value]>,
    rec: Option<Arc<OnceLock<Box<[Value]>>>>,
) -> Value {
    closure_value(eval.next_id(), fun, captured, rec)
}

/// A VM closure value with identity `id` (`lazy-seq` bodies take 0:
/// they never reach user code, so they skip the shared counter).
fn closure_value(
    id: u64,
    fun: &Arc<CompiledFun>,
    captured: Arc<[Value]>,
    rec: Option<Arc<OnceLock<Box<[Value]>>>>,
) -> Value {
    Value::Extension(Arc::new(Closure {
        id,
        display: Arc::clone(&fun.display),
        arities: Arc::clone(&fun.source),
        env: Env::new(),
        meta: None,
        conveyed: None,
        vm: Some(VmCode {
            fun: Arc::clone(fun),
            captured,
            rec,
        }),
    }))
}

/// The capture list's current values.
fn capture(frame: &Frame<'_>, locs: &[(usize, Loc)]) -> Arc<[Value]> {
    locs.iter()
        .map(|(_, loc)| frame.get(*loc).clone())
        .collect()
}

/// One fn's compile scope. Lexical indexes below `base` are outer
/// locals (the `letfn` group's names, else captures); `locals` maps
/// the rest (minus `base`) to registers.
struct Scope {
    base: usize,
    locals: Vec<usize>,
    next: usize,
    nregs: usize,
    captures: Vec<(usize, Loc)>,
    rec: Vec<usize>,
    /// The innermost `loop`/arity's raw registers (`recur` targets).
    recur: Arc<[usize]>,
    /// The body's last-use reads (see `vm_live`): those move their
    /// register's value out instead of cloning it.
    last: crate::vm_live::LastUses,
    /// Registers an inlined body shares with its caller's locals
    /// (see [`Compiler::compile_inline`]): never moved out.
    shared: Vec<usize>,
}

impl Scope {
    fn new(base: usize, rec: Vec<usize>) -> Self {
        Self {
            base,
            locals: Vec::new(),
            next: 0,
            nregs: 0,
            captures: Vec::new(),
            rec,
            recur: Arc::from([]),
            last: crate::vm_live::LastUses::default(),
            shared: Vec::new(),
        }
    }
}

/// How an inlined call passes one arg (see [`Compiler::compile_inline`]).
enum Param {
    /// The body reads the caller's register in place.
    Share(usize),
    /// Evaluated into the param's own register.
    Bind,
    /// Unread by the body, and free of effects: not evaluated.
    Skip,
}

/// A scope position to restore after a binding form.
#[derive(Clone, Copy)]
struct Mark {
    locals: usize,
    next: usize,
}

struct Compiler {
    scopes: Vec<Scope>,
    /// Inside an inlined loop body (nested closures must clone
    /// captures: moves would drain frozen regs for later items).
    in_inline_body: bool,
}

/// A `loop`'s scalar program (see [`crate::vm_scalar`]), compiled
/// only once the loop is hot: [`HOT`] boxed `recur`s over its
/// entries, or as many entries as the tier's trip rule judges (whose
/// boxed history may turn the program down uncompiled), or its first
/// entry under `Evaluator::set_eager_tier`. Most loops never get
/// there (load-time and short ones) and skip the compile. Until then
/// this keeps what the compile reads from the loop's scope.
struct LazyScalar {
    body: Arc<[Expr]>,
    /// The scope's first own lexical index; the registers of its
    /// locals visible in the body (the loop's own last); its `letfn`
    /// names; the lexical indexes of its captures as of the body.
    scope_base: usize,
    regs: Box<[usize]>,
    rec: Box<[usize]>,
    captures: Box<[usize]>,
    /// The boxed history while the program is not compiled: entries
    /// run whole, and their iterations (`recur`s; the one that would
    /// reach [`HOT`] compiles instead).
    entries: AtomicU32,
    heat: AtomicU32,
    prog: OnceLock<Option<Box<crate::vm_scalar::ScalarLoop>>>,
}

/// Boxed `recur`s a loop runs, over all its entries, before its
/// scalar program compiles (the rest of that entry runs on it).
const HOT: u32 = 64;

impl LazyScalar {
    /// An outer local's place as of the body (`None`: one the body
    /// never read, which the compile cannot ask for).
    fn loc(&self, idx: usize) -> Option<Loc> {
        scalar_loc(self.scope_base, &self.regs, &self.rec, &self.captures, idx)
    }

    /// The program, compiled on the first ask.
    fn program(&self, ev: &Evaluator, targets: &[usize]) -> Option<&crate::vm_scalar::ScalarLoop> {
        let compile = || {
            let mut host = LateHost {
                scope_base: self.scope_base,
                locate: |idx| self.loc(idx),
                roots: &ev.registry,
                lost: false,
            };
            let base = self.scope_base + self.regs.len();
            let entries = self.entries.load(Ordering::Relaxed);
            let trips = entries.saturating_add(self.heat.load(Ordering::Relaxed));
            let history = (entries, trips);
            let prog = crate::vm_scalar::compile(&mut host, &self.body, targets, base, history);
            debug_assert!(
                !host.lost,
                "a loop body read a local its scope never placed"
            );
            prog.filter(|_| !host.lost).map(Box::new)
        };
        self.prog.get_or_init(compile).as_deref()
    }
}

fn scalar_loc(
    base: usize,
    regs: &[usize],
    rec: &[usize],
    captures: &[usize],
    idx: usize,
) -> Option<Loc> {
    match idx.checked_sub(base) {
        Some(i) => regs.get(i).map(|r| Loc::Reg(*r)),
        None => rec
            .iter()
            .position(|i| *i == idx)
            .map(Loc::Rec)
            .or_else(|| captures.iter().position(|i| *i == idx).map(Loc::Up)),
    }
}

fn scalar_call(
    eval: &mut Evaluator,
    code: &VmCode,
    arity: &CompiledArity,
    regs: &mut [Value],
) -> Option<Value> {
    let program = arity
        .scalar
        .as_ref()?
        .hot_program(eval, &code.fun, arity.fixed)?;
    let frame = Frame {
        regs,
        up: &code.captured,
        rec: code.recursive_bindings(),
    };
    crate::vm_scalar::run_scalar_call(eval, &frame, program)
}

impl ScalarArity {
    fn hot_program(
        &self,
        eval: &Evaluator,
        fun: &CompiledFun,
        argc: usize,
    ) -> Option<&crate::vm_scalar::ScalarFunction> {
        match self.program.get() {
            Some(program) => program.as_deref(),
            None if self.calls.fetch_add(1, Ordering::Relaxed) >= HOT => {
                self.program(eval, fun, argc)
            }
            None => None,
        }
    }

    fn program(
        &self,
        ev: &Evaluator,
        fun: &CompiledFun,
        argc: usize,
    ) -> Option<&crate::vm_scalar::ScalarFunction> {
        self.program
            .get_or_init(|| {
                compile_scalar_body(ev, fun, argc, &fun.source[self.arity].body).map(Box::new)
            })
            .as_deref()
    }
}

fn compile_scalar_body(
    ev: &Evaluator,
    fun: &CompiledFun,
    argc: usize,
    body: &[Expr],
) -> Option<crate::vm_scalar::ScalarFunction> {
    let scope = fun.scalar_scope.as_ref()?;
    let regs: SmallVec<[usize; 8]> = (0..argc).collect();
    let mut host = LateHost {
        scope_base: fun.base,
        locate: |idx| scalar_loc(fun.base, &regs, &scope.rec, &scope.captures, idx),
        roots: &ev.registry,
        lost: false,
    };
    crate::vm_scalar::compile_scalar_function(&mut host, body, fun.base + argc, &regs)
        .filter(|_| !host.lost)
}

/// An integer or integer vector key that can be computed without
/// effectful calls. Each read still validates its sites.
pub(crate) struct SortProjection<'a> {
    code: &'a VmCode,
    fields: Vec<crate::vm_scalar::ScalarFunction>,
}

impl<'a> SortProjection<'a> {
    pub(crate) fn compile(ev: &Evaluator, key: &'a Value) -> Option<Self> {
        let (code, arity) = fixed_target(key, 1)?;
        let plan = arity.scalar.as_ref()?;
        let [body] = code.fun.source[plan.arity].body.as_slice() else {
            return None;
        };
        let fields = match body {
            Expr::VecLit(fields, None) if (2..=4).contains(&fields.len()) => fields.as_slice(),
            Expr::VecLit(..) => return None,
            scalar => std::slice::from_ref(scalar),
        };
        let fields = fields
            .iter()
            .map(|field| compile_scalar_body(ev, &code.fun, 1, std::slice::from_ref(field)))
            .collect::<Option<Vec<_>>>()?;
        Some(Self { code, fields })
    }

    pub(crate) fn is_scalar(&self) -> bool {
        self.fields.len() == 1
    }

    pub(crate) fn key<const N: usize>(&self, ev: &mut Evaluator, item: &Value) -> Option<[i64; N]> {
        debug_assert!(self.fields.len() <= N);
        let mut regs = [item.clone()];
        let frame = Frame {
            regs: &mut regs,
            up: &self.code.captured,
            rec: self.code.recursive_bindings(),
        };
        let mut result = [0; N];
        for (out, field) in result.iter_mut().zip(&self.fields) {
            let Value::Int(value) = crate::vm_scalar::run_scalar_value(ev, &frame, field)? else {
                return None;
            };
            *out = value;
        }
        Some(result)
    }
}

/// The scalar compile's view of a hot loop's scope (its snapshot
/// in [`LazyScalar`]) and of the var roots now.
struct LateHost<'a, F> {
    scope_base: usize,
    locate: F,
    roots: &'a SharedRegistry,
    /// Whether the compile asked for a local the snapshot lacks (its
    /// program is dropped).
    lost: bool,
}

impl<F: Fn(usize) -> Option<Loc>> crate::vm_scalar::Host for LateHost<'_, F> {
    fn resolve_local(&mut self, idx: usize) -> Loc {
        let loc = (self.locate)(idx);
        self.lost |= loc.is_none();
        loc.unwrap_or(Loc::Reg(usize::MAX))
    }

    fn reads(&self, expr: &Expr, g: usize) -> bool {
        crate::vm_live::may_read(expr, self.scope_base, g + 1, g)
    }

    fn site(&self, call: &DirectCall) -> crate::vm_ops::Site {
        crate::vm_ops::Site::new(site_of(call))
    }

    fn owned_vectors(&self) -> bool {
        true
    }

    fn callee(&self, var: &Var, argc: usize) -> Option<crate::vm_scalar::Callee> {
        inline_callee(&self.roots.root_or_unbound(var.id, &var.sym), argc)
    }
}

/// The arity a call with `argc` args runs on `root` when its body
/// may inline (see [`crate::vm_scalar::Callee`]): a VM closure
/// without conveyed bindings whose fixed arity for the count binds
/// symbols only — the arity [`fixed_target`] would run.
fn inline_callee(root: &Value, argc: usize) -> Option<crate::vm_scalar::Callee> {
    let Value::Extension(expect) = root else {
        return None;
    };
    let closure = crate::ext::as_closure(root)?;
    let code = closure.vm.as_ref().filter(|_| closure.conveyed.is_none())?;
    let fun = &code.fun;
    crate::vm_scalar::callee_for_arities(fun.base, &fun.source, argc, Some(Arc::clone(expect)))
}

/// A foldable reduce-map (see `try_reduce_fold_map`):
/// `(reduce f [init] (map g coll))` with a global/local `f`
/// and an inlineable one-arg anonymous `g`. Returns `f`, the
/// init, the mapped coll, the map call, the element pattern,
/// and the `g` body.
#[allow(clippy::type_complexity)]
fn reduce_fold_map_shape(
    call: &DirectCall,
) -> Option<(&Expr, Option<&Expr>, &Expr, &DirectCall, &Pattern, &[Expr])> {
    let (args, Some("reduce")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
        return None;
    };
    let (f, init, mapform) = match args {
        [f, init, mapform] => (f, Some(init), mapform),
        [f, mapform] => (f, None, mapform),
        _ => return None,
    };
    if !matches!(f, Expr::Global(_) | Expr::Local(_)) {
        return None;
    }
    let Expr::DirectNative(map) = mapform else {
        return None;
    };
    if crate::vm_ops::core_name(map) != Some("map") {
        return None;
    }
    let [mapfn, mapcoll] = map.args.as_slice() else {
        return None;
    };
    let arity = fn_arity_shape(mapfn)?;
    let [elem_pat] = arity.fixed.as_slice() else {
        return None;
    };
    let (inlineable, _) = mapv_inlineable_strict(&arity.body);
    if !inlineable {
        return None;
    }
    Some((f, init, mapcoll, map, elem_pat, &arity.body))
}

/// One `try_reduce_fold_map` item: bind it, run the mapped
/// body, and fold the output into the accumulator (a `reduced`
/// output stops the walk with the unwrapped value).
#[allow(clippy::too_many_arguments)]
fn reduce_fold_item(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    head: &Value,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    prep: &Prepared<'_>,
    acc: &mut Option<Value>,
) -> Result<crate::seqs::Walk, crate::error::NativeError> {
    use crate::ns::signal_to_native;
    use crate::seqs::Walk;
    set_reg(&mut f.regs[raw], head.clone());
    if let Some(bind) = bind {
        bind(ev, f).map_err(signal_to_native)?;
    }
    let mut out = Value::Nil;
    for step in body.iter() {
        out = step(ev, f).map_err(signal_to_native)?;
    }
    match acc.take() {
        Some(taken) => {
            let stepped = prep.call2(ev, taken, out).map_err(signal_to_native)?;
            if let Some(unwrapped) = crate::core::as_reduced(&stepped) {
                *acc = Some(unwrapped.clone());
                return Ok(Walk::Stop);
            }
            *acc = Some(stepped);
        }
        None => *acc = Some(out),
    }
    Ok(Walk::Continue)
}

/// One `try_reduce_fold_map` fold: the mapped walk with the
/// prepared step, or `f` itself on an empty two-arg walk (like
/// the native).
#[allow(clippy::too_many_arguments)]
fn reduce_fold_walk(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    cur: Value,
    acc_val: Option<Value>,
    raw: usize,
    bind: &Option<Exec>,
    body: &[Exec],
    prep: &Prepared<'_>,
    add_val: &Value,
) -> Result<Value, Signal> {
    use crate::seqs::walk_seq;
    ev.with_native_span(span, |ev| {
        let mut acc = acc_val;
        walk_seq(ev, cur, |ev, head| {
            reduce_fold_item(ev, f, head, raw, bind, body, prep, &mut acc)
        })
        .map_err(|e| ev.throw(e))?;
        match acc {
            Some(v) => Ok(v),
            // Empty two-arg walk: call `f`, like the native.
            None => crate::seqs::call_checked(ev, add_val, &[]).map_err(|e| ev.throw(e)),
        }
    })
}

impl Compiler {
    fn scope(&mut self) -> &mut Scope {
        self.scopes.last_mut().expect("a scope is always open")
    }

    /// The lexical locals visible here (outer ones included).
    fn visible(&self) -> usize {
        let s = self.scopes.last().expect("a scope is always open");
        s.base + s.locals.len()
    }

    fn alloc(&mut self) -> usize {
        let s = self.scope();
        let r = s.next;
        s.next += 1;
        s.nregs = s.nregs.max(s.next);
        r
    }

    /// Allocate a register for the next lexical local.
    fn push_local(&mut self) -> usize {
        let r = self.alloc();
        self.scope().locals.push(r);
        r
    }

    fn mark(&mut self) -> Mark {
        let s = self.scope();
        Mark {
            locals: s.locals.len(),
            next: s.next,
        }
    }

    fn reset(&mut self, mark: Mark) {
        let s = self.scope();
        s.locals.truncate(mark.locals);
        s.next = mark.next;
    }

    /// Whether `expr` (a local read) is its register's last use.
    fn is_last(&self, expr: &Expr) -> bool {
        let s = self.scopes.last().expect("a scope is always open");
        s.last.contains(expr)
    }

    /// Whether a read of `loc` at `expr` moves the value out: a last
    /// use of a register the scope owns (not one an inlined body
    /// shares with its caller).
    fn moves(&self, expr: &Expr, loc: Loc) -> bool {
        let s = self.scopes.last().expect("a scope is always open");
        matches!(loc, Loc::Reg(r) if !s.shared.contains(&r)) && s.last.contains(expr)
    }

    fn resolve(&mut self, old: usize) -> Loc {
        self.resolve_at(self.scopes.len() - 1, old)
    }

    /// A lexical index's location in scope `depth`, capturing it
    /// through every fn between its home and here.
    fn resolve_at(&mut self, depth: usize, old: usize) -> Loc {
        let s = &self.scopes[depth];
        if old >= s.base {
            return Loc::Reg(s.locals[old - s.base]);
        }
        if let Some(j) = s.rec.iter().position(|i| *i == old) {
            return Loc::Rec(j);
        }
        if let Some(u) = s.captures.iter().position(|(i, _)| *i == old) {
            return Loc::Up(u);
        }
        let parent = self.resolve_at(depth - 1, old);
        let s = &mut self.scopes[depth];
        s.captures.push((old, parent));
        Loc::Up(s.captures.len() - 1)
    }

    fn compile(&mut self, expr: &Expr) -> Exec {
        match expr {
            Expr::Literal(v) | Expr::Quote(v) => konst(v.clone()),
            Expr::VarRef(var) => konst(Value::Var(var.clone())),
            Expr::Local(idx) => match self.resolve(*idx) {
                Loc::Reg(r) if self.moves(expr, Loc::Reg(r)) => take_local(r),
                loc => local(loc),
            },
            Expr::Global(var) => global(var.clone()),
            Expr::If { test, then, els } => self.compile_if(test, then, els),
            Expr::Do(body) => self.compile_body(body),
            Expr::Invoke { head, args, span } => self.compile_invoke(head, args, *span),
            Expr::DirectNative(call) => self.compile_direct(call),
            _ => self.compile_binding_form(expr),
        }
    }

    /// The binding and closure forms (split from [`compile`] for the
    /// complexity budget).
    fn compile_binding_form(&mut self, expr: &Expr) -> Exec {
        match expr {
            Expr::InlineCall(inlined) => self.compile_inline(inlined),
            Expr::Let { bindings, body } => self.compile_let(bindings, body),
            Expr::Loop { bindings, body } => self.compile_loop(bindings, body),
            Expr::Recur(args) => self.compile_recur(args),
            Expr::Fn(fun) => self.compile_fn(expr, fun),
            Expr::LetFn { fns, body } => self.compile_letfn(fns, body),
            Expr::LazySeqStar { body } => self.compile_lazy_seq(body),
            Expr::DelayStar { display, body } => self.compile_delay(display, body),
            Expr::Try {
                body,
                catches,
                finally_body,
            } => self.compile_try(body, catches, finally_body),
            _ => self.compile_data_form(expr),
        }
    }

    /// Literals, `throw`, `def` (split from [`compile`] for the
    /// complexity budget).
    fn compile_data_form(&mut self, expr: &Expr) -> Exec {
        match expr {
            Expr::VecLit(elems, meta) => self.compile_vec(elems, meta.clone()),
            Expr::MapLit(pairs, meta) => self.compile_map(pairs, meta.clone()),
            Expr::SetLit(elems, meta) => self.compile_set(elems, meta.clone()),
            Expr::Throw(inner) => {
                let inner = self.compile(inner);
                Box::new(move |ev, f| {
                    let v = inner(ev, f)?;
                    Err(ev.throw_value(v))
                })
            }
            Expr::Def {
                sym,
                doc,
                init,
                meta,
                span,
            } => self.compile_def(sym, doc.clone(), init.as_deref(), meta.as_deref(), *span),
            Expr::CaseStar {
                expr,
                shift,
                mask,
                default,
                cases,
                skip,
                test,
            } => {
                let shape = CaseShape {
                    shift: *shift,
                    mask: *mask,
                    skip: skip.clone(),
                    test: *test,
                };
                self.compile_case(expr, default, cases, shape)
            }
            Expr::Assert {
                test,
                message,
                form,
            } => self.compile_assert(test, message.as_deref(), form),
            Expr::NewThrowable { class, message } => {
                let (class, message) = (*class, Arc::<str>::from(message.as_str()));
                Box::new(move |ev, _| Ok(new_throwable(ev, class, &message)))
            }
            _ => self.escape(expr),
        }
    }

    /// Run `expr` on the tree evaluator over a fresh frame holding
    /// every visible local at its lexical index.
    fn escape(&mut self, expr: &Expr) -> Exec {
        let locs = self.visible_locs();
        let expr = expr.clone();
        Box::new(move |ev, f| {
            let env = frame_env(f, &locs);
            ev.eval(&expr, &env)
        })
    }

    /// Every visible local's location, in lexical order (what a
    /// tree-evaluator frame at this point holds).
    fn visible_locs(&mut self) -> Vec<Loc> {
        (0..self.visible()).map(|i| self.resolve(i)).collect()
    }

    fn compile_all(&mut self, exprs: &[Expr]) -> Vec<Exec> {
        exprs.iter().map(|e| self.compile(e)).collect()
    }

    /// A form whose value is discarded: identical to
    /// [`compile`](Self::compile) except that a transient
    /// mutator compiles to its effect code (no transient clone
    /// built just to drop).
    fn compile_effect(&mut self, expr: &Expr) -> Exec {
        if let Expr::DirectNative(call) = expr {
            if let Some(code) = self.try_assoc_conj(call, true) {
                return code;
            }
            if let Some(ctor) = crate::vm_ops::effect_ctor(call) {
                let ops = self.in_place_operands(call);
                return ctor.code(site_of(call), ops);
            }
        }
        self.compile(expr)
    }

    /// The fused transient update `(assoc! t k (conj (nth t k) x))`
    /// (see [`crate::vm_ops::assoc_conj_code`]): `t` one local in
    /// both places, `k` the same local or `Int` literal in both, and
    /// `x` a local, literal, or metadata-free vector literal of
    /// those. The call's ordinary code compiles first (the same
    /// registers and last-use moves) and runs on every miss.
    fn try_assoc_conj(&mut self, call: &DirectCall, effect: bool) -> Option<Exec> {
        let (t, k, x, conj, nth) = assoc_conj_shape(call)?;
        let generic = match crate::vm_ops::effect_ctor(call) {
            Some(ctor) if effect => {
                let ops = self.in_place_operands(call);
                ctor.code(site_of(call), ops)
            }
            _ => self.compile_direct_plain(call),
        };
        let srcs = (self.in_place(t), self.in_place(k), self.pure_src(x));
        let (Some(t), Some(k), Some(x)) = srcs else {
            return Some(generic);
        };
        let sites = [call, conj, nth].map(|c| crate::vm_ops::Site::new(site_of(c)));
        Some(crate::vm_ops::assoc_conj_code(
            sites, t, k, x, effect, generic,
        ))
    }

    /// A local (not a `letfn` member) or literal, read in place.
    fn in_place(&mut self, e: &Expr) -> Option<crate::vm_ops::InPlace> {
        use crate::vm_ops::InPlace;
        match e {
            Expr::Literal(v) => Some(InPlace::Kst(v.clone())),
            Expr::Local(idx) => match self.resolve(*idx) {
                Loc::Reg(r) => Some(InPlace::Reg(r)),
                Loc::Up(u) => Some(InPlace::Up(u)),
                Loc::Rec(_) => None,
            },
            _ => None,
        }
    }

    /// The fused update's appended operand (see [`Self::try_assoc_conj`]).
    fn pure_src(&mut self, e: &Expr) -> Option<crate::vm_ops::PureSrc> {
        use crate::vm_ops::PureSrc;
        match e {
            Expr::VecLit(items, None) if !items.is_empty() => items
                .iter()
                .map(|i| self.in_place(i))
                .collect::<Option<Vec<_>>>()
                .map(|v| PureSrc::Vec(v.into())),
            other => self.in_place(other).map(PureSrc::One),
        }
    }

    fn compile_body(&mut self, body: &[Expr]) -> Exec {
        let mut execs: Vec<Exec> = match body.split_last() {
            None => Vec::new(),
            Some((last, rest)) => {
                let mut execs: Vec<Exec> = rest.iter().map(|e| self.compile_effect(e)).collect();
                execs.push(self.compile(last));
                execs
            }
        };
        match execs.len() {
            0 => konst(Value::Nil),
            1 => execs.pop().expect("one form"),
            _ => {
                let last = execs.pop().expect("a last form");
                Box::new(move |ev, f| {
                    for e in &execs {
                        e(ev, f)?;
                    }
                    last(ev, f)
                })
            }
        }
    }

    fn compile_if(&mut self, test: &Expr, then: &Expr, els: &Expr) -> Exec {
        if let Some(code) = self.try_cond_dispatch(test, then, els) {
            return code;
        }
        self.compile_if_plain(test, then, els)
    }

    fn compile_if_plain(&mut self, test: &Expr, then: &Expr, els: &Expr) -> Exec {
        let test = self.compile_test(test);
        let then = self.compile(then);
        let els = self.compile(els);
        Box::new(move |ev, f| {
            if test(ev, f)? {
                then(ev, f)
            } else {
                els(ev, f)
            }
        })
    }

    /// Fuse a chain of `(= local "lit")` tests over one local (a
    /// `cond` dispatch) into one guarded read plus ordered literal
    /// compares (see [`crate::vm_ops::cond_dispatch_code`]). The
    /// first non-matching test (or a non-`if` tail) compiles
    /// generically as the rest. The generic fallback re-chains the
    /// already-compiled tests, bodies and rest (shared, not
    /// recompiled): recompiling the chain would re-enter
    /// `compile_if` on every suffix and fuse each one again,
    /// a quadratic compile blowup on long dispatches.
    fn try_cond_dispatch(&mut self, test: &Expr, then: &Expr, els: &Expr) -> Option<Exec> {
        let (first, idx, source, _) = cond_dispatch_head(test)?;
        let local = self.in_place(source)?;
        let site = crate::vm_ops::Site::new(site_of(first));
        let mut arms: Vec<(Arc<str>, Arc<Exec>)> = Vec::new();
        let mut tests: Vec<Test> = Vec::new();
        let mut cur = (test, then, els);
        let rest = Arc::new(loop {
            let (t, th, el) = cur;
            let Some((_, i, _, lit)) = cond_dispatch_head(t) else {
                break self.compile_if(t, th, el);
            };
            if i != idx {
                break self.compile_if(t, th, el);
            }
            tests.push(self.compile_test(t));
            arms.push((Arc::clone(lit), Arc::new(self.compile(th))));
            match el {
                Expr::If { test, then, els } => cur = (test, then, els),
                _ => break self.compile(el),
            }
        });
        let mut acc = Arc::clone(&rest);
        for ((_, body), test) in arms.iter().zip(tests).rev() {
            let then = Arc::clone(body);
            let tail = acc;
            let node: Exec = Box::new(move |ev, f| {
                if test(ev, f)? {
                    then(ev, f)
                } else {
                    tail(ev, f)
                }
            });
            acc = Arc::new(node);
        }
        Some(crate::vm_ops::cond_dispatch_code(
            site, local, arms, rest, acc,
        ))
    }

    /// A branch test: comparisons and predicates compute the truth
    /// value directly.
    fn compile_test(&mut self, expr: &Expr) -> Test {
        if let Some(test) = self.short_circuit_test(expr) {
            return test;
        }
        if let Expr::DirectNative(call) = expr {
            if let Some(ctor) = crate::vm_ops::test_ctor(call) {
                let ops = self.in_place_operands(call);
                return ctor.code(site_of(call), ops);
            }
        }
        let e = self.compile(expr);
        Box::new(move |ev, f| Ok(e(ev, f)?.is_truthy()))
    }

    /// An `and`/`or` step in test position (#226): `(let* [g a] (if
    /// g b g))` is `a`'s truth and then `b`'s, `(let* [g a] (if g g
    /// b))` `a`'s or else `b`'s — when `b` never reads `g`, `g`'s
    /// value is never needed, so neither step builds one.
    fn short_circuit_test(&mut self, expr: &Expr) -> Option<Test> {
        let g = self.visible();
        let (a, b, and) = and_or_shape(expr, g)?;
        let base = self.scopes.last().expect("a scope is always open").base;
        if crate::vm_live::may_read(b, base, g + 1, g) {
            return None;
        }
        let ta = self.compile_test(a);
        let mark = self.mark();
        // `g`'s lexical slot (its register is never written: no read).
        self.push_local();
        let tb = self.compile_test(b);
        self.reset(mark);
        Some(if and {
            Box::new(move |ev, f| Ok(ta(ev, f)? && tb(ev, f)?))
        } else {
            Box::new(move |ev, f| Ok(ta(ev, f)? || tb(ev, f)?))
        })
    }

    /// A specialized or intrinsic call's operands: locals read in
    /// place (never moved out).
    fn in_place_operands(&mut self, call: &DirectCall) -> Vec<Operand> {
        call.args.iter().map(|a| self.operand(a, false)).collect()
    }

    /// `let`: a symbol's init writes its register directly (no
    /// step closure); destructuring binds through its step.
    /// An inlined closure call: the args bind to fresh registers
    /// like the site's own `let`, then the shifted body runs there —
    /// while the var still holds the analyzed closure, else the
    /// ordinary `Invoke` road.
    fn compile_inline(&mut self, inlined: &InlineCall) -> Exec {
        // A param shares the caller's register when its arg is a
        // local the caller keeps (no copy in or drop out; the body
        // never moves it, see `moves`), and binds nothing when the
        // body never reads it and its arg has no effects. The rest
        // get registers reserved up front, below everything the args
        // compile: later args (loops resetting freed registers)
        // allocate strictly above, so binding each arg right after
        // evaluating it can never clobber an earlier one.
        let mark = self.mark();
        let n = inlined.args.len();
        let (last, read) =
            crate::vm_live::last_uses_and_reads(&inlined.body, inlined.base, inlined.base + n);
        let ways: Vec<Param> = (0..n)
            .map(|i| self.inline_param(&inlined.args, i, read[i]))
            .collect();
        let regs: Vec<usize> = (ways.iter())
            .map(|w| match w {
                Param::Share(r) => *r,
                Param::Bind | Param::Skip => self.alloc(),
            })
            .collect();
        let mut binds: Vec<(usize, Exec)> = Vec::new();
        for ((w, a), r) in ways.iter().zip(&inlined.args).zip(&regs) {
            if let Param::Bind = w {
                binds.push((*r, self.compile(a)));
            }
        }
        let (next, nregs) = {
            let s = self.scope();
            (s.next, s.nregs)
        };
        let mut shared = self.scope().shared.clone();
        shared.extend(ways.iter().filter_map(|w| match w {
            Param::Share(r) => Some(*r),
            _ => None,
        }));
        self.scopes.push(Scope {
            base: inlined.base,
            locals: regs,
            next,
            nregs,
            captures: Vec::new(),
            rec: Vec::new(),
            recur: Arc::from([]),
            last,
            shared,
        });
        let body = self.compile_body(&inlined.body);
        let site_scope = self.scopes.pop().expect("site scope");
        let s = self.scope();
        s.nregs = s.nregs.max(site_scope.nregs);
        self.reset(mark);
        let site = next_site();
        let var = inlined.var.clone();
        let expect = Arc::clone(&inlined.expect);
        let head = Expr::Global(inlined.var.clone());
        let fallback = self.compile_general_invoke(&head, &inlined.args, inlined.span);
        Box::new(move |ev, f| {
            if !ev.site_root_valid(site, &var, &expect) {
                return fallback(ev, f);
            }
            for (r, init) in &binds {
                let v = init(ev, f)?;
                set_reg(&mut f.regs[*r], v);
            }
            body(ev, f)
        })
    }

    /// How [`Self::compile_inline`] passes arg `i`, which the body
    /// reads when `read` (see there).
    fn inline_param(&mut self, args: &[Expr], i: usize, read: bool) -> Param {
        let arg = &args[i];
        let Expr::Local(j) = arg else {
            let pure = matches!(arg, Expr::Literal(_) | Expr::Quote(_));
            return if read || !pure {
                Param::Bind
            } else {
                Param::Skip
            };
        };
        if !read {
            return Param::Skip;
        }
        // A later arg's read may move the local out (its last use)
        // before the body runs.
        let visible = self.visible();
        let later = args[i + 1..].iter().any(|a| match a {
            Expr::Local(k) => k == j,
            Expr::Literal(_) | Expr::Quote(_) | Expr::Global(_) | Expr::VarRef(_) => false,
            other => crate::vm_live::may_read(other, 0, visible, *j),
        });
        match self.resolve(*j) {
            Loc::Reg(r) if !later && !self.is_last(arg) => Param::Share(r),
            _ => Param::Bind,
        }
    }

    fn compile_let(&mut self, bindings: &[(Pattern, Expr)], body: &[Expr]) -> Exec {
        let mark = self.mark();
        let mut steps: Vec<LetStep> = Vec::with_capacity(bindings.len());
        for (pat, init) in bindings {
            let init = self.compile(init);
            steps.push(if matches!(pat, Pattern::Symbol(_)) {
                LetStep::Name(self.push_local(), init)
            } else {
                LetStep::Unpack(self.bind_step(pat, init))
            });
        }
        let body = self.compile_body(body);
        self.reset(mark);
        Box::new(move |ev, f| {
            for step in &steps {
                match step {
                    LetStep::Name(r, init) => {
                        let v = init(ev, f)?;
                        set_reg(&mut f.regs[*r], v);
                    }
                    LetStep::Unpack(step) => {
                        step(ev, f)?;
                    }
                }
            }
            body(ev, f)
        })
    }

    /// Bind one evaluated init to a destructuring pattern's registers
    /// (allocated in [`crate::expr::pattern_names`] order, like the
    /// analyzer's locals).
    fn bind_step(&mut self, pat: &Pattern, init: Exec) -> Exec {
        let raw = self.alloc();
        let step = self.destructure_step(pat, raw);
        Box::new(move |ev, f| {
            let v = init(ev, f)?;
            f.regs[raw] = v;
            step(ev, f)
        })
    }

    /// Destructure the value in register `raw` into the pattern's
    /// names (registers allocated here, in [`crate::expr::pattern_names`] order).
    /// `:or` defaults evaluate on the tree evaluator against the
    /// frame visible before the names, like `bind_pattern`.
    fn destructure_step(&mut self, pat: &Pattern, raw: usize) -> Exec {
        let env_locs = crate::vm_live::has_defaults(pat).then(|| self.visible_locs());
        let regs: Vec<usize> = (0..pattern_count(pat)).map(|_| self.push_local()).collect();
        let inline = inline_unpack(pat);
        let pat = pat.clone();
        Box::new(move |ev, f| {
            // A destructured parameter has no lexical name for its raw slot.
            // Keeping it alive here shares every nested accumulator with the
            // body and forces persistent updates to copy their storage.
            let v = std::mem::replace(&mut f.regs[raw], Value::Nil);
            if inline
                .as_ref()
                .is_some_and(|u| unpack_inline(u, &v, &regs, f))
            {
                return Ok(Value::Nil);
            }
            let env = env_locs
                .as_ref()
                .map_or_else(Env::new, |locs| frame_env(f, locs));
            let mut out = Vec::with_capacity(regs.len());
            ev.destructure_in(&pat, &v, &env, &mut out)?;
            for (r, v) in regs.iter().zip(out) {
                f.regs[*r] = v;
            }
            Ok(Value::Nil)
        })
    }

    /// `loop`: each binding's raw value takes a register (a symbol's
    /// is its own); destructured bindings unpack after every write,
    /// initial and `recur`, in order.
    fn compile_loop(&mut self, bindings: &[(Pattern, Expr)], body: &Arc<[Expr]>) -> Exec {
        let code = self.compile_loop_code(bindings, body);
        Box::new(move |ev, f| run_loop(ev, f, &code))
    }

    /// A loop's runnable code: binding steps plus the fused, flat,
    /// or plain body.
    fn compile_loop_code(&mut self, bindings: &[(Pattern, Expr)], body: &Arc<[Expr]>) -> LoopCode {
        let mark = self.mark();
        let mut steps: Vec<LoopStep> = Vec::with_capacity(bindings.len());
        for (pat, init) in bindings {
            let init = self.compile(init);
            steps.push(if matches!(pat, Pattern::Symbol(_)) {
                (self.push_local(), init, None)
            } else {
                let raw = self.alloc();
                (raw, init, Some(self.destructure_step(pat, raw)))
            });
        }
        let targets: Arc<[usize]> = steps.iter().map(|(r, ..)| *r).collect();
        let unpacks = steps.iter().any(|(_, _, u)| u.is_some());
        let saved = std::mem::replace(&mut self.scope().recur, Arc::clone(&targets));
        let fused = self.try_fused_loop(body, &targets, unpacks);
        let flat = if fused.is_none() && !unpacks {
            Some(self.compile_flat_loop(body, targets.len()))
        } else {
            None
        };
        let int_fused = fused.as_ref().is_some_and(|f| f.int.is_some());
        let code = if fused.is_some() || flat.is_some() {
            konst(Value::Nil)
        } else {
            self.compile_body(body)
        };
        let scalar = (!unpacks && !int_fused).then(|| self.lazy_scalar(body));
        self.scope().recur = saved;
        self.reset(mark);
        LoopCode {
            steps,
            targets,
            body: code,
            unpacks,
            fused,
            flat,
            scalar,
        }
    }

    /// What a loop's scalar program compiles from once the loop runs
    /// hot (see [`LazyScalar`]): the body compiled already, so every
    /// outer local it reads has its place in the scope.
    fn lazy_scalar(&self, body: &Arc<[Expr]>) -> LazyScalar {
        let s = self.scopes.last().expect("a scope is always open");
        LazyScalar {
            body: Arc::clone(body),
            scope_base: s.base,
            regs: s.locals.as_slice().into(),
            rec: s.rec.as_slice().into(),
            captures: s.captures.iter().map(|(i, _)| *i).collect(),
            entries: AtomicU32::new(0),
            heat: AtomicU32::new(0),
            prog: OnceLock::new(),
        }
    }

    /// Detect the fused loop shape: a single-form body that is an
    /// `if` with a bare terminal `recur` in exactly one branch.
    /// Parts compile in `compile_if` order (test, then, els) so
    /// register allocation and last-use moves match the generic
    /// path exactly.
    fn try_fused_loop(
        &mut self,
        body: &[Expr],
        targets: &[usize],
        unpacks: bool,
    ) -> Option<FusedLoop> {
        let arity = targets.len();
        let [Expr::If { test, then, els }] = body else {
            return None;
        };
        let (recur_args, recur_when_true) =
            match (terminal_recur(then, arity), terminal_recur(els, arity)) {
                (Some(args), None) => (args, true),
                (None, Some(args)) => (args, false),
                _ => return None,
            };
        let test_code = self.compile_test(test);
        // Compile in source order: then-branch before els-branch.
        let (then_ops, exit) = if recur_when_true {
            let ops: Vec<Operand> = recur_args.iter().map(|a| self.operand(a, true)).collect();
            (ops, self.compile(els))
        } else {
            let exit = self.compile(then);
            let ops: Vec<Operand> = recur_args.iter().map(|a| self.operand(a, true)).collect();
            (ops, exit)
        };
        // Classified last (pure inspection over the same AST;
        // `resolve` is idempotent once the parts compiled).
        let int = if unpacks {
            None
        } else {
            self.try_int_fused(test, recur_args, targets, &then_ops)
        };
        Some(FusedLoop {
            test: test_code,
            exit,
            ops: then_ops,
            recur_when_true,
            int,
        })
    }

    /// An unboxed source for `e`: an `Int` literal, or a local
    /// (loop variables by state position; other registers are
    /// loop-invariant, captures immutable).
    fn int_src(&mut self, e: &Expr, targets: &[usize]) -> Option<IntSrc> {
        match e {
            Expr::Literal(Value::Int(n)) => Some(IntSrc::Kst(*n)),
            Expr::Local(idx) => match self.resolve(*idx) {
                Loc::Reg(r) => Some(match targets.iter().position(|t| *t == r) {
                    Some(p) => IntSrc::State(p),
                    None => IntSrc::Reg(r),
                }),
                Loc::Up(u) => Some(IntSrc::Up(u)),
                Loc::Rec(_) => None,
            },
            _ => None,
        }
    }

    /// An unboxed operand for a `recur` argument (its site is
    /// recorded only when the whole call classifies).
    fn int_operand(
        &mut self,
        e: &Expr,
        targets: &[usize],
        sites: &mut Vec<crate::vm_ops::Site>,
    ) -> Option<IntOperand> {
        if let Expr::DirectNative(call) = e {
            if let Some(ctor) = crate::vm_ops::int_value_op(call) {
                let op = match ctor {
                    crate::vm_ops::IntCtor::One(op) => {
                        IntOperand::One(op, self.int_src(&call.args[0], targets)?)
                    }
                    crate::vm_ops::IntCtor::Two(op) => IntOperand::Two(
                        op,
                        self.int_src(&call.args[0], targets)?,
                        self.int_src(&call.args[1], targets)?,
                    ),
                };
                sites.push(crate::vm_ops::Site::new(site_of(call)));
                return Some(op);
            }
        }
        self.int_src(e, targets).map(IntOperand::Src)
    }

    /// An unboxed test for the loop's branch (see
    /// [`int_operand`](Self::int_operand)).
    fn int_test(
        &mut self,
        e: &Expr,
        targets: &[usize],
        sites: &mut Vec<crate::vm_ops::Site>,
    ) -> Option<IntTest> {
        let Expr::DirectNative(call) = e else {
            return None;
        };
        let test = match crate::vm_ops::int_test_op(call)? {
            crate::vm_ops::IntTestCtor::One(op) => {
                IntTest::One(op, self.int_src(&call.args[0], targets)?)
            }
            crate::vm_ops::IntTestCtor::Two(op) => IntTest::Two(
                op,
                self.int_src(&call.args[0], targets)?,
                self.int_src(&call.args[1], targets)?,
            ),
        };
        sites.push(crate::vm_ops::Site::new(site_of(call)));
        Some(test)
    }

    /// The unboxed program for a fused loop, when the test and
    /// every `recur` operand mirror on `i64` and no compiled
    /// operand moves a non-target register out (a last-use take
    /// the unboxed stretch would not perform).
    fn try_int_fused(
        &mut self,
        test: &Expr,
        recur_args: &[Expr],
        targets: &[usize],
        ops: &[Operand],
    ) -> Option<IntFused> {
        // Defensive: liveness never marks a loop-carried read as
        // last-use (the boxed road would break too), but a
        // non-target take must not slip past the stretch.
        let clear = !ops.iter().any(|op| match op {
            Operand::Loc(Loc::Reg(r), true) => !targets.contains(r),
            _ => false,
        });
        clear
            .then(|| self.build_int_fused(test, recur_args, targets))
            .flatten()
    }

    fn build_int_fused(
        &mut self,
        test: &Expr,
        recur_args: &[Expr],
        targets: &[usize],
    ) -> Option<IntFused> {
        let mut sites = Vec::new();
        let test = self.int_test(test, targets, &mut sites)?;
        let mut int_ops = Vec::with_capacity(recur_args.len());
        for a in recur_args {
            int_ops.push(self.int_operand(a, targets, &mut sites)?);
        }
        Some(IntFused {
            test,
            ops: int_ops.into_boxed_slice(),
            sites: sites.into_boxed_slice(),
        })
    }

    /// Compile a loop body to flat steps (see [`FlatLoop`]).
    /// Leaf forms compile through the ordinary paths, in exactly
    /// the order `compile_body`/`compile_let`/`compile_if` compile
    /// them, so register allocation and last-use moves match the
    /// generic loop exactly.
    fn compile_flat_loop(&mut self, body: &[Expr], arity: usize) -> FlatLoop {
        let mut steps = Vec::new();
        self.flat_body_tail(&mut steps, body, arity);
        FlatLoop {
            steps: steps.into_boxed_slice(),
        }
    }

    /// A body in tail position: statements, then the tail form.
    fn flat_body_tail(&mut self, steps: &mut Vec<Step>, body: &[Expr], arity: usize) {
        match body.split_last() {
            None => steps.push(Step::Exit(konst(Value::Nil))),
            Some((last, rest)) => {
                for e in rest {
                    self.flat_stmt(steps, e, arity);
                }
                self.flat_tail(steps, last, arity);
            }
        }
    }

    /// One form in tail position: every path ends in `Recur` or
    /// `Exit`, so an `if` needs no joining jump.
    fn flat_tail(&mut self, steps: &mut Vec<Step>, e: &Expr, arity: usize) {
        match e {
            Expr::Recur(args) if args.len() == arity => {
                let ops: Vec<Operand> = args.iter().map(|a| self.operand(a, true)).collect();
                steps.push(Step::Recur(ops.into_boxed_slice()));
            }
            Expr::If { test, then, els } => {
                let test = self.compile_test(test);
                let jump = steps.len();
                steps.push(Step::JumpUnless(test, usize::MAX));
                self.flat_tail(steps, then, arity);
                patch_jump(steps, jump);
                self.flat_tail(steps, els, arity);
            }
            Expr::Let { bindings, body } => self.flat_let(steps, bindings, body, arity, true),
            Expr::Do(body) => self.flat_body_tail(steps, body, arity),
            _ => steps.push(Step::Exit(self.compile(e))),
        }
    }

    /// One form in statement position (its value is discarded).
    fn flat_stmt(&mut self, steps: &mut Vec<Step>, e: &Expr, arity: usize) {
        match e {
            Expr::If { test, then, els } => self.flat_if_stmt(steps, test, then, els, arity),
            Expr::Let { bindings, body } => self.flat_let(steps, bindings, body, arity, false),
            Expr::Do(body) => {
                for e in body {
                    self.flat_stmt(steps, e, arity);
                }
            }
            _ => steps.push(Step::Eval(self.compile_effect(e))),
        }
    }

    /// A statement `if`: a literal-nil branch needs no step (the
    /// `when`/`when-not` shapes), anything else joins after.
    /// Branches compile in source order, like `compile_if`.
    fn flat_if_stmt(
        &mut self,
        steps: &mut Vec<Step>,
        test: &Expr,
        then: &Expr,
        els: &Expr,
        arity: usize,
    ) {
        let test = self.compile_test(test);
        let jump = steps.len();
        steps.push(Step::JumpUnless(test, usize::MAX));
        if is_nil_literal(then) {
            let end = steps.len();
            steps.push(Step::Jump(usize::MAX));
            patch_jump(steps, jump);
            self.flat_stmt(steps, els, arity);
            patch_jump(steps, end);
            return;
        }
        self.flat_stmt(steps, then, arity);
        if is_nil_literal(els) {
            patch_jump(steps, jump);
            return;
        }
        let end = steps.len();
        steps.push(Step::Jump(usize::MAX));
        patch_jump(steps, jump);
        self.flat_stmt(steps, els, arity);
        patch_jump(steps, end);
    }

    /// A `let` as flat steps: bindings in order (each init
    /// compiles before its register is pushed, like
    /// `compile_let`), then the body in tail or statement flow.
    fn flat_let(
        &mut self,
        steps: &mut Vec<Step>,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
        arity: usize,
        tail: bool,
    ) {
        let mark = self.mark();
        for (pat, init) in bindings {
            let init = self.compile(init);
            steps.push(if matches!(pat, Pattern::Symbol(_)) {
                Step::Set(self.push_local(), init)
            } else {
                Step::Unpack(self.bind_step(pat, init))
            });
        }
        if tail {
            self.flat_body_tail(steps, body, arity);
        } else {
            for e in body {
                self.flat_stmt(steps, e, arity);
            }
        }
        self.reset(mark);
    }

    /// `recur`: every arg evaluates (in order), then the target
    /// registers take them; the empty signal says they are written.
    fn compile_recur(&mut self, args: &[Expr]) -> Exec {
        let targets = Arc::clone(&self.scope().recur);
        let ops: Vec<Operand> = args.iter().map(|a| self.operand(a, true)).collect();
        match (&targets[..], ops.len()) {
            (&[r], 1) => recur1(r, ops),
            (&[r0, r1], 2) => recur2([r0, r1], ops),
            (&[r0, r1, r2], 3) => recur3([r0, r1, r2], ops),
            (&[r0, r1, r2, r3], 4) => recur4([r0, r1, r2, r3], ops),
            _ => recur_n(targets, ops),
        }
    }

    /// Compile a fn's arities in a fresh scope whose params start at
    /// lexical index `base`; the result's capture list reads the
    /// enclosing scope.
    fn compile_fun(
        &mut self,
        fun: &FunExpr,
        base: usize,
        rec: Vec<usize>,
    ) -> (Arc<CompiledFun>, Vec<(usize, Loc)>) {
        self.scopes.push(Scope::new(base, rec));
        let arities: Box<[_]> = fun
            .arities
            .iter()
            .enumerate()
            .map(|(i, a)| self.compile_arity(i, a))
            .collect();
        let scope = self.scopes.pop().expect("the fn scope");
        let scalar_scope = arities.iter().any(|a| a.scalar.is_some()).then(|| {
            Box::new(ScalarScope {
                rec: scope.rec.into(),
                captures: scope.captures.iter().map(|(index, _)| *index).collect(),
            })
        });
        let compiled = CompiledFun {
            display: Arc::from(fun.display.as_str()),
            source: Arc::clone(&fun.arities),
            base,
            arities,
            scalar_scope,
        };
        (Arc::new(compiled), scope.captures)
    }

    fn compile_arity(&mut self, index: usize, arity: &Arity) -> CompiledArity {
        let pats: Vec<&Pattern> = arity.fixed.iter().chain(arity.rest.iter()).collect();
        let s = self.scope();
        s.locals.clear();
        s.next = pats.len();
        s.nregs = pats.len();
        s.recur = (0..pats.len()).collect();
        let mut binds: Vec<Exec> = Vec::new();
        for (raw, pat) in pats.iter().enumerate() {
            if matches!(pat, Pattern::Symbol(_)) {
                self.scope().locals.push(raw);
            } else {
                binds.push(self.destructure_step(pat, raw));
            }
        }
        let (base, visible) = {
            let s = self.scopes.last().expect("the fn scope");
            (s.base, s.base + s.locals.len())
        };
        self.scope().last = crate::vm_live::last_uses(&arity.body, base, visible);
        let body = self.compile_body(&arity.body);
        let bind = arity_bind(binds);
        let scalar = (bind.is_none() && arity.rest.is_none() && (1..=8).contains(&pats.len()))
            .then(|| {
                Box::new(ScalarArity {
                    arity: index,
                    calls: AtomicU32::new(0),
                    program: OnceLock::new(),
                })
            });
        CompiledArity {
            fixed: arity.fixed.len(),
            variadic: arity.rest.is_some(),
            nregs: self.scope().nregs,
            bind,
            body,
            scalar,
        }
    }

    fn compile_fn(&mut self, expr: &Expr, fun: &FunExpr) -> Exec {
        self.compile_closure(expr, fun).0
    }

    /// A closure value plus its compiled fn (the scalar tier-up
    /// primes the fn's program; see [`Self::try_mapv_inline`]).
    fn compile_closure(&mut self, expr: &Expr, fun: &FunExpr) -> (Exec, Arc<CompiledFun>) {
        let base = self.visible();
        let (compiled, captures) = self.compile_fun(fun, base, Vec::new());
        let inline_body = self.in_inline_body;
        let scope = self.scope();
        let captures: Vec<_> = captures
            .into_iter()
            .map(|(lexical, loc)| {
                let moved = matches!(loc, Loc::Reg(r) if !scope.shared.contains(&r))
                    && !inline_body
                    && scope.last.can_move_capture(expr, lexical - scope.base);
                (loc, moved)
            })
            .collect();
        let fun = Arc::clone(&compiled);
        let exec: Exec = Box::new(move |ev, f| {
            let captured = captures
                .iter()
                .map(|(loc, moved)| match loc {
                    Loc::Reg(reg) if *moved => std::mem::replace(&mut f.regs[*reg], Value::Nil),
                    _ => f.get(*loc).clone(),
                })
                .collect();
            Ok(make_closure(ev, &compiled, captured, None))
        });
        (exec, fun)
    }

    /// `letfn` (and named `fn`s, the analyzer's one-fn `letfn`): the
    /// names take registers here; inside the fns they are the group
    /// slots, filled once every sibling exists.
    fn compile_letfn(&mut self, fns: &[(String, FunExpr)], body: &[Expr]) -> Exec {
        let mark = self.mark();
        let visible = self.visible();
        let names: Vec<usize> = fns.iter().map(|_| self.push_local()).collect();
        let rec: Vec<usize> = (visible..visible + fns.len()).collect();
        let funs: Vec<_> = fns
            .iter()
            .map(|(_, fun)| self.compile_fun(fun, visible + fns.len(), rec.clone()))
            .collect();
        let body = self.compile_body(body);
        self.reset(mark);
        Box::new(move |ev, f| {
            let group = Arc::new(OnceLock::new());
            let mut made: Vec<Value> = Vec::with_capacity(funs.len());
            for (fun, captures) in &funs {
                let captured = capture(f, captures);
                made.push(make_closure(ev, fun, captured, Some(Arc::clone(&group))));
            }
            for (r, v) in names.iter().zip(&made) {
                f.regs[*r] = v.clone();
            }
            let _ = group.set(made.into_boxed_slice());
            body(ev, f)
        })
    }

    /// `lazy-seq*`: the body as a zero-arity closure (the JVM's
    /// `(fn* [] body)`, a `recur` target), forced by the seq.
    fn compile_lazy_seq(&mut self, body: &[Expr]) -> Exec {
        let (compiled, captures) = self.compile_thunk("lazy-seq", body);
        Box::new(move |_, f| {
            let captured = capture(f, &captures);
            let thunk = closure_value(0, &compiled, captured, None);
            Ok(crate::lazy::call0_value(thunk))
        })
    }

    /// `delay*`: a zero-arity closure (named like the tree
    /// evaluator's) trapped in an unrealized delay.
    fn compile_delay(&mut self, display: &str, body: &[Expr]) -> Exec {
        let (compiled, captures) = self.compile_thunk(display, body);
        Box::new(move |ev, f| {
            let captured = capture(f, &captures);
            let thunk = make_closure(ev, &compiled, captured, None);
            Ok(Value::Delay(clj_value::Delay::new(thunk)))
        })
    }

    fn compile_thunk(
        &mut self,
        display: &str,
        body: &[Expr],
    ) -> (Arc<CompiledFun>, Vec<(usize, Loc)>) {
        let fun = FunExpr {
            display: display.to_owned(),
            arities: Arc::from([Arity {
                fixed: Vec::new(),
                rest: None,
                body: body.to_vec(),
            }]),
        };
        let base = self.visible();
        self.compile_fun(&fun, base, Vec::new())
    }

    /// `try`: like the tree evaluator's — a panic unwinding through
    /// the body still runs `finally`; the first matching `catch`
    /// (by class hierarchy) binds the throwable in its register.
    fn compile_try(&mut self, body: &[Expr], catches: &[Catch], finally_body: &[Expr]) -> Exec {
        let body = self.compile_body(body);
        let handlers: Vec<(String, usize, Exec)> = catches
            .iter()
            .map(|c| {
                let mark = self.mark();
                let r = self.push_local();
                let handler = self.compile_body(&c.body);
                self.reset(mark);
                (c.class.clone(), r, handler)
            })
            .collect();
        let fin = self.compile_body(finally_body);
        let code = TryCode {
            body,
            handlers,
            fin,
        };
        Box::new(move |ev, f| run_try(ev, f, &code))
    }

    fn compile_case(
        &mut self,
        expr: &Expr,
        default: &Expr,
        cases: &[(i32, Expr, Expr)],
        shape: CaseShape,
    ) -> Exec {
        let target = self.compile(expr);
        let default = self.compile(default);
        let cases: Vec<(i32, Exec, Exec)> = cases
            .iter()
            .map(|(k, t, then)| (*k, self.compile(t), self.compile(then)))
            .collect();
        Box::new(move |ev, f| {
            let v = target(ev, f)?;
            let Some((probe, key)) = ev.case_probe(v, shape.shift, shape.mask, shape.test)? else {
                return default(ev, f);
            };
            match cases.iter().find(|(k, ..)| *k == key) {
                None => default(ev, f),
                Some((k, _, then)) if shape.test != CaseTest::Int && shape.skip.contains(k) => {
                    then(ev, f)
                }
                Some((_, t, then)) => {
                    let tv = t(ev, f)?;
                    if crate::lazy::equiv_vals(ev, &probe, &tv)? {
                        then(ev, f)
                    } else {
                        default(ev, f)
                    }
                }
            }
        })
    }

    fn compile_assert(&mut self, test: &Expr, message: Option<&Expr>, form: &str) -> Exec {
        let test = self.compile(test);
        let message = message.map(|m| self.compile(m));
        let form = form.to_owned();
        Box::new(move |ev, f| {
            if test(ev, f)?.is_truthy() {
                return Ok(Value::Nil);
            }
            let message = match &message {
                Some(m) => Some(m(ev, f)?),
                None => None,
            };
            Err(ev.assert_failed(message, &form))
        })
    }

    /// An invocation: the head, then the args in order. A VM closure
    /// with a fixed arity for the arg count takes them straight into
    /// its registers.
    fn compile_invoke(&mut self, head: &Expr, args: &[Expr], span: Span) -> Exec {
        if let Expr::Literal(Value::Keyword(kw)) = head {
            if let Some(exec) = self.compile_literal_keyword_invoke(kw, args, span) {
                return exec;
            }
        }
        if let Some(exec) = self.try_deque_member(head, args, span) {
            return exec;
        }
        if let Some(exec) = self.try_static_pow(head, args, span) {
            return exec;
        }
        if let Some(exec) = self.try_static_abs(head, args, span) {
            return exec;
        }
        self.compile_general_invoke(head, args, span)
    }

    fn compile_general_invoke(&mut self, head: &Expr, args: &[Expr], span: Span) -> Exec {
        let head = self.compile(head);
        let args: Vec<Operand> = args.iter().map(|a| self.operand(a, true)).collect();
        Box::new(move |ev, f| {
            let callee = head(ev, f)?;
            if let Some((code, arity)) = fixed_target(&callee, args.len()) {
                return call_fixed(ev, f, code, arity, &args);
            }
            let mut values: SmallVec<[Value; 4]> = SmallVec::new();
            eval_operands(ev, f, &args, &mut values)?;
            call_value(ev, &callee, &mut values, span)
        })
    }

    fn try_deque_member(&mut self, head: &Expr, args: &[Expr], span: Span) -> Option<Exec> {
        let (var, member, receiver, arg) = deque_method_shape(head, args)?;
        let receiver = self.in_place(receiver)?;
        let arg = match arg {
            None => None,
            Some(arg) => Some(self.in_place(arg)?),
        };
        let site = next_site();
        let var = var.clone();
        let fallback = self.compile_general_invoke(head, args, span);
        Some(Box::new(move |ev, frame| {
            let Some(deque) = crate::emucoll::as_deque(receiver.get(frame)) else {
                return fallback(ev, frame);
            };
            if !ev.group_valid(site, |ev| is_method_dispatch(ev, &var)) {
                return fallback(ev, frame);
            }
            let operands = arg
                .as_ref()
                .map_or(&[][..], |a| std::slice::from_ref(a.get(frame)));
            member
                .call(deque, operands)
                .map_err(|err| ev.with_native_span(span, |ev| ev.throw(err)))
        }))
    }

    /// Fast-path literal keyword invocations (`(:kw target)` or `(:kw target fallback)`).
    fn compile_literal_keyword_invoke(
        &mut self,
        kw: &clj_value::Keyword,
        args: &[Expr],
        span: Span,
    ) -> Option<Exec> {
        if args.len() == 1 {
            let target = self.operand(&args[0], false);
            let kw_val = Value::Keyword(kw.clone());
            Some(Box::new(move |ev, f| {
                let comp = target.computed(ev, f)?;
                let m = target.read(f, comp.as_ref());
                if let Some(v) = crate::vm_intrinsics::get_of(m, &kw_val, None) {
                    return Ok(v);
                }
                let mut values: SmallVec<[Value; 4]> = SmallVec::new();
                values.push(m.clone());
                call_value(ev, &kw_val, &mut values, span)
            }))
        } else if args.len() == 2 {
            let target = self.operand(&args[0], false);
            let fallback = self.operand(&args[1], false);
            let kw_val = Value::Keyword(kw.clone());
            Some(Box::new(move |ev, f| {
                let comp_target = target.computed(ev, f)?;
                let comp_fb = fallback.computed(ev, f)?;
                let m = target.read(f, comp_target.as_ref());
                let fb = fallback.read(f, comp_fb.as_ref());
                if let Some(v) = crate::vm_intrinsics::get_of(m, &kw_val, Some(fb)) {
                    return Ok(v);
                }
                let mut values: SmallVec<[Value; 4]> = SmallVec::new();
                values.push(m.clone());
                values.push(fb.clone());
                call_value(ev, &kw_val, &mut values, span)
            }))
        } else {
            None
        }
    }

    /// A direct-call operand; `may_move` lets a last-use local move
    /// out (not for intrinsics, which read locals in place).
    fn operand(&mut self, expr: &Expr, may_move: bool) -> Operand {
        match expr {
            Expr::Literal(v) => Operand::Const(v.clone()),
            Expr::MapLit(pairs, meta) if pairs.is_empty() => {
                Operand::Const(Value::Map(clj_value::new_map().with_meta(meta.clone())))
            }
            Expr::VecLit(elems, meta) if elems.is_empty() => {
                Operand::Const(Value::Vector(Vector::new_sync().with_meta(meta.clone())))
            }
            Expr::SetLit(elems, meta) if elems.is_empty() => {
                Operand::Const(Value::Set(clj_value::new_set().with_meta(meta.clone())))
            }
            Expr::Local(idx) => {
                let loc = self.resolve(*idx);
                Operand::Loc(loc, may_move && self.moves(expr, loc))
            }
            other => Operand::Exec(self.compile(other)),
        }
    }

    /// `compile_direct` fusions, first half (in priority order;
    /// see each `try_*`).
    fn compile_direct_fused_a(&mut self, call: &DirectCall) -> Option<Exec> {
        if let Some(code) = self.try_assoc_conj(call, false) {
            return Some(code);
        }
        if let Some(code) = self.try_trim_vector_tail(call) {
            return Some(code);
        }
        if let Some(code) = self.try_reduce_reversed(call) {
            return Some(code);
        }
        if let Some(code) = self.try_nth_peek(call) {
            return Some(code);
        }
        if let Some(code) = self.try_conj_disj(call) {
            return Some(code);
        }
        if let Some(code) = self.try_vec_concat(call) {
            return Some(code);
        }
        if let Some(code) = self.try_vec_sort_by(call) {
            return Some(code);
        }
        if let Some(code) = self.try_for_count(call) {
            return Some(code);
        }
        if let Some(code) = self.try_for_reduce(call) {
            return Some(code);
        }
        if let Some(code) = self.try_doseq_print(call) {
            return Some(code);
        }
        if let Some(code) = self.try_mapv_map_str(call) {
            return Some(code);
        }
        if let Some(code) = self.try_mapv_inline(call) {
            return Some(code);
        }
        None
    }

    /// `compile_direct` fusions, second half (in priority order;
    /// see each `try_*`).
    fn compile_direct_fused_b(&mut self, call: &DirectCall) -> Option<Exec> {
        if let Some(code) = self.try_mapv_multi(call) {
            return Some(code);
        }
        if let Some(code) = self.try_reduce_inline(call) {
            return Some(code);
        }
        if let Some(code) = self.try_reduce_fold_map(call) {
            return Some(code);
        }
        if let Some(code) = self.try_some_compare(call) {
            return Some(code);
        }
        if let Some(code) = self.try_some_map_kv(call) {
            return Some(code);
        }
        if let Some(code) = self.try_some_inline(call) {
            return Some(code);
        }
        if let Some(code) = self.try_every_inline(call) {
            return Some(code);
        }
        if let Some(code) = self.try_count_eq(call) {
            return Some(code);
        }
        if let Some(code) = self.try_count_filter(call) {
            return Some(code);
        }
        if let Some(code) = self.try_update_arith(call) {
            return Some(code);
        }
        if let Some(code) = self.try_update_in_arith(call) {
            return Some(code);
        }
        None
    }

    /// A direct-threaded native call: validated like the tree
    /// evaluator's `DirectNative`; the hot core ops compile per
    /// operand shape ([`crate::vm_ops`]), the other intrinsics read
    /// registers and literals in place.
    fn compile_direct(&mut self, call: &DirectCall) -> Exec {
        if let Some(code) = self.compile_direct_fused_a(call) {
            return code;
        }
        if let Some(code) = self.compile_direct_fused_b(call) {
            return code;
        }
        self.compile_direct_plain(call)
    }

    /// Fuse `(vec (concat ...))` over all-vector parts into one
    /// parts-appending pass (see [`crate::coll::vec_concat_owned`]):
    /// no lazy seq between the concat and its realization. Mixed
    /// parts run the ordinary call (the lazy collector packs
    /// ranges and windows faster than item-by-item splicing), as
    /// does anything else (a rebound `vec`/`concat`).
    fn try_vec_concat(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([arg], Some("vec")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
            return None;
        };
        let Expr::DirectNative(inner) = arg else {
            return None;
        };
        if crate::vm_ops::core_name(inner) != Some("concat") {
            return None;
        }
        let sites = [call, inner].map(|c| crate::vm_ops::Site::new(site_of(c)));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let parts: Vec<Operand> = inner.args.iter().map(|a| self.operand(a, true)).collect();
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            let mut values: SmallVec<[Value; 4]> = SmallVec::new();
            eval_operands(ev, f, &parts, &mut values)?;
            // Every part shape walks through the same collector
            // `vec` uses (see `vec_concat_owned`): vectors splice
            // by move, nils vanish, and seqs (lazy `for` results,
            // `rest` tails, ranges) step directly with no
            // intermediate concat thunk per call.
            ev.with_native_span(span, |ev| {
                crate::coll::vec_concat_owned(ev, values).map_err(|e| ev.throw(e))
            })
        }))
    }

    /// `(vec (sort-by ...))` sorts straight into a vector: no lazy
    /// seq between the sort and its realization. Anything else (a
    /// rebound `vec`/`sort-by`) runs the ordinary call.
    fn try_vec_sort_by(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([arg], Some("vec")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
            return None;
        };
        let Expr::DirectNative(inner) = arg else {
            return None;
        };
        if crate::vm_ops::core_name(inner) != Some("sort-by") {
            return None;
        }
        let sites = [call, inner].map(|c| crate::vm_ops::Site::new(site_of(c)));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let parts: Vec<Operand> = inner.args.iter().map(|a| self.operand(a, true)).collect();
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            let mut values: SmallVec<[Value; 4]> = SmallVec::new();
            eval_operands(ev, f, &parts, &mut values)?;
            ev.with_native_span(span, |ev| {
                crate::seqs::sort_by_vector(ev, values).map_err(|e| ev.throw(e))
            })
        }))
    }

    /// Freeze-plan for inlined params: enclosing reads of `body`
    /// outside `pats`, as `(lexical, live, frozen)` triples (see
    /// [`Self::try_mapv_inline`]).
    fn frozen_enclosing(
        &mut self,
        body: &[Expr],
        pats: &[&Pattern],
        total: usize,
        base: usize,
    ) -> Vec<(usize, usize, usize)> {
        let (sbase, regs) = {
            let scope = self.scope();
            (scope.base, scope.locals.clone())
        };
        crate::vm_live::free_enclosing(body, pats, total, base)
            .into_iter()
            .filter(|lex| *lex >= sbase)
            .map(|lex| (lex, regs[lex - sbase], self.alloc()))
            .collect()
    }

    /// Point the body's enclosing reads at their frozen clones
    /// (see [`Self::try_mapv_inline`]), and back after the body.
    /// Entries are `(lexical, live, frozen)`; params bound since
    /// stay.
    fn freeze_enclosing(&mut self, frozen: &[(usize, usize, usize)]) {
        let scope = self.scope();
        let base = scope.base;
        for (lex, _, dst) in frozen {
            scope.locals[lex - base] = *dst;
        }
    }

    /// Restore the enclosing reads after [`Self::freeze_enclosing`].
    fn unfreeze_enclosing(&mut self, frozen: &[(usize, usize, usize)]) {
        let scope = self.scope();
        let base = scope.base;
        for (lex, src, _) in frozen {
            scope.locals[lex - base] = *src;
        }
    }

    /// Bind one inlined HOF parameter in the caller's frame: a
    /// plain symbol takes its register directly (like
    /// [`Self::compile_arity`]'s raw slot); a destructured
    /// pattern takes a raw register plus the unpacking step.
    /// Params bind in order, so body locals number like the
    /// fn's own (see [`crate::expr::pattern_names`]).
    fn bind_inline_param(&mut self, pat: &Pattern) -> InlineParam {
        match pat {
            Pattern::Symbol(_) => InlineParam {
                raw: self.push_local(),
                bind: None,
            },
            _ => {
                let raw = self.alloc();
                let bind = self.destructure_step(pat, raw);
                InlineParam {
                    raw,
                    bind: Some(bind),
                }
            }
        }
    }

    /// Inline `(mapv fn coll)` over a one-arg anonymous fn literal:
    /// the body runs in the caller's frame per item (no call per
    /// element), collecting into a transient. Captures freeze up
    /// front (native closure semantics); destructured params
    /// unpack per item; past the hot threshold a primed scalar
    /// program takes over through the native. Anything else
    /// (multi-arity or named fns, bodies with their own loops,
    /// fns, recur or try, a rebound `mapv`) runs the ordinary
    /// direct call.
    fn try_mapv_inline(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([f, coll], Some("mapv")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
        else {
            return None;
        };
        let Expr::Fn(fun) = f else {
            return None;
        };
        // Anonymous only: named fns analyze to `LetFn`, so the display
        // arm never fires alone — it rides the rest check's line.
        let anon = fun.display.contains("/fn--");
        let [arity] = &fun.arities[..] else {
            return None;
        };
        if !anon || arity.rest.is_some() {
            return None;
        }
        let [elem_pat] = arity.fixed.as_slice() else {
            return None;
        };
        let (inlineable, has_call) = mapv_inlineable_nested(&arity.body);
        if !inlineable {
            return None;
        }
        // Tiering exists for bodies whose general calls the scalar
        // tier may fuse and unbox; anything else walks inline at
        // zero marginal cost (the tier needs symbol params, like
        // the scalar arity itself).
        let tiered = has_call && matches!(elem_pat, Pattern::Symbol(_));
        if mapv_static_parse_shape(arity) {
            // The native answers static numeric parses in one Rust
            // loop (see `try_mapv_static_parse`): per-item inlined
            // calls would only bypass it.
            return None;
        }
        let site = crate::vm_ops::Site::new(site_of(call));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        // Capture regs first (below the operands' temps, so the
        // operands never clobber them): one per enclosing local
        // the body may read. The body reads these frozen clones,
        // never the live registers the operands may move out of
        // (native closure semantics: captures freeze at creation,
        // before the operands evaluate). Locals the body never
        // reads stay unfrozen, so operands can still move them
        // (freezing everything would pin accumulators shared and
        // force per-step path copies); locals below the scope's
        // base are captures, which never move.
        let (fbase, ftotal) = {
            let scope = self.scope();
            (scope.base + scope.locals.len(), pattern_count(elem_pat))
        };
        let frozen = self.frozen_enclosing(&arity.body, &[elem_pat], ftotal, fbase);
        // Operands compile under the enclosing liveness (moves on,
        // exactly like the native call's): the init may move an
        // accumulator out of its register, so later steps update it
        // in place instead of path-copying per item. Temps freed
        // before params bind, so nested fns inside operands keep
        // their own bases.
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        let base = self.visible();
        // Params bind at the fn's base and the body gets its own
        // last-uses (params and below stay put, temps move). The
        // enclosing locals swap to their frozen clones before the
        // params bind, so `:or` defaults (which read the visible
        // frame) see frozen values too.
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        // The tier-up kit (fn value plus tier state), compiled
        // under the freeze and before the params bind when the body
        // may tier (see try_reduce_inline).
        let tier_kit: Option<(Operand, Arc<CompiledFun>, Arc<InlineTier>)> = tiered.then(|| {
            let (fun_exec, fun) = self.compile_closure(f, fun);
            (
                Operand::Exec(fun_exec),
                fun,
                Arc::new(InlineTier::default()),
            )
        });
        let elem = self.bind_inline_param(elem_pat);
        let nlocals = self.visible() - base;
        self.scope().last = crate::vm_live::last_uses(&arity.body, base, base + nlocals);
        let was_inline_body = std::mem::replace(&mut self.in_inline_body, true);
        let body = self.compile_all(&arity.body);
        self.in_inline_body = was_inline_body;
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        let bind = elem.bind;
        let raw = elem.raw;
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let cur = input.eval(ev, f)?;
            if let Some(out) =
                inline_tier_up(ev, f, span, &tier_kit, &cur, crate::seqs::native_mapv_owned)
            {
                return out;
            }
            mapv_walk(ev, f, span, cur, raw, &bind, &body)
        }))
    }

    /// Inline `(mapv f c1 c2 ...)` over a multi-arg anonymous fn
    /// literal when every coll is a vector or a counted long
    /// range: the walk indexes them in lockstep to the shortest
    /// (no lazy map cell between the call and its realization),
    /// the body runs in the caller's frame per item. Anything
    /// else runs the ordinary call.
    fn try_mapv_multi(&mut self, call: &DirectCall) -> Option<Exec> {
        let (fun, colls, arity) = mapv_multi_shape(call)?;
        let site = crate::vm_ops::Site::new(site_of(call));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let pats: Vec<&Pattern> = arity.fixed.iter().collect();
        let total: usize = pats.iter().map(|p| pattern_count(p)).sum();
        let fbase = {
            let scope = self.scope();
            scope.base + scope.locals.len()
        };
        let frozen = self.frozen_enclosing(&arity.body, &pats, total, fbase);
        let mut ops = Vec::with_capacity(colls.len());
        for coll in colls {
            let om = self.mark();
            ops.push(self.operand(coll, true));
            self.reset(om);
        }
        let base = self.visible();
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let (fun_exec, _) = self.compile_closure(&call.args[0], fun);
        let fun_op = Operand::Exec(fun_exec);
        let mut params = Vec::with_capacity(arity.fixed.len());
        for pat in &arity.fixed {
            params.push(self.bind_inline_param(pat));
        }
        let nlocals = self.visible() - base;
        self.scope().last = crate::vm_live::last_uses(&arity.body, base, base + nlocals);
        let was_inline_body = std::mem::replace(&mut self.in_inline_body, true);
        let body = self.compile_all(&arity.body);
        self.in_inline_body = was_inline_body;
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let mut colls: SmallVec<[Value; 4]> = SmallVec::new();
            for op in &ops {
                colls.push(op.eval(ev, f)?);
            }
            if let Some(out) = mapv_multi_native(ev, f, span, &fun_op, &colls)? {
                return Ok(out);
            }
            mapv_multi_walk(ev, f, span, &colls, &params, &body)
        }))
    }

    /// Inline `(reduce fn init coll)` over a two-arg anonymous fn
    /// literal: the body runs in the caller's frame per item with
    /// the accumulator threaded through registers (no call per
    /// element). Destructured params unpack per item, like the
    /// fn's own binds. Eductions run the native (completing),
    /// and long ranges try the scalar tier first. Same shape
    /// rules as [`Self::try_mapv_inline`].
    fn try_reduce_inline(&mut self, call: &DirectCall) -> Option<Exec> {
        let ReduceInline {
            f,
            fun,
            init,
            coll,
            body: arity_body,
            acc_pat,
            elem_pat,
            tiered,
        } = reduce_inline_shape(call)?;
        let site = crate::vm_ops::Site::new(site_of(call));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        // Capture regs first, operands under the enclosing
        // liveness (moves on), params at the fn's base, body
        // over the frozen clones (see try_mapv_inline).
        let total = pattern_count(acc_pat) + pattern_count(elem_pat);
        let fbase = {
            let scope = self.scope();
            scope.base + scope.locals.len()
        };
        let frozen = self.frozen_enclosing(arity_body, &[acc_pat, elem_pat], total, fbase);
        // A `[s1 .. sn]` accumulator whose tails build the next tuple
        // keeps it in the pattern's registers (see `tuple_tails`); an
        // `n`-item literal init writes its items there too.
        let tuple = tuple_tails(acc_pat, arity_body);
        let om = self.mark();
        let acc_op = self.operand(init, true);
        self.reset(om);
        let items = self.tuple_init_items(tuple.as_ref().map(|(n, _)| *n), init);
        let om = self.mark();
        let coll_op = self.operand(coll, true);
        self.reset(om);
        let base = self.visible();
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        // The fn value for the guard paths below, compiled under
        // the freeze (its captures read the frozen regs, so it may
        // evaluate after the operands moved) and before the params
        // bind (its scope base is the enclosing count, like any
        // nested fn's). The tier state joins it only when the body
        // may tier (see try_mapv_inline).
        let (fun_exec, fun) = self.compile_closure(f, fun);
        let fun_op = Operand::Exec(fun_exec);
        let tier_kit: Option<(Arc<CompiledFun>, Arc<InlineTier>)> =
            tiered.then(|| (fun, Arc::new(InlineTier::default())));
        let acc = self.bind_inline_param(acc_pat);
        // A `[s1 .. sn]` accumulator whose tails build the next tuple
        // keeps it in the pattern's registers (see `tuple_tails`).
        let regs = tuple.as_ref().map(|(n, _)| self.last_locals(*n));
        let elem = self.bind_inline_param(elem_pat);
        let nlocals = self.visible() - base;
        let src: &[Expr] = tuple.as_ref().map_or(arity_body, |(_, b)| b);
        self.scope().last = crate::vm_live::last_uses(src, base, base + nlocals);
        let body = self.compile_recurring_to(src, regs.as_ref());
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        let acc_raw = acc.raw;
        let acc_bind = acc.bind;
        let elem_raw = elem.raw;
        let elem_bind = elem.bind;
        if let Some(regs) = regs {
            let run = TupleReduce {
                site,
                fallback,
                frozen,
                init: acc_op,
                items,
                coll: coll_op,
                fun: fun_op,
                span,
                acc: (acc_raw, acc_bind, regs),
                elem: (elem_raw, elem_bind),
                body,
            };
            return Some(Box::new(move |ev, f| run.run(ev, f)));
        }
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let acc_val = acc_op.eval(ev, f)?;
            let cur = coll_op.eval(ev, f)?;
            if let Some(out) = reduce_eduction(ev, f, span, &fun_op, &acc_val, &cur) {
                return out;
            }
            let (ranged, out) = reduce_ranged(ev, f, &fun_op, &acc_val, &cur);
            if let Some(out) = out {
                return out;
            }
            if let Some(out) =
                reduce_tier_up(ev, f, span, &tier_kit, &fun_op, &acc_val, &cur, ranged)
            {
                return out;
            }
            reduce_walk(
                ev, f, span, acc_val, cur, acc_raw, &acc_bind, elem_raw, &elem_bind, &body,
            )
        }))
    }

    /// A tuple reduce's literal init items (see [`tuple_tails`]): the
    /// operands of an `n`-item vector literal init, for the pattern's
    /// registers.
    fn tuple_init_items(&mut self, n: Option<usize>, init: &Expr) -> Option<Vec<Operand>> {
        let Expr::VecLit(items, None) = init else {
            return None;
        };
        (Some(items.len()) == n).then_some(())?;
        let om = self.mark();
        let ops: Vec<Operand> = items.iter().map(|x| self.operand(x, true)).collect();
        self.reset(om);
        Some(ops)
    }

    /// The registers of the last `n` locals bound.
    fn last_locals(&mut self, n: usize) -> Arc<[usize]> {
        let locals = &self.scope().locals;
        Arc::from(&locals[locals.len() - n..])
    }

    /// `src` compiled with its `recur`s writing `regs` (when given)
    /// instead of the enclosing target's.
    fn compile_recurring_to(&mut self, src: &[Expr], regs: Option<&Arc<[usize]>>) -> Vec<Exec> {
        let outer = regs.map(|r| std::mem::replace(&mut self.scope().recur, Arc::clone(r)));
        let body = self.compile_all(src);
        if let Some(r) = outer {
            self.scope().recur = r;
        }
        body
    }

    /// Fuse `(reduce f init (map fn coll))` over a one-arg
    /// anonymous fn literal: the walk runs the coll directly (no
    /// map thunk between the reduce and its realization), the
    /// body runs in the caller's frame per item, and the running
    /// value threads through registers. The two-arg form seeds
    /// from the first mapped item (calling `f` on empty, like the
    /// native). The `f` evaluates first and must prepare at run
    /// time (anything else runs the ordinary call, with no double
    /// evaluation: only the pure `f` read repeats). A `reduced`
    /// step stops the walk with its value, like the native. Same
    /// fn-shape rules as [`Self::try_mapv_inline`].
    fn try_reduce_fold_map(&mut self, call: &DirectCall) -> Option<Exec> {
        let (f, init, mapcoll, map, elem_pat, arity_body) = reduce_fold_map_shape(call)?;
        let site = crate::vm_ops::Site::new(site_of(call));
        let map_site = crate::vm_ops::Site::new(site_of(map));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let (fbase, ftotal) = {
            let scope = self.scope();
            (scope.base + scope.locals.len(), pattern_count(elem_pat))
        };
        let frozen = self.frozen_enclosing(arity_body, &[elem_pat], ftotal, fbase);
        let om = self.mark();
        // The `f` read never moves: the fallback re-reads it when
        // the value check fails (a moved local would read nil).
        let add_op = self.operand(f, false);
        self.reset(om);
        let om = self.mark();
        let acc_op = init.map(|init| self.operand(init, true));
        self.reset(om);
        let om = self.mark();
        let coll_op = self.operand(mapcoll, true);
        self.reset(om);
        let base = self.visible();
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let elem = self.bind_inline_param(elem_pat);
        let nlocals = self.visible() - base;
        self.scope().last = crate::vm_live::last_uses(arity_body, base, base + nlocals);
        let body = self.compile_all(arity_body);
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        let bind = elem.bind;
        let raw = elem.raw;
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) || !map_site.valid(ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let add_val = add_op.eval(ev, f)?;
            let prep = match Prepared::of(&add_val, 2) {
                Some(prep) => prep,
                _ => return fallback(ev, f),
            };
            let acc_val = match &acc_op {
                Some(op) => Some(op.eval(ev, f)?),
                None => None,
            };
            let cur = coll_op.eval(ev, f)?;
            reduce_fold_walk(
                ev, f, span, cur, acc_val, raw, &bind, &body, &prep, &add_val,
            )
        }))
    }

    /// Search `(some (fn [[a ...]] bool) coll)` with a boolean
    /// combination of comparisons over parts, outer locals,
    /// literals, and outer `(nth v k)`: entries destructure
    /// directly and the test evaluates without calls per item.
    /// Anything declined runs the ordinary call.
    fn try_some_compare(&mut self, call: &DirectCall) -> Option<Exec> {
        let base = self.visible();
        let (fun, coll, test, sites, parts) = some_compare_shape(call, base)?;
        let sites = shape_sites(&sites);
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let om = self.mark();
        let input = self.operand(coll, false);
        self.reset(om);
        let mut outers = Vec::new();
        let mut nths = Vec::new();
        let resolved = cmp_resolve(&test, &mut outers, &mut nths, self)?;
        let flat_static = some_cmp_flat(&resolved, parts);
        let (fun_op, _) = self.compile_closure(&call.args[0], fun);
        self.reset(mark);
        #[cfg(test)]
        SOME_COMPARE_FIRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            // The collection first (effect order); computed
            // forms evaluate once into `cc`, and the walk below
            // borrows it (or the frame) in place.
            let cc = input.computed(ev, f)?;
            let kk = match some_cmp_keys(ev, f, &nths)? {
                CmpKeys::Keys(kk) => kk,
                CmpKeys::Fallback => return fallback(ev, f),
                CmpKeys::Closure => {
                    let cur = input.read(f, cc.as_ref()).clone();
                    return some_cmp_closure(ev, f, span, &fun_op, cur);
                }
            };
            let cur = input.read(f, cc.as_ref());
            // Borrowed nth rows; the vectors stay in the frame.
            let mut rows: SmallVec<[CmpNth<'_>; 4]> = SmallVec::new();
            for (i, (vv, _)) in nths.iter().enumerate() {
                rows.push(CmpNth {
                    v: vv.get(f),
                    k: kk[i],
                });
            }
            // Per-call `Int` values for the static road (`None`
            // anywhere keeps the general road for every entry).
            let (ovals, nvals, ops) = match some_cmp_flats(&outers, &rows, f) {
                Some((ovals, nvals)) => (ovals, nvals, flat_static.as_ref()),
                None => (SmallVec::new(), SmallVec::new(), None),
            };
            some_cmp_walk(
                ev, f, span, cur, ops, parts, &resolved, &outers, &rows, &ovals, &nvals,
            )
        }))
    }

    /// Search `(some (fn [[k v]] (when (= (:kw v) x) k))
    /// coll)` over a map without allocating entries: the walk
    /// borrows keys and values in map order, looks the keyword up
    /// inline, and answers the first key whose value equals the
    /// hoisted local or literal. Anything else runs the ordinary
    /// call (a non-map collection, a non-map value, or a pair
    /// `=` would compare across types or through user code).
    fn try_some_map_kv(&mut self, call: &DirectCall) -> Option<Exec> {
        let base = self.visible();
        let (coll, eq, kw, x_expr) = some_map_kv_shape(call, base)?;
        let x_ip = self.in_place(x_expr)?;
        let sites: Vec<crate::vm_ops::Site> = [call, eq]
            .map(|c| crate::vm_ops::Site::new(site_of(c)))
            .into_iter()
            .collect();
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        self.reset(mark);
        let kw_val = Value::Keyword(kw);
        #[cfg(test)]
        SOME_MAP_KV_FIRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            let coll = input.eval(ev, f)?;
            let Value::Map(m) = &coll else {
                return fallback(ev, f);
            };
            let x = x_ip.get(f).clone();
            ev.with_native_span(span, |ev| match some_map_kv_walk(m, &kw_val, &x) {
                KvOut::Hit(k) => Ok(k),
                KvOut::Miss => Ok(Value::Nil),
                KvOut::Decline => fallback(ev, f),
            })
        }))
    }

    /// Map `(mapv (fn [[k v]] (str part ...)) coll)` over a map
    /// without allocating entries: the walk borrows keys and
    /// values in map order and pushes each part — the key, the
    /// value, a `(:kw v)` lookup, or a hoisted local or literal —
    /// through the same `str` builder. Anything else runs the
    /// ordinary call (a non-map collection or a non-map value
    /// under a keyword part).
    fn try_mapv_map_str(&mut self, call: &DirectCall) -> Option<Exec> {
        let (coll, str_call) = mapv_map_str_shape(call)?;
        let base = self.visible();
        let (parts, hoists, has_kw) = mapv_map_str_parts(self, &str_call.args, base)?;
        let sites: Vec<crate::vm_ops::Site> = [call, str_call]
            .map(|c| crate::vm_ops::Site::new(site_of(c)))
            .into_iter()
            .collect();
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        self.reset(mark);
        #[cfg(test)]
        MAPV_MAP_STR_FIRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            let coll = input.eval(ev, f)?;
            let Value::Map(m) = &coll else {
                return fallback(ev, f);
            };
            let hoisted: Vec<Value> = hoists.iter().map(|ip| ip.get(f).clone()).collect();
            mapv_map_str_walk(ev, f, span, &fallback, m, &parts, &hoisted, has_kw)
        }))
    }

    /// Inline `(some pred coll)` over a one-arg anonymous fn
    /// literal: the body runs in the caller's frame per item,
    /// returning the first truthy value (no call per element).
    /// Same shape rules as [`Self::try_mapv_inline`].
    fn try_some_inline(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([pred, coll], Some("some")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
        else {
            return None;
        };
        let (fun, arity) = anon_fn_arity(pred)?;
        let [elem_pat] = arity.fixed.as_slice() else {
            return None;
        };
        let (inlineable, has_call) = mapv_inlineable_strict(&arity.body);
        if !inlineable {
            return None;
        }
        let tiered = has_call && matches!(elem_pat, Pattern::Symbol(_));
        let site = crate::vm_ops::Site::new(site_of(call));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let (fbase, ftotal) = {
            let scope = self.scope();
            (scope.base + scope.locals.len(), pattern_count(elem_pat))
        };
        let frozen = self.frozen_enclosing(&arity.body, &[elem_pat], ftotal, fbase);
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        let base = self.visible();
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let tier_kit: Option<(Operand, Arc<CompiledFun>, Arc<InlineTier>)> = tiered.then(|| {
            let (fun_exec, fun) = self.compile_closure(pred, fun);
            (
                Operand::Exec(fun_exec),
                fun,
                Arc::new(InlineTier::default()),
            )
        });
        let elem = self.bind_inline_param(elem_pat);
        let nlocals = self.visible() - base;
        self.scope().last = crate::vm_live::last_uses(&arity.body, base, base + nlocals);
        let body = self.compile_all(&arity.body);
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        let bind = elem.bind;
        let raw = elem.raw;
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let cur = input.eval(ev, f)?;
            if let Some(out) =
                inline_tier_up(ev, f, span, &tier_kit, &cur, crate::seqs::native_some_owned)
            {
                return out;
            }
            some_walk(ev, f, span, cur, raw, &bind, &body)
        }))
    }

    /// Inline `(every? pred coll)` over a one-arg anonymous fn
    /// literal: the body runs in the caller's frame per item,
    /// stopping false at the first falsy value. Same shape rules
    /// as [`Self::try_some_inline`].
    fn try_every_inline(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([pred, coll], Some("every?")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
        else {
            return None;
        };
        let (fun, arity) = anon_fn_arity(pred)?;
        let [elem_pat] = arity.fixed.as_slice() else {
            return None;
        };
        let (inlineable, has_call) = mapv_inlineable_strict(&arity.body);
        if !inlineable {
            return None;
        }
        let tiered = has_call && matches!(elem_pat, Pattern::Symbol(_));
        let site = crate::vm_ops::Site::new(site_of(call));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let (fbase, ftotal) = {
            let scope = self.scope();
            (scope.base + scope.locals.len(), pattern_count(elem_pat))
        };
        let frozen = self.frozen_enclosing(&arity.body, &[elem_pat], ftotal, fbase);
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        let base = self.visible();
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let tier_kit: Option<(Operand, Arc<CompiledFun>, Arc<InlineTier>)> = tiered.then(|| {
            let (fun_exec, fun) = self.compile_closure(pred, fun);
            (
                Operand::Exec(fun_exec),
                fun,
                Arc::new(InlineTier::default()),
            )
        });
        let elem = self.bind_inline_param(elem_pat);
        let nlocals = self.visible() - base;
        self.scope().last = crate::vm_live::last_uses(&arity.body, base, base + nlocals);
        let body = self.compile_all(&arity.body);
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        let bind = elem.bind;
        let raw = elem.raw;
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let cur = input.eval(ev, f)?;
            if let Some(out) = inline_tier_up(
                ev,
                f,
                span,
                &tier_kit,
                &cur,
                crate::seqs::native_every_p_owned,
            ) {
                return out;
            }
            every_walk(ev, f, span, cur, raw, &bind, &body)
        }))
    }

    /// Inline `(count (filter (fn [x] (= x E)) coll))` with pure
    /// closed `E`: `E` evaluates once, lazily on the first item (an
    /// empty coll never evaluates it, like the source), and a char
    /// `E` counts by direct comparison. Anything else runs the
    /// count-filter road over the same value.
    fn try_count_eq(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([filtered], Some("count")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
        else {
            return None;
        };
        let filter = core_call(filtered, "filter", 2)?;
        // Two args: `core_call` pinned the arity.
        let (pred, coll) = (&filter.args[0], &filter.args[1]);
        let arity = fn_arity_shape(pred)?;
        let [elem_pat] = arity.fixed.as_slice() else {
            return None;
        };
        let total = pattern_count(elem_pat);
        let (sbase, regs) = {
            let scope = self.scope();
            (scope.base, scope.locals.clone())
        };
        let base = sbase + regs.len();
        let [eq] = arity.body.as_slice() else {
            return None;
        };
        let eq_call = core_call(eq, "=", 2)?;
        // Two args: `core_call` pinned the arity.
        let (x_expr, e_expr) = count_eq_sides(&eq_call.args[0], &eq_call.args[1], base, total)?;
        let sites = [call, filter, eq_call].map(|call| crate::vm_ops::Site::new(site_of(call)));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let frozen = self.frozen_enclosing(&arity.body, &[elem_pat], total, base);
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let elem = self.bind_inline_param(elem_pat);
        let nlocals = self.visible() - base;
        self.scope().last = crate::vm_live::last_uses(&arity.body, base, base + nlocals);
        let body = self.compile_all(&arity.body);
        let e_op = self.operand(e_expr, false);
        let x_ip = self.in_place(x_expr)?;
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        let bind = elem.bind;
        let raw = elem.raw;
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let cur = input.eval(ev, f)?;
            ev.with_native_span(span, |ev| {
                let n = count_eq_walk(ev, f, cur, raw, bind.as_ref(), &x_ip, &e_op, &body)
                    .map_err(|e| ev.throw(e))? as i64;
                Ok(Value::Int(n))
            })
        }))
    }

    /// Inline `(count (filter pred coll))` over a one-arg anonymous
    /// fn literal: the body runs in the caller's frame per item and
    /// truthy values count, with no filtered seq between. Same shape
    /// rules as [`Self::try_some_inline`]; the native road always
    /// builds the intermediate seq, so no tier-up.
    fn try_count_filter(&mut self, call: &DirectCall) -> Option<Exec> {
        let (filter, elem_pat, coll, arity_body) = count_filter_shape(call)?;
        let sites = [call, filter].map(|call| crate::vm_ops::Site::new(site_of(call)));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let (sbase, regs) = {
            let scope = self.scope();
            (scope.base, scope.locals.clone())
        };
        let base = sbase + regs.len();
        let total = pattern_count(elem_pat);
        let frozen = self.frozen_enclosing(arity_body, &[elem_pat], total, base);
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        let base = self.visible();
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let elem = self.bind_inline_param(elem_pat);
        let nlocals = self.visible() - base;
        self.scope().last = crate::vm_live::last_uses(arity_body, base, base + nlocals);
        let body = self.compile_all(arity_body);
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        let bind = elem.bind;
        let raw = elem.raw;
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let cur = input.eval(ev, f)?;
            ev.with_native_span(span, |ev| {
                Ok(Value::Int(
                    count_filter_walk(ev, f, cur, raw, bind.as_ref(), &body)
                        .map_err(|e| ev.throw(e))? as i64,
                ))
            })
        }))
    }

    /// Fuse `(update coll k f x)` over unboxed arithmetic: take
    /// the old value once, apply a native arithmetic `f` inline,
    /// and assoc back — no general call per update. A missing key,
    /// unboxed-miss operands, or a non-arithmetic `f` runs the
    /// native's own tail (general call plus assoc) on the
    /// evaluated values; a rebound `update` runs the ordinary
    /// call.
    fn try_update_arith(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([coll, k, f, x], Some("update")) =
            (call.args.as_slice(), crate::vm_ops::core_name(call))
        else {
            return None;
        };
        let site = crate::vm_ops::Site::new(site_of(call));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let m_op = self.operand(coll, true);
        let k_op = self.operand(k, true);
        let f_op = self.operand(f, true);
        let x_op = self.operand(x, true);
        self.reset(mark);
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) {
                return fallback(ev, f);
            }
            // Like `upd_native`: a computed coll evaluates first,
            // a local coll moves out last (see `Walk::update`).
            let computed_first = matches!(m_op, Operand::Exec(_));
            let mut m = if computed_first {
                m_op.eval(ev, f)?
            } else {
                Value::Nil
            };
            let k = k_op.eval(ev, f)?;
            let fv = f_op.eval(ev, f)?;
            let x = x_op.eval(ev, f)?;
            if !computed_first {
                m = m_op.eval(ev, f)?;
            }
            ev.with_native_span(span, |ev| update_arith_apply(ev, m, &k, &fv, x))
        }))
    }

    /// Fuse `(update-in coll [k ...] f)` and `(update-in coll [k ...] f
    /// x)` over a short vector-literal path (#277): the keys evaluate as
    /// operands (no path vector built or stepped), each level takes its
    /// child out of an owned parent (unique nests update in place), and
    /// a native arithmetic `f` applies inline at the leaf, else the
    /// general call. Evaluation order is the call's (see
    /// `try_update_arith`); a rebound `update-in` runs the ordinary call.
    fn try_update_in_arith(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([coll, Expr::VecLit(path, None), f, rest @ ..], Some("update-in")) =
            (call.args.as_slice(), crate::vm_ops::core_name(call))
        else {
            return None;
        };
        if path.is_empty() || path.len() > 4 || rest.len() > 1 {
            return None;
        }
        let site = crate::vm_ops::Site::new(site_of(call));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let ops = UpdateInOps {
            coll: self.operand(coll, true),
            keys: path.iter().map(|k| self.operand(k, true)).collect(),
            f: self.operand(f, true),
            x: rest.first().map(|x| self.operand(x, true)),
        };
        self.reset(mark);
        Some(Box::new(move |ev, f| {
            if !site.valid(ev) {
                return fallback(ev, f);
            }
            let (m, ks, fv, x) = ops.eval(ev, f)?;
            ev.with_native_span(span, |ev| update_in_arith_apply(ev, m, &ks, &fv, x))
        }))
    }

    /// Fuse `(count (for [i r1 j r2] ...))` over a two-level
    /// comprehension: the walk indexes both levels directly (no
    /// lazy cells between the `for` and its realization), the
    /// inner body runs in the caller's frame per item, and
    /// `:when` stages filter by the skip identity. Anything else
    /// counts the evaluated comprehension normally.
    /// Freeze-plan for a for-nest's inlined params (see
    /// `try_for_count`, `try_for_reduce`): enclosing reads of the
    /// inner body and coll outside both patterns.
    fn frozen_nest(
        &mut self,
        inner_body: &[Expr],
        outer_pat: &Pattern,
        inner_pat: &Pattern,
        inner_coll: &Expr,
    ) -> Vec<(usize, usize, usize)> {
        let (sbase, regs) = {
            let scope = self.scope();
            (scope.base, scope.locals.clone())
        };
        let base = sbase + regs.len();
        let pats = [outer_pat, inner_pat];
        let total: usize = pats.iter().map(|p| pattern_count(p)).sum();
        let mut reads = crate::vm_live::free_enclosing(inner_body, &pats, total, base);
        reads.extend(crate::vm_live::free_enclosing(
            std::slice::from_ref(inner_coll),
            &[],
            0,
            base,
        ));
        reads.sort_unstable();
        reads.dedup();
        reads
            .into_iter()
            .filter(|lex| *lex >= sbase)
            .map(|lex| (lex, regs[lex - sbase], self.alloc()))
            .collect()
    }

    fn try_for_count(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([coll], Some("count")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
            return None;
        };
        let nest = for_nest_shape(coll)?;
        let sites = nest_sites([call, nest.mapcat, nest.inner]);
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let om = self.mark();
        let for_op = self.operand(coll, true);
        self.reset(om);
        let base = self.visible();
        let frozen = self.frozen_nest(
            nest.inner_body,
            nest.outer_pat,
            nest.inner_pat,
            nest.inner_coll,
        );
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let outer = self.bind_inline_param(nest.outer_pat);
        let om = self.mark();
        let inner_coll_op = self.operand(nest.inner_coll, false);
        self.reset(om);
        let inner = self.bind_inline_param(nest.inner_pat);
        let nlocals = self.visible() - base;
        let live_body = nest_live_body(nest.inner_body, nest.outer_pat, base);
        self.scope().last = crate::vm_live::last_uses(&live_body, base, base + nlocals);
        let body = self.compile_all(nest.inner_body);
        let skip_op = nest.skip.map(|skip| self.operand(skip, true));
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let for_val = for_op.eval(ev, f)?;
            let skip_val = match &skip_op {
                Some(op) => Some(op.eval(ev, f)?),
                None => None,
            };
            let outer_walk =
                match crate::lazy::for_nest_outer(&for_val).and_then(|r1| for_input(&r1)) {
                    Some(walk) => walk,
                    None => {
                        return ev.with_native_span(span, |ev| {
                            Ok(Value::Int(
                                crate::coll::count_of(ev, &for_val).map_err(|e| ev.throw(e))?,
                            ))
                        });
                    }
                };
            for_count_walk(
                ev,
                f,
                span,
                &outer_walk,
                outer.raw,
                &outer.bind,
                &inner_coll_op,
                inner.raw,
                &inner.bind,
                &body,
                &skip_val,
            )
        }))
    }

    /// Fuse `(reduce f init (for [i r1 j r2] ...))` over a
    /// two-level comprehension: the walk indexes both levels
    /// directly, the inner body runs in the caller's frame per
    /// item, and each emitted item combines through `f` (the
    /// two-arg form seeds from the first item, like the native).
    /// Anything else reduces the evaluated comprehension
    /// normally.
    fn try_for_reduce(&mut self, call: &DirectCall) -> Option<Exec> {
        let (f, init, for_form, nest) = for_reduce_shape(call)?;
        let sites = nest_sites([call, nest.mapcat, nest.inner]);
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let om = self.mark();
        let f_op = self.operand(f, true);
        self.reset(om);
        let om = self.mark();
        let acc_op = init.map(|init| self.operand(init, true));
        self.reset(om);
        let om = self.mark();
        let for_op = self.operand(for_form, true);
        self.reset(om);
        let base = self.visible();
        let frozen = self.frozen_nest(
            nest.inner_body,
            nest.outer_pat,
            nest.inner_pat,
            nest.inner_coll,
        );
        let saved = std::mem::take(&mut self.scope().last);
        self.freeze_enclosing(&frozen);
        let outer = self.bind_inline_param(nest.outer_pat);
        let om = self.mark();
        let inner_coll_op = self.operand(nest.inner_coll, false);
        self.reset(om);
        let inner = self.bind_inline_param(nest.inner_pat);
        let nlocals = self.visible() - base;
        let live_body = nest_live_body(nest.inner_body, nest.outer_pat, base);
        self.scope().last = crate::vm_live::last_uses(&live_body, base, base + nlocals);
        let body = self.compile_all(nest.inner_body);
        let skip_op = nest.skip.map(|skip| self.operand(skip, true));
        self.unfreeze_enclosing(&frozen);
        self.scope().last = saved;
        self.reset(mark);
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            freeze_regs(f, &frozen);
            let f_val = f_op.eval(ev, f)?;
            let acc_val = eval_opt_operand(&acc_op, ev, f)?;
            let for_val = for_op.eval(ev, f)?;
            let outer_walk =
                match crate::lazy::for_nest_outer(&for_val).and_then(|r1| for_input(&r1)) {
                    Some(walk) => walk,
                    None => {
                        return for_reduce_native(ev, span, f_val, acc_val, for_val);
                    }
                };
            let skip_val = eval_opt_operand(&skip_op, ev, f)?;
            let prep = Prepared::of(&f_val, 2);
            for_reduce_walk(
                ev,
                f,
                span,
                &outer_walk,
                outer.raw,
                &outer.bind,
                &inner_coll_op,
                inner.raw,
                &inner.bind,
                &body,
                &skip_val,
                acc_val,
                &prep,
                &f_val,
            )
        }))
    }

    /// Print `(doseq [x coll] (print (str part ...)))` without the
    /// per-item closure call: the walk borrows items in order and
    /// pushes each part — the item or a hoisted local or literal —
    /// through the same `str` builder into a reused line buffer,
    /// printed line by line like the ordinary calls (same bytes,
    /// same order, same partial output on error). Anything else
    /// runs the ordinary call.
    fn try_doseq_print(&mut self, call: &DirectCall) -> Option<Exec> {
        let (coll, map, print, arg) = doseq_print_shape(call)?;
        let base = self.visible();
        let (parts, str_call) = doseq_print_parts(self, arg, base)?;
        let mut site_calls: Vec<&DirectCall> = vec![call, map, print];
        if let Some(str) = str_call {
            site_calls.push(str);
        }
        let sites = shape_sites_ref(&site_calls);
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let mark = self.mark();
        let om = self.mark();
        let input = self.operand(coll, true);
        self.reset(om);
        self.reset(mark);
        #[cfg(test)]
        DOSEQ_PRINT_FIRED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Box::new(move |ev, f| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, f);
            }
            let coll = input.eval(ev, f)?;
            let hov = doseq_hov(f, &parts);
            doseq_print_walk(ev, span, coll, &parts, &hov)
        }))
    }

    /// Fuse `(conj (disj h k) v)` over sorted sets into one
    /// removal plus one insertion (see
    /// [`crate::vm_ops::conj_disj_code`]): `h` a local or literal
    /// (moved when last-used), `k` and `v` pure. Anything else
    /// compiles the ordinary direct call.
    fn try_conj_disj(&mut self, call: &DirectCall) -> Option<Exec> {
        let (disj, h, k, v) = conj_disj_shape(call)?;
        self.in_place(h)?;
        let hp = self.operand(h, true);
        let restore = match &hp {
            Operand::Loc(Loc::Reg(r), true) => Some(*r),
            _ => None,
        };
        let k = self.pure_src(k)?;
        let v = self.pure_src(v)?;
        let sites = [call, disj].map(|c| crate::vm_ops::Site::new(site_of(c)));
        let generic = self.compile_direct_plain(call);
        Some(crate::vm_ops::conj_disj_code(
            sites, hp, k, v, restore, generic,
        ))
    }

    /// Run `(Math/pow x y)` over doubles without the static
    /// dispatch: the same `powf` the general call runs. Anything
    /// else (a rebound `__static*`, non-doubles) re-resolves and
    /// runs the ordinary call, which keeps coercions and errors.
    fn try_static_pow(&mut self, head: &Expr, args: &[Expr], span: Span) -> Option<Exec> {
        let (var, fqn, member, x, y) = static_pow_shape(head, args)?;
        let x = self.operand(x, true);
        let y = self.operand(y, true);
        let site = next_site();
        let var = var.clone();
        let fallback = self.compile_general_invoke(head, args, span);
        Some(Box::new(move |ev, f| {
            if !ev.group_valid(site, |ev| is_native_static(ev, &var)) {
                return fallback(ev, f);
            }
            let a = x.eval(ev, f)?;
            let b = y.eval(ev, f)?;
            if let (Value::Double(x), Value::Double(y)) = (&a, &b) {
                return Ok(Value::Double(crate::classemu::math_pow(*x, *y)));
            }
            let callee = ev.deref_var_cached(var.id, &var.sym);
            let mut values: SmallVec<[Value; 4]> = SmallVec::new();
            values.push(fqn.clone());
            values.push(member.clone());
            values.push(a);
            values.push(b);
            ev.invoke_args(&callee, values, span)
        }))
    }

    /// Run `(Math/abs x)` over ints and doubles without the static
    /// dispatch (wrapping, like the JVM). Anything else (a rebound
    /// `__static*`, other types) re-resolves and runs the ordinary
    /// call, which keeps overloads and errors.
    fn try_static_abs(&mut self, head: &Expr, args: &[Expr], span: Span) -> Option<Exec> {
        let (var, fqn, member, x) = static_abs_shape(head, args)?;
        let x = self.operand(x, true);
        let site = next_site();
        let var = var.clone();
        let fallback = self.compile_general_invoke(head, args, span);
        Some(Box::new(move |ev, f| {
            if !ev.group_valid(site, |ev| is_native_static(ev, &var)) {
                return fallback(ev, f);
            }
            let a = x.eval(ev, f)?;
            match &a {
                Value::Int(n) => return Ok(Value::Int(n.wrapping_abs())),
                Value::Double(x) => return Ok(Value::Double(x.abs())),
                _ => {}
            }
            let callee = ev.deref_var_cached(var.id, &var.sym);
            let mut values: SmallVec<[Value; 4]> = SmallVec::new();
            values.push(fqn.clone());
            values.push(member.clone());
            values.push(a);
            ev.invoke_args(&callee, values, span)
        }))
    }

    /// Fuse the reads of `(nth coll (peek stack))` when both operands
    /// are already available and both core vars still hold their natives.
    fn try_nth_peek(&mut self, call: &DirectCall) -> Option<Exec> {
        let ([coll, index], Some("nth")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
        else {
            return None;
        };
        let peek = core_call(index, "peek", 1)?;
        let coll = self.in_place(coll)?;
        let stack = self.in_place(&peek.args[0])?;
        let site = next_site();
        let sites = [call, peek].map(|c| crate::vm_ops::Site::new(site_of(c)));
        let fallback = self.compile_direct_plain(call);
        Some(Box::new(move |ev, frame| {
            use crate::vm_ops::{Nth, Op1, Op2, Peek};
            if ev.group_valid(site, |ev| sites_ok(&sites, ev)) {
                if let Some(value) =
                    Peek::apply(stack.get(frame)).and_then(|idx| Nth::apply(coll.get(frame), &idx))
                {
                    return Ok(value);
                }
            }
            fallback(ev, frame)
        }))
    }

    fn try_trim_vector_tail(&mut self, call: &DirectCall) -> Option<Exec> {
        let (predicate, input, calls) = trim_vector_tail_shape(call)?;
        let sites = calls.map(|call| crate::vm_ops::Site::new(site_of(call)));
        let outer_span = calls[1].span;
        let fallback = self.compile_direct_plain(call);
        let predicate = self.operand(predicate, false);
        let input = self.operand(input, false);
        Some(Box::new(move |ev, frame| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, frame);
            }
            let Value::Vector(vector) = input.read(frame, None) else {
                return fallback(ev, frame);
            };
            let vector = vector.clone();
            let predicate = predicate.eval(ev, frame)?;
            ev.with_native_span(outer_span, |ev| {
                crate::lazy::trim_vector_tail(ev, &predicate, &vector).map(Value::Vector)
            })
        }))
    }

    fn try_reduce_reversed(&mut self, call: &DirectCall) -> Option<Exec> {
        let [f, init, reverse] = call.args.as_slice() else {
            return None;
        };
        if crate::vm_ops::core_name(call) != Some("reduce") {
            return None;
        }
        let reverse = core_call(reverse, "reverse", 1)?;
        let input = &reverse.args[0];
        // These forms can evaluate without changing either native's
        // root between the operator reads.
        if !matches!(f, Expr::Fn(_) | Expr::Local(_))
            || !matches!(init, Expr::Local(_) | Expr::Literal(_))
            || !matches!(input, Expr::Local(_) | Expr::Literal(_))
        {
            return None;
        }
        let sites = [call, reverse].map(|call| crate::vm_ops::Site::new(site_of(call)));
        let span = call.span;
        let fallback = self.compile_direct_plain(call);
        let f = self.operand(f, false);
        let init = self.operand(init, true);
        let input = self.operand(input, false);
        Some(Box::new(move |ev, frame| {
            if !sites_ok(&sites, ev) {
                return fallback(ev, frame);
            }
            let Value::Vector(input) = input.read(frame, None) else {
                return fallback(ev, frame);
            };
            let input = input.clone();
            let f = f.eval(ev, frame)?;
            let init = init.eval(ev, frame)?;
            ev.with_native_span(span, |ev| {
                crate::seqs::reduce_reversed_vector(ev, &f, init, &input).map_err(|e| ev.throw(e))
            })
        }))
    }

    fn compile_direct_plain(&mut self, call: &DirectCall) -> Exec {
        if let Some(code) = self.try_get_in_literal(call) {
            return code;
        }
        if let Some(code) = self.try_assoc_in_literal(call) {
            return code;
        }
        if let Some(ctor) = crate::vm_ops::value_ctor(call) {
            let ops = self.in_place_operands(call);
            return ctor.code(site_of(call), ops);
        }
        let site = site_of(call);
        if let Some(ctor) = crate::vm_ops::update_ctor(call) {
            let ops: Vec<Operand> = call.args.iter().map(|a| self.operand(a, true)).collect();
            return crate::vm_ops::update_code(ctor, site, ops);
        }
        let ops: Vec<Operand> = call.args.iter().map(|a| self.operand(a, true)).collect();
        direct_general(site, ops)
    }

    /// A core `get-in` over a short vector-literal path (#277, see
    /// [`crate::vm_ops::get_in_literal`]).
    fn try_get_in_literal(&mut self, call: &DirectCall) -> Option<Exec> {
        if crate::vm_ops::core_name(call)? != "get-in" {
            return None;
        }
        let (coll, path, nf) = match call.args.as_slice() {
            [coll, Expr::VecLit(path, None)] => (coll, path, None),
            [coll, Expr::VecLit(path, None), nf] => (coll, path, Some(nf)),
            _ => return None,
        };
        if path.is_empty() || path.len() > 4 {
            return None;
        }
        if let (None, [row, col]) = (nf, path.as_slice()) {
            if [coll, row, col]
                .iter()
                .all(|expr| matches!(expr, Expr::Literal(_) | Expr::Local(_)))
                && !self.is_last(coll)
            {
                return Some(crate::vm_ops::get_in_pair(
                    site_of(call),
                    self.operand(coll, false),
                    self.operand(row, false),
                    self.operand(col, false),
                ));
            }
        }
        let coll = self.compile(coll);
        let keys = self.compile_all(path);
        let nf = nf.map(|e| self.compile(e));
        Some(crate::vm_ops::get_in_literal(site_of(call), coll, keys, nf))
    }

    /// A core `assoc-in` over a short vector-literal path (#277, see
    /// [`crate::vm_ops::assoc_in_literal`]).
    fn try_assoc_in_literal(&mut self, call: &DirectCall) -> Option<Exec> {
        if crate::vm_ops::core_name(call)? != "assoc-in" {
            return None;
        }
        let [coll, Expr::VecLit(path, None), val] = call.args.as_slice() else {
            return None;
        };
        if path.is_empty() || path.len() > 4 {
            return None;
        }
        if let [row, col] = path.as_slice() {
            if [row, col]
                .iter()
                .all(|expr| matches!(expr, Expr::Literal(_) | Expr::Local(_)))
            {
                // A key naming the collection's own local stays on
                // the general literal path (which secures key values
                // before the take): the pair re-reads them after it.
                // Distinct live locals never share a slot, so only
                // the same local can alias.
                let keys_alias = match coll {
                    Expr::Local(c) => [row, col]
                        .iter()
                        .any(|k| matches!(k, Expr::Local(k) if k == c)),
                    _ => false,
                };
                if !keys_alias {
                    return Some(crate::vm_ops::assoc_in_pair(
                        site_of(call),
                        self.operand(coll, true),
                        self.operand(row, false),
                        self.operand(col, false),
                        self.compile(val),
                    ));
                }
            }
        }
        let coll = self.operand(coll, true);
        let keys = self.compile_all(path);
        let val = self.compile(val);
        Some(crate::vm_ops::assoc_in_literal(
            site_of(call),
            coll,
            keys,
            val,
        ))
    }

    fn compile_vec(&mut self, elems: &[Expr], meta: Option<Map>) -> Exec {
        if elems.is_empty() {
            let empty = Value::Vector(Vector::new_sync().with_meta(meta));
            return Box::new(move |_, _| Ok(empty.clone()));
        }
        let elems = self.compile_all(elems);
        Box::new(move |ev, f| {
            let mut out = Vec::with_capacity(elems.len());
            for e in &elems {
                out.push(e(ev, f)?);
            }
            let v = Vector::from_vec(out);
            // Metadata re-mints the identity: only a literal with any.
            Ok(Value::Vector(match &meta {
                Some(m) => v.with_meta(Some(m.clone())),
                None => v,
            }))
        })
    }

    fn compile_pairs(&mut self, pairs: &[(Expr, Expr)]) -> Vec<(Exec, Exec)> {
        pairs
            .iter()
            .map(|(k, v)| (self.compile(k), self.compile(v)))
            .collect()
    }

    fn compile_map(&mut self, pairs: &[(Expr, Expr)], meta: Option<Map>) -> Exec {
        if pairs.is_empty() {
            let empty = Value::Map(clj_value::new_map().with_meta(meta));
            return Box::new(move |_, _| Ok(empty.clone()));
        }
        let pairs = self.compile_pairs(pairs);
        Box::new(move |ev, f| {
            Ok(Value::Map(
                eval_pairs(ev, f, &pairs)?.with_meta(meta.clone()),
            ))
        })
    }

    fn compile_set(&mut self, elems: &[Expr], meta: Option<Map>) -> Exec {
        if elems.is_empty() {
            let empty = Value::Set(clj_value::new_set().with_meta(meta));
            return Box::new(move |_, _| Ok(empty.clone()));
        }
        let elems = self.compile_all(elems);
        Box::new(move |ev, f| {
            let mut out = clj_value::new_set();
            for e in &elems {
                let elem = e(ev, f)?;
                let elem = crate::lazy::realize_key(ev, &elem)?;
                out = out.insert(elem);
            }
            Ok(Value::Set(out.with_meta(meta.clone())))
        })
    }

    fn compile_def(
        &mut self,
        sym: &Symbol,
        doc: Option<String>,
        init: Option<&Expr>,
        meta: Option<&[(Expr, Expr)]>,
        span: Span,
    ) -> Exec {
        let meta = meta.map(|pairs| self.compile_pairs(pairs));
        let init = init.map(|e| self.compile(e));
        let sym = sym.clone();
        Box::new(move |ev, f| {
            let id = ev.def_begin(&sym);
            let value = match &init {
                Some(init) => Some(init(ev, f)?),
                None => None,
            };
            let name_meta = match &meta {
                Some(pairs) => Some(eval_pairs(ev, f, pairs)?),
                None => sym.meta().cloned(),
            };
            Ok(ev.def_finish(id, &sym, doc.clone(), value, name_meta, span))
        })
    }
}

/// A map literal's pairs, evaluated left to right (keys realized).
fn eval_pairs(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    pairs: &[(Exec, Exec)],
) -> Result<Map, Signal> {
    let mut out = Vec::with_capacity(pairs.len());
    for (k, v) in pairs {
        let key = k(ev, f)?;
        let val = v(ev, f)?;
        let key = crate::lazy::realize_key(ev, &key)?;
        out.push((key, val));
    }
    Ok(Map::from_kvs_last_wins(out))
}

/// A compiled `try`: the body, `(class, register, handler)` per
/// `catch`, and the `finally` body.
struct TryCode {
    body: Exec,
    handlers: Vec<(String, usize, Exec)>,
    fin: Exec,
}

/// Run a `try` like the tree evaluator's: a panic unwinding through
/// the body still runs `finally`; a throw runs the first matching
/// handler (by class hierarchy) with the throwable in its register.
fn run_try(ev: &mut Evaluator, f: &mut Frame<'_>, code: &TryCode) -> Result<Value, Signal> {
    let result = match catch_unwind(AssertUnwindSafe(|| (code.body)(&mut *ev, &mut *f))) {
        Ok(result) => result,
        Err(payload) => {
            if let Err(signal @ Signal::Throw(_)) = (code.fin)(ev, f) {
                return Err(signal);
            }
            resume_unwind(payload);
        }
    };
    let thrown = match result {
        Ok(value) => {
            (code.fin)(ev, f)?;
            return Ok(value);
        }
        Err(signal) => crate::eval::try_thrown(signal).expect("recur cannot cross try"),
    };
    let handled = code
        .handlers
        .iter()
        .find(|(class, ..)| thrown.class.matches(class));
    let result = match handled {
        Some((_, r, handler)) => {
            f.regs[*r] = Value::Throwable(Arc::new(thrown));
            handler(ev, f)
        }
        None => Err(Signal::Throw(thrown)),
    };
    finish_try(ev, f, &code.fin, result)
}

/// `finally` after the handled (or rethrown) outcome: a throwing
/// `finally` masks the in-flight exception (probe29).
fn finish_try(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    fin: &Exec,
    result: Result<Value, Signal>,
) -> Result<Value, Signal> {
    match result {
        Ok(value) => {
            fin(ev, f)?;
            Ok(value)
        }
        Err(_) => match fin(ev, f) {
            Err(signal @ Signal::Throw(_)) => Err(signal),
            _ => result,
        },
    }
}

/// A one-arg `recur` (the empty signal says the register is
/// written; see `run_loop`).
fn recur1(r: usize, mut ops: Vec<Operand>) -> Exec {
    let a = ops.pop().expect("one arg");
    Box::new(move |ev, f| {
        let v = a.eval(ev, f)?;
        set_reg(&mut f.regs[r], v);
        Err(Signal::Recur(Vec::new()))
    })
}

/// A two-arg `recur` (every arg evaluates before any register is
/// written).
fn recur2([r0, r1]: [usize; 2], ops: Vec<Operand>) -> Exec {
    let [a, b] = <[Operand; 2]>::try_from(ops).ok().expect("two args");
    Box::new(move |ev, f| {
        let (va, vb) = (a.eval(ev, f)?, b.eval(ev, f)?);
        set_reg(&mut f.regs[r0], va);
        set_reg(&mut f.regs[r1], vb);
        Err(Signal::Recur(Vec::new()))
    })
}

fn recur3([r0, r1, r2]: [usize; 3], ops: Vec<Operand>) -> Exec {
    let [a, b, c] = <[Operand; 3]>::try_from(ops).ok().expect("three args");
    Box::new(move |ev, f| {
        let (va, vb, vc) = (a.eval(ev, f)?, b.eval(ev, f)?, c.eval(ev, f)?);
        set_reg(&mut f.regs[r0], va);
        set_reg(&mut f.regs[r1], vb);
        set_reg(&mut f.regs[r2], vc);
        Err(Signal::Recur(Vec::new()))
    })
}

fn recur4([r0, r1, r2, r3]: [usize; 4], ops: Vec<Operand>) -> Exec {
    let [a, b, c, d] = <[Operand; 4]>::try_from(ops).ok().expect("four args");
    Box::new(move |ev, f| {
        let (va, vb) = (a.eval(ev, f)?, b.eval(ev, f)?);
        let (vc, vd) = (c.eval(ev, f)?, d.eval(ev, f)?);
        set_reg(&mut f.regs[r0], va);
        set_reg(&mut f.regs[r1], vb);
        set_reg(&mut f.regs[r2], vc);
        set_reg(&mut f.regs[r3], vd);
        Err(Signal::Recur(Vec::new()))
    })
}

/// Any other `recur`: each value moves straight to its register
/// once every arg has evaluated (no buffer-to-iterator copy).
fn recur_n(targets: Arc<[usize]>, ops: Vec<Operand>) -> Exec {
    Box::new(move |ev, f| {
        let mut values: SmallVec<[Value; 8]> = SmallVec::new();
        for op in &ops {
            values.push(op.eval(ev, f)?);
        }
        for (r, v) in targets.iter().zip(values.iter_mut()) {
            set_reg(&mut f.regs[*r], std::mem::replace(v, Value::Nil));
        }
        Err(Signal::Recur(Vec::new()))
    })
}

/// An `and`/`or` step over the let-bound local `g`: `(let* [g a]
/// (if g b g))` answers `(a, b, true)`, `(let* [g a] (if g g b))`
/// `(a, b, false)`.
pub(crate) fn and_or_shape(expr: &Expr, g: usize) -> Option<(&Expr, &Expr, bool)> {
    let Expr::Let { bindings, body } = expr else {
        return None;
    };
    let ([(Pattern::Symbol(_), a)], [Expr::If { test, then, els }]) =
        (bindings.as_slice(), body.as_slice())
    else {
        return None;
    };
    let is_g = |e: &Expr| matches!(e, Expr::Local(i) if *i == g);
    match (is_g(test), is_g(then), is_g(els)) {
        (true, false, true) => Some((a, then, true)),
        (true, true, false) => Some((a, els, false)),
        _ => None,
    }
}

/// An `and`/`or` step at lexical slot `g` whose second arm `b` never reads `g`.
#[must_use]
pub fn and_or_test(expr: &Expr, g: usize) -> Option<(&Expr, &Expr, bool)> {
    let (a, b, is_and) = and_or_shape(expr, g)?;
    (!crate::vm_live::may_read(b, g, g + 1, g)).then_some((a, b, is_and))
}

/// One `loop` binding: the raw value's register, its init, and the
/// destructuring unpack (none for a symbol).
type LoopStep = (usize, Exec, Option<Exec>);

/// One `let` binding: a symbol's register and init, or a
/// destructuring step.
enum LetStep {
    Name(usize, Exec),
    Unpack(Exec),
}

/// A compiled `loop`.
struct LoopCode {
    steps: Vec<LoopStep>,
    targets: Arc<[usize]>,
    body: Exec,
    /// Whether any binding destructures (unpacks after each `recur`).
    unpacks: bool,
    /// The fused shape (single `if` body with a terminal `recur`
    /// in one branch), when detected.
    fused: Option<FusedLoop>,
    /// The flat shape (see [`FlatLoop`]) when the loop takes it:
    /// no destructuring loop bindings, no fused shape.
    flat: Option<FlatLoop>,
    /// The unboxed program (see [`crate::vm_scalar`]) tried first
    /// once compiled, when no unboxed-int fused program covers the
    /// loop.
    scalar: Option<LazyScalar>,
}

/// One flat-loop step: the `let`/`if`/`do` skeleton of a loop
/// body as a jump-threaded list, so an iteration pays one Rust
/// `match` dispatch per step instead of a dyn-closure call per
/// nesting level. Leaf forms stay compiled [`Exec`]s, evaluated
/// in exactly the order the closure tree evaluated them.
enum Step {
    /// Evaluate for effect, discard the value.
    Eval(Exec),
    /// A `let` name binding: evaluate into its register.
    Set(usize, Exec),
    /// A `let` destructuring step.
    Unpack(Exec),
    /// Jump to the target step when the test is falsy.
    JumpUnless(Test, usize),
    /// Jump to the target step.
    Jump(usize),
    /// A terminal `recur`: write the loop targets, restart.
    Recur(Box<[Operand]>),
    /// Evaluate and return from the loop.
    Exit(Exec),
}

/// A loop body as flat steps (see [`Step`]).
struct FlatLoop {
    steps: Box<[Step]>,
}

/// A fused loop body: test, recur operands (evaluated in order,
/// registers written after every operand), and the exit branch —
/// one Rust loop instead of a closure tree plus a signal per
/// iteration.
struct FusedLoop {
    test: Test,
    exit: Exec,
    ops: Vec<Operand>,
    recur_when_true: bool,
    /// The unboxed-int program for the same test/operands, when
    /// every piece mirrors on `i64` (see [`run_fused_int`]).
    int: Option<IntFused>,
}

/// An unboxed-int operand source.
#[derive(Clone, Copy)]
enum IntSrc {
    /// A loop variable, by position in the loop targets.
    State(usize),
    /// A loop-invariant register.
    Reg(usize),
    /// A captured local.
    Up(usize),
    /// An integer literal.
    Kst(i64),
}

/// One unboxed `recur` operand: a source, or a direct int op
/// over sources.
enum IntOperand {
    Src(IntSrc),
    One(crate::vm_ops::IntOp1, IntSrc),
    Two(crate::vm_ops::IntOp2, IntSrc, IntSrc),
}

/// An unboxed branch test over sources.
enum IntTest {
    One(crate::vm_ops::IntTest1, IntSrc),
    Two(crate::vm_ops::IntTest2, IntSrc, IntSrc),
}

/// A fused loop's unboxed-int program: while the loop state
/// stays `Int` and every site stays valid, iterations run on
/// `i64` locals with no `Value` traffic. The first miss
/// (non-`Int` state or source, an overflowing or otherwise
/// missing op, an invalid site, the exit test) writes the
/// state back boxed and hands the loop to [`run_fused`], so
/// every observable behavior comes from the ordinary road.
struct IntFused {
    test: IntTest,
    ops: Box<[IntOperand]>,
    sites: Box<[crate::vm_ops::Site]>,
}

/// Run a `loop`: bind in order (each init sees the earlier names),
/// then run the body, rewriting the raw registers (and unpacking
/// again) on every `recur`.
/// Write a tree-evaluated `recur`'s carried values into the loop
/// targets (the VM's own `recur` writes registers first and
/// carries none).
fn absorb_recur_values(code: &LoopCode, f: &mut Frame<'_>, values: Vec<Value>) {
    for (r, v) in code.targets.iter().zip(values) {
        f.regs[*r] = v;
    }
}

/// Re-unpack destructured loop bindings after a `recur` rewrote
/// their raw registers (no steps run for plain bindings).
fn run_unpacks(ev: &mut Evaluator, f: &mut Frame<'_>, code: &LoopCode) -> Result<(), Signal> {
    if code.unpacks {
        for unpack in code.steps.iter().filter_map(|(_, _, u)| u.as_ref()) {
            unpack(ev, f)?;
        }
    }
    Ok(())
}

fn run_loop(ev: &mut Evaluator, f: &mut Frame<'_>, code: &LoopCode) -> Result<Value, Signal> {
    for (r, init, unpack) in &code.steps {
        let v = init(ev, f)?;
        set_reg(&mut f.regs[*r], v);
        if let Some(unpack) = unpack {
            unpack(ev, f)?;
        }
    }
    if let Some(lazy) = &code.scalar {
        let prog = match lazy.prog.get() {
            Some(prog) => prog.as_deref(),
            None if ev.eager_tier => lazy.program(ev, &code.targets),
            None => return run_cold(ev, f, code, lazy),
        };
        if let Some(v) = crate::vm_scalar::try_run(ev, f, prog, &code.targets) {
            return Ok(v);
        }
    }
    // Unused by the roads that do not tick.
    let mut fuel = u32::MAX;
    run_boxed::<false>(ev, f, code, &mut fuel)
}

/// Run a loop whose scalar program is not compiled yet: boxed,
/// ticking toward [`HOT`] (see [`tick`]), and counting the entry
/// into the history (unless it handed over). The entry that gives
/// the history as many entries as the trip rule judges decides the
/// program now (most such loops never `recur` much: the rule turns
/// them down without a compile, and their entries stop counting).
#[inline(never)]
fn run_cold(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    lazy: &LazyScalar,
) -> Result<Value, Signal> {
    // At least one: concurrent entries may overshoot the heat.
    let start = HOT.saturating_sub(lazy.heat.load(Ordering::Relaxed)).max(1);
    let mut fuel = start;
    let out = run_boxed::<true>(ev, f, code, &mut fuel);
    // A hand-over refuels past `start` (the program counts that run).
    if fuel <= start {
        lazy.heat.fetch_add(start - fuel, Ordering::Relaxed);
        if lazy.entries.fetch_add(1, Ordering::Relaxed) + 1 >= crate::vm_scalar::JUDGE_AFTER {
            lazy.program(ev, &code.targets);
        }
    }
    out
}

/// A loop's boxed roads (after the bindings, the scalar program
/// declined or not yet compiled). While the program is not compiled
/// (`TICK`), the flat and fused ones tick `fuel` at each plain
/// `recur` (see [`tick`]); a loop that has neither destructures, and
/// has no scalar program.
fn run_boxed<const TICK: bool>(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    fuel: &mut u32,
) -> Result<Value, Signal> {
    if let Some(flat) = &code.flat {
        return run_flat::<TICK>(ev, f, code, flat, fuel);
    }
    if let Some(fused) = &code.fused {
        if let Some(int) = &fused.int {
            return run_fused_int(ev, f, code, fused, int);
        }
        return run_fused::<TICK>(ev, f, code, fused, fuel);
    }
    loop {
        match (code.body)(ev, f) {
            // The VM's own `recur` wrote the registers already.
            Err(Signal::Recur(values)) if values.is_empty() => {}
            // A tree-evaluated one carries the values.
            Err(Signal::Recur(values)) => absorb_recur_values(code, f, values),
            other => return other,
        }
        run_unpacks(ev, f, code)?;
    }
}

/// What a ticking road does at an iteration boundary (see [`tick`]).
enum Turn {
    /// Run the next iteration, still ticking.
    Go,
    /// The scalar program ran the loop out.
    Done(Value),
    /// Run the rest boxed without ticking (from where a miss of the
    /// program left the state).
    Cool,
}

/// A ticking road's iteration boundary (the loop state is all in the
/// target registers, as at entry): the one that spends the loop's
/// fuel compiles its scalar program and hands the rest of the loop
/// to it.
#[inline(always)]
fn tick(ev: &mut Evaluator, f: &mut Frame<'_>, code: &LoopCode, fuel: &mut u32) -> Turn {
    *fuel -= 1;
    if *fuel != 0 {
        return Turn::Go;
    }
    hand_over(ev, f, code, fuel).map_or(Turn::Cool, Turn::Done)
}

/// Compile the loop's program and run the rest of the loop on it
/// (`fuel` refills past any entry's, the sign of a hand-over).
#[cold]
#[inline(never)]
fn hand_over(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    fuel: &mut u32,
) -> Option<Value> {
    *fuel = u32::MAX;
    let prog = code.scalar.as_ref()?.program(ev, &code.targets);
    crate::vm_scalar::try_run(ev, f, prog, &code.targets)
}

/// A discarded evaluation's next step (see [`run_flat`]).
fn discard_value(v: Result<Value, Signal>, pc: usize) -> Result<usize, Signal> {
    v.map(|_| pc + 1)
}

/// A branch test's next step: fall through or jump.
fn branch_target(t: Result<bool, Signal>, pc: usize, target: usize) -> Result<usize, Signal> {
    t.map(|b| if b { pc + 1 } else { target })
}

/// A `recur` write's next step: back to the first.
fn restart(r: Result<(), Signal>) -> Result<usize, Signal> {
    r.map(|()| 0)
}

/// A flat `Set` step: evaluate into its register, next step on.
fn flat_set(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    r: usize,
    e: &Exec,
    pc: usize,
) -> Result<usize, Signal> {
    let v = e(ev, f)?;
    set_reg(&mut f.regs[r], v);
    Ok(pc + 1)
}

/// Run a flat loop body: step dispatch in one Rust loop (a
/// separate step function cost more than the closure call it
/// replaced). A `Recur` signal from an opaque leaf (a VM `recur`
/// inside a compiled subform, or a tree-evaluated one carrying
/// values) restarts at the first step, like [`run_loop`].
fn run_flat<const TICK: bool>(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    flat: &FlatLoop,
    fuel: &mut u32,
) -> Result<Value, Signal> {
    let mut pc = 0usize;
    loop {
        let flow = match &flat.steps[pc] {
            Step::Eval(e) | Step::Unpack(e) => discard_value(e(ev, f), pc),
            Step::Set(r, e) => flat_set(ev, f, *r, e, pc),
            Step::JumpUnless(test, target) => branch_target(test(ev, f), pc, *target),
            Step::Jump(target) => Ok(*target),
            Step::Recur(ops) => restart(write_recur_ops(ev, f, &code.targets, ops)),
            Step::Exit(e) => match e(ev, f) {
                Ok(v) => return Ok(v),
                Err(s) => Err(s),
            },
        };
        match flow {
            Ok(next) => pc = next,
            Err(Signal::Recur(values)) => {
                absorb_recur_values(code, f, values);
                pc = 0;
            }
            Err(s) => return Err(s),
        }
        // (The check stays out of the plain road: a ticking arm there
        // cost a dozen instructions per `recur`.)
        if TICK {
            if let Some(out) = flat_turn(ev, f, code, flat, pc, fuel) {
                return out;
            }
        }
    }
}

/// A ticking flat road after a step: at an iteration boundary (only
/// a restart lands on the first step; jumps go forward), see
/// [`tick`]. `Some` ends this road (the program ran the loop out, or
/// the rest of the loop runs on the plain road).
fn flat_turn(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    flat: &FlatLoop,
    pc: usize,
    fuel: &mut u32,
) -> Option<Result<Value, Signal>> {
    if pc != 0 {
        return None;
    }
    match tick(ev, f, code, fuel) {
        Turn::Go => None,
        Turn::Done(v) => Some(Ok(v)),
        Turn::Cool => Some(run_flat::<false>(ev, f, code, flat, fuel)),
    }
}

/// Point the not-yet-targeted jump step at `at` to the
/// current end of the step list.
fn patch_jump(steps: &mut [Step], at: usize) {
    let target = steps.len();
    if let Step::JumpUnless(_, t) | Step::Jump(t) = &mut steps[at] {
        *t = target;
    }
}

/// A literal `nil` form (its compile allocates nothing, so a
/// flat emitter may skip it without disturbing allocation).
fn is_nil_literal(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Value::Nil))
}

/// The args of a bare terminal `recur` with the loop's arity.
fn terminal_recur(e: &Expr, arity: usize) -> Option<&Vec<Expr>> {
    match e {
        Expr::Recur(args) if args.len() == arity => Some(args),
        _ => None,
    }
}

fn fill_local(e: &Expr) -> Option<usize> {
    match e {
        Expr::Local(i) => Some(*i),
        _ => None,
    }
}

/// `(nth LOCAL key)`: the collection form, the key, and the call.
fn fill_nth_call(e: &Expr) -> Option<(&Expr, &Expr, &DirectCall)> {
    let c = core_call(e, "nth", 2)?;
    if matches!(c.args[0], Expr::Local(_)) {
        Some((&c.args[0], &c.args[1], c))
    } else {
        None
    }
}

/// `(let [g A] (if g g B))` (an `or`'s expansion, or the same shape
/// written out): the operands and `g`'s index.
fn fill_or_shape(e: &Expr) -> Option<(&Expr, &Expr, usize)> {
    let Expr::Let { bindings, body } = e else {
        return None;
    };
    let [(Pattern::Symbol(_), a)] = bindings.as_slice() else {
        return None;
    };
    let [b] = body.as_slice() else {
        return None;
    };
    let Expr::If { test, then, els } = b else {
        return None;
    };
    let g = fill_local(test)?;
    if fill_local(then)? != g {
        return None;
    }
    Some((a, els, g))
}

/// A plain vector pattern of `n` symbol elements (no rest, no
/// as): the destructured loop/reduce params.
fn pat_vec_syms(vp: &VecPattern, n: usize) -> Option<()> {
    if vp.rest.is_some() || vp.as_sym.is_some() || vp.fixed.len() != n {
        return None;
    }
    if !vp.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_))) {
        return None;
    }
    Some(())
}

/// A some-compare operand: a destructure part, an outer local, a
/// literal, or `(nth v k)` over outer locals.
enum CmpOperand<'e> {
    Part(usize),
    Outer(&'e Expr),
    Lit(Value),
    Nth(&'e Expr, &'e Expr),
}

/// A some-compare test: boolean combinations over comparisons.
enum CmpTest<'e> {
    And(Vec<CmpTest<'e>>),
    Or(Vec<CmpTest<'e>>),
    Not(Box<CmpTest<'e>>),
    Cmp {
        op: &'e str,
        a: CmpOperand<'e>,
        b: CmpOperand<'e>,
    },
}

/// A some-compare operand: params resolve to parts, anything else
/// must avoid them.
fn cmp_operand<'e>(e: &'e Expr, base: usize, parts: usize) -> Option<CmpOperand<'e>> {
    if let Expr::Local(idx) = e {
        if *idx >= base && *idx < base + parts {
            return Some(CmpOperand::Part(idx - base));
        }
        return Some(CmpOperand::Outer(e));
    }
    if let Expr::Literal(v) = e {
        return Some(CmpOperand::Lit(v.clone()));
    }
    let (v, k, _) = fill_nth_call(e)?;
    // `v` is a local: `fill_nth_call` only matches those.
    if matches!(v, Expr::Local(idx) if *idx >= base && *idx < base + parts) {
        return None;
    }
    if !cmp_key_pure(k, base, parts) {
        return None;
    }
    Some(CmpOperand::Nth(v, k))
}

/// A some-compare nth key: a local, a literal, or `(inc`/`dec`
/// over one) outside the params — pure, so it evaluates once.
fn cmp_key_pure(e: &Expr, base: usize, parts: usize) -> bool {
    match e {
        Expr::Local(idx) => *idx < base || *idx >= base + parts,
        Expr::Literal(_) => true,
        _ => {
            let Some(call) = core_call(e, "inc", 1).or_else(|| core_call(e, "dec", 1)) else {
                return false;
            };
            call.args.len() == 1 && cmp_key_pure(&call.args[0], base, parts)
        }
    }
}

/// Fused some-compare sites compiled (test-only firing witness).
#[cfg(test)]
static SOME_COMPARE_FIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Some-compare int-walk items evaluated (test-only witness).
#[cfg(test)]
static SOME_COMPARE_INT_ITEMS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Fused map-kv some sites compiled (test-only firing witness).
#[cfg(test)]
static SOME_MAP_KV_FIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Fused map-str mapv sites compiled (test-only firing witness).
#[cfg(test)]
static MAPV_MAP_STR_FIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Fused doseq-print loops compiled (test-only firing witness).
#[cfg(test)]
static DOSEQ_PRINT_FIRED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A some-compare `and`'s expansion: `(let [g a] (if g b g))` in
/// either branch order is handled by the caller chaining; this
/// matches one level.
fn cmp_and_shape(e: &Expr) -> Option<(&Expr, &Expr)> {
    let Expr::Let { bindings, body } = e else {
        return None;
    };
    let [(Pattern::Symbol(_), a)] = bindings.as_slice() else {
        return None;
    };
    let [b] = body.as_slice() else {
        return None;
    };
    let Expr::If { test, then, els } = b else {
        return None;
    };
    let g = fill_local(test)?;
    if fill_local(then) == Some(g) {
        return None;
    }
    if fill_local(els)? != g {
        return None;
    }
    Some((a, then))
}

/// A some-compare test: comparisons over parts, outer locals,
/// literals, and outer `(nth v k)`, combined with `and`/`or`/`not`.
/// Every direct call joins `sites`.
fn cmp_test<'e>(
    e: &'e Expr,
    base: usize,
    parts: usize,
    sites: &mut Vec<Arc<DirectCall>>,
) -> Option<CmpTest<'e>> {
    if let Some(call) = core_call(e, "not", 1) {
        sites.push(site_of(call));
        // `core_call` pinned one arg.
        let x = &call.args[0];
        return Some(CmpTest::Not(Box::new(cmp_test(x, base, parts, sites)?)));
    }
    if let Some((a, b, g)) = fill_or_shape(e) {
        // `(or A g)` and `(and A g)` expand identically; decline.
        if fill_local(b) == Some(g) {
            return None;
        }
        return Some(CmpTest::Or(vec![
            cmp_test(a, base, parts, sites)?,
            cmp_test(b, base, parts, sites)?,
        ]));
    }
    if let Some((a, b)) = cmp_and_shape(e) {
        return Some(CmpTest::And(vec![
            cmp_test(a, base, parts, sites)?,
            cmp_test(b, base, parts, sites)?,
        ]));
    }
    let call = core_call(e, "=", 2)
        .or_else(|| core_call(e, "not=", 2))
        .or_else(|| core_call(e, "<", 2))
        .or_else(|| core_call(e, ">", 2))
        .or_else(|| core_call(e, "<=", 2))
        .or_else(|| core_call(e, ">=", 2))?;
    sites.push(site_of(call));
    // `core_call` pinned two args.
    let (a, b) = (&call.args[0], &call.args[1]);
    let op = crate::vm_ops::core_name(call)?;
    Some(CmpTest::Cmp {
        op,
        a: cmp_operand(a, base, parts)?,
        b: cmp_operand(b, base, parts)?,
    })
}

/// A resolved some-compare operand: a part, an outer read, a
/// literal, or a validated `(nth v k)` row.
enum CmpOpnd {
    Part(usize),
    Outer(usize),
    Lit(Value),
    Nth(usize),
}

/// A resolved some-compare test.
enum CmpT {
    And(Vec<CmpT>),
    Or(Vec<CmpT>),
    Not(Box<CmpT>),
    Cmp { op: CmpKind, a: CmpOpnd, b: CmpOpnd },
}

/// An `Int`-only some-compare operand: an entry part, a
/// per-call outer or `nth` value, or an `Int` literal. The
/// skeleton compiles once; each call fills the per-call slots.
#[derive(Clone, Copy)]
enum CmpSlot {
    Part(usize),
    Outer(usize),
    Nth(usize),
    Imm(i64),
}

/// A flattened `Int`-only test: postfix ops with jump targets for
/// short-circuiting.
struct CmpFlat {
    ops: Vec<CmpFlatOp>,
}

/// One flattened op: a comparison pushing its result, a jump on the
/// top of stack, or a negation.
enum CmpFlatOp {
    Cmp { op: CmpKind, a: CmpSlot, b: CmpSlot },
    JumpIfFalse(usize),
    JumpIfTrue(usize),
    Not,
}

/// Flatten one `and`/`or` junction's arms with short-circuit
/// jumps to the shared end.
fn cmp_flatten_junction(
    arms: &[CmpT],
    ops: &mut Vec<CmpFlatOp>,
    depth: usize,
    is_and: bool,
) -> Option<()> {
    let mut jumps = Vec::with_capacity(arms.len());
    for (k, a) in arms.iter().enumerate() {
        cmp_flatten(a, ops, depth + 1)?;
        if k + 1 < arms.len() {
            jumps.push(ops.len());
            if is_and {
                ops.push(CmpFlatOp::JumpIfFalse(0));
            } else {
                ops.push(CmpFlatOp::JumpIfTrue(0));
            }
        }
    }
    let end = ops.len();
    for j in jumps {
        ops[j] = if is_and {
            CmpFlatOp::JumpIfFalse(end)
        } else {
            CmpFlatOp::JumpIfTrue(end)
        };
    }
    Some(())
}

/// Flatten a resolved test to postfix ops (`None` past the
/// evaluator's stack depth, or for a non-`Int` literal, which
/// keeps the general road).
fn cmp_flatten(t: &CmpT, ops: &mut Vec<CmpFlatOp>, depth: usize) -> Option<()> {
    if depth > 32 {
        return None;
    }
    match t {
        CmpT::And(arms) => cmp_flatten_junction(arms, ops, depth, true)?,
        CmpT::Or(arms) => cmp_flatten_junction(arms, ops, depth, false)?,
        CmpT::Not(x) => {
            cmp_flatten(x, ops, depth + 1)?;
            ops.push(CmpFlatOp::Not);
        }
        CmpT::Cmp { op, a, b } => ops.push(CmpFlatOp::Cmp {
            op: *op,
            a: cmp_slot(a)?,
            b: cmp_slot(b)?,
        }),
    }
    Some(())
}

/// One resolved operand as a per-call slot.
fn cmp_slot(o: &CmpOpnd) -> Option<CmpSlot> {
    match o {
        CmpOpnd::Part(i) => Some(CmpSlot::Part(*i)),
        CmpOpnd::Outer(i) => Some(CmpSlot::Outer(*i)),
        CmpOpnd::Lit(Value::Int(n)) => Some(CmpSlot::Imm(*n)),
        CmpOpnd::Lit(_) => None,
        CmpOpnd::Nth(i) => Some(CmpSlot::Nth(*i)),
    }
}

/// One slot's value: parts read on demand through `memo` (a
/// short-circuiting test skips the parts it never compares).
fn cmp_slot_val(
    o: &CmpSlot,
    entry: &Vector,
    memo: &mut [Option<i64>; 8],
    ovals: &[i64],
    nvals: &[i64],
) -> Option<i64> {
    match o {
        CmpSlot::Part(i) => {
            if let Some(n) = memo[*i] {
                return Some(n);
            }
            let n = entry.get_int(*i)?;
            memo[*i] = Some(n);
            Some(n)
        }
        CmpSlot::Outer(i) => Some(ovals[*i]),
        CmpSlot::Nth(i) => Some(nvals[*i]),
        CmpSlot::Imm(n) => Some(*n),
    }
}

/// Evaluate flattened ops over an entry row (`None`: a needed
/// part is not an `Int` — the caller runs the general road).
/// No recursion, no allocation.
fn cmp_flat_eval_static(
    t: &CmpFlat,
    entry: &Vector,
    memo: &mut [Option<i64>; 8],
    ovals: &[i64],
    nvals: &[i64],
) -> Option<bool> {
    let mut stack = [false; 64];
    let mut top = 0;
    let mut pc = 0;
    while pc < t.ops.len() {
        match &t.ops[pc] {
            CmpFlatOp::Cmp { op, a, b } => {
                let x = cmp_slot_val(a, entry, memo, ovals, nvals)?;
                let y = cmp_slot_val(b, entry, memo, ovals, nvals)?;
                stack[top] = cmp_apply_int(*op, x, y);
                top += 1;
                pc += 1;
            }
            CmpFlatOp::JumpIfFalse(tgt) => {
                if !stack[top - 1] {
                    pc = *tgt;
                } else {
                    top -= 1;
                    pc += 1;
                }
            }
            CmpFlatOp::JumpIfTrue(tgt) => {
                if stack[top - 1] {
                    pc = *tgt;
                } else {
                    top -= 1;
                    pc += 1;
                }
            }
            CmpFlatOp::Not => {
                stack[top - 1] = !stack[top - 1];
                pc += 1;
            }
        }
    }
    Some(stack[0])
}

/// A some-compare comparison operator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum CmpKind {
    Eq,
    Ne,
    Lt,
    Gt,
    Lte,
    Gte,
}

/// One validated `(nth v k)` row: the borrowed vector or string
/// and the coerced index. Frame-owned, so the walk borrows it.
struct CmpNth<'f> {
    v: &'f Value,
    k: i32,
}

/// A comparable some (see `try_some_compare`): `(some
/// (fn [[a ...]] test) coll)` with a vector pattern and a
/// resolvable test. Returns the collection, the test, the
/// sites, and the part count.
#[allow(clippy::type_complexity)]
fn some_compare_shape<'e>(
    call: &'e DirectCall,
    base: usize,
) -> Option<(
    &'e FunExpr,
    &'e Expr,
    CmpTest<'e>,
    Vec<Arc<DirectCall>>,
    usize,
)> {
    let ([pred, coll], Some("some")) = (call.args.as_slice(), crate::vm_ops::core_name(call))
    else {
        return None;
    };
    let Expr::Fn(fun) = pred else {
        return None;
    };
    // Anonymous only: named fns analyze to `LetFn`, so the display
    // arm never fires alone — it rides the rest check's line.
    let anon = fun.display.contains("/fn--");
    let [arity] = &fun.arities[..] else {
        return None;
    };
    if !anon || arity.rest.is_some() {
        return None;
    }
    let [elem_pat] = arity.fixed.as_slice() else {
        return None;
    };
    let Pattern::Vec(vp) = elem_pat else {
        return None;
    };
    if vp.rest.is_some() || vp.as_sym.is_some() {
        return None;
    }
    if !vp.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_))) {
        return None;
    }
    let parts = vp.fixed.len();
    if parts == 0 {
        return None;
    }
    let [body] = arity.body.as_slice() else {
        return None;
    };
    let mut sites: Vec<Arc<DirectCall>> = Vec::new();
    let test = cmp_test(body, base, parts, &mut sites)?;
    sites.push(site_of(call));
    Some((fun, coll, test, sites, parts))
}

/// One `try_some_compare` nth-key set: the keys, a plain
/// fallback, or the closure road (a failing computed key
/// replays the ordinary call).
enum CmpKeys {
    Keys(SmallVec<[i32; 4]>),
    Fallback,
    Closure,
}

/// Resolve `try_some_compare` nth keys (effect order: after
/// the collection).
fn some_cmp_keys(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    nths: &[(crate::vm_ops::InPlace, CmpNthKey)],
) -> Result<CmpKeys, Signal> {
    let mut kk: SmallVec<[i32; 4]> = SmallVec::new();
    for (_, key) in nths {
        let kv: Value;
        let kv_ref = match key {
            CmpNthKey::Read(ip) => ip.get(f),
            CmpNthKey::Lit(v) => v,
            CmpNthKey::Exec(op) => match op.eval(ev, f) {
                Ok(v) => {
                    kv = v;
                    &kv
                }
                Err(_) => return Ok(CmpKeys::Closure),
            },
        };
        let Ok(k) = crate::core::nth_index(kv_ref) else {
            return Ok(CmpKeys::Fallback);
        };
        kk.push(k);
    }
    Ok(CmpKeys::Keys(kk))
}

/// The `try_some_compare` `Int`-road skeleton, compiled once
/// (each call only fills its per-call slots).
fn some_cmp_flat(resolved: &CmpT, parts: usize) -> Option<CmpFlat> {
    if parts > 8 {
        return None;
    }
    let mut ops = Vec::new();
    cmp_flatten(resolved, &mut ops, 0).map(|()| CmpFlat { ops })
}

/// One `try_some_compare` closure road: the ordinary call
/// through the compiled closure on the evaluated collection.
fn some_cmp_closure(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    span: Span,
    fun_op: &Exec,
    cur: Value,
) -> Result<Value, Signal> {
    let f_val = fun_op(ev, f)?;
    ev.with_native_span(span, |ev| {
        crate::seqs::native_some_owned(ev, smallvec::SmallVec::from_vec(vec![f_val, cur]))
            .map_err(|e| ev.throw(e))
    })
}

/// `try_some_compare` per-call `Int` values for the static
/// road (`None` anywhere keeps the general road for every
/// entry).
#[allow(clippy::type_complexity)]
fn some_cmp_flats(
    outers: &[crate::vm_ops::InPlace],
    rows: &[CmpNth],
    f: &Frame<'_>,
) -> Option<(SmallVec<[i64; 8]>, SmallVec<[i64; 8]>)> {
    let mut ovals: SmallVec<[i64; 8]> = SmallVec::new();
    for ip in outers {
        match ip.get(f) {
            Value::Int(n) => ovals.push(*n),
            _ => return None,
        }
    }
    let mut nvals: SmallVec<[i64; 8]> = SmallVec::new();
    for row in rows {
        match row.v {
            Value::Vector(v) => {
                nvals.push(usize::try_from(row.k).ok().and_then(|i| v.get_int(i))?);
            }
            _ => return None,
        }
    }
    Some((ovals, nvals))
}

/// One `try_some_compare` general entry: destructure and test
/// without calls per item.
#[allow(clippy::too_many_arguments)]
fn some_cmp_general(
    ev: &mut Evaluator,
    f: &Frame<'_>,
    entry: &Value,
    parts: usize,
    ps: &mut Vec<Value>,
    resolved: &CmpT,
    outers: &[crate::vm_ops::InPlace],
    rows: &[CmpNth],
) -> Result<bool, crate::error::NativeError> {
    cmp_parts(ev, entry, parts, ps)?;
    cmp_test_eval(ev, f, resolved, ps, outers, rows)
}

/// One `try_some_compare` entry: the static road when it
/// decides, else the general road.
#[allow(clippy::too_many_arguments)]
fn some_cmp_entry(
    ev: &mut Evaluator,
    f: &Frame<'_>,
    entry: &Value,
    ops: Option<&CmpFlat>,
    parts: usize,
    pmemo: &mut [Option<i64>; 8],
    ovals: &[i64],
    nvals: &[i64],
    ps: &mut Vec<Value>,
    resolved: &CmpT,
    outers: &[crate::vm_ops::InPlace],
    rows: &[CmpNth],
) -> Result<bool, crate::error::NativeError> {
    if let Some(t) = ops {
        #[cfg(test)]
        SOME_COMPARE_INT_ITEMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(hit) = cmp_entry_static(t, entry, parts, pmemo, ovals, nvals) {
            return Ok(hit);
        }
    }
    some_cmp_general(ev, f, entry, parts, ps, resolved, outers, rows)
}

/// A `try_some_compare` map walk: entries direct, like the
/// native (an early hit never builds the rest).
#[allow(clippy::too_many_arguments)]
fn some_cmp_map(
    ev: &mut Evaluator,
    f: &Frame<'_>,
    m: &Map,
    ops: Option<&CmpFlat>,
    parts: usize,
    pmemo: &mut [Option<i64>; 8],
    ovals: &[i64],
    nvals: &[i64],
    ps: &mut Vec<Value>,
    resolved: &CmpT,
    outers: &[crate::vm_ops::InPlace],
    rows: &[CmpNth],
) -> Result<bool, Signal> {
    for (key, value) in m.iter() {
        let entry = clj_value::map_entry(key.clone(), value.clone());
        if some_cmp_entry(
            ev, f, &entry, ops, parts, pmemo, ovals, nvals, ps, resolved, outers, rows,
        )
        .map_err(|e| ev.throw(e))?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A `try_some_compare` vector walk: entries borrow in place
/// (no iterator clones).
#[allow(clippy::too_many_arguments)]
fn some_cmp_vec(
    ev: &mut Evaluator,
    f: &Frame<'_>,
    v: &Vector,
    ops: Option<&CmpFlat>,
    parts: usize,
    pmemo: &mut [Option<i64>; 8],
    ovals: &[i64],
    nvals: &[i64],
    ps: &mut Vec<Value>,
    resolved: &CmpT,
    outers: &[crate::vm_ops::InPlace],
    rows: &[CmpNth],
) -> Result<bool, Signal> {
    let mut found = false;
    let len = v.len();
    let mut i = 0;
    while i < len && !found {
        // `i < len`, so the read always lands: the `Option` only
        // threads the entry error outward.
        v.read_at(i, |entry| {
            Some(
                some_cmp_entry(
                    ev, f, entry, ops, parts, pmemo, ovals, nvals, ps, resolved, outers, rows,
                )
                .map(|hit| {
                    found = hit;
                }),
            )
        })
        .map(|r| r.map_err(|e| ev.throw(e)))
        .transpose()?;
        i += 1;
    }
    Ok(found)
}

/// A `try_some_compare` seq walk: step until the first hit.
#[allow(clippy::too_many_arguments)]
fn some_cmp_seq(
    ev: &mut Evaluator,
    f: &Frame<'_>,
    cur: Value,
    ops: Option<&CmpFlat>,
    parts: usize,
    pmemo: &mut [Option<i64>; 8],
    ovals: &[i64],
    nvals: &[i64],
    ps: &mut Vec<Value>,
    resolved: &CmpT,
    outers: &[crate::vm_ops::InPlace],
    rows: &[CmpNth],
) -> Result<bool, Signal> {
    use crate::seqs::{Walk, walk_seq};
    let mut found = false;
    walk_seq(ev, cur, |ev, head| {
        if let Some(t) = ops {
            #[cfg(test)]
            SOME_COMPARE_INT_ITEMS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if let Some(hit) = cmp_entry_static(t, head, parts, pmemo, ovals, nvals) {
                if hit {
                    found = true;
                    return Ok(Walk::Stop);
                }
                return Ok(Walk::Continue);
            }
        }
        if some_cmp_general(ev, f, head, parts, ps, resolved, outers, rows)? {
            found = true;
            return Ok(Walk::Stop);
        }
        Ok(Walk::Continue)
    })
    .map_err(|e| ev.throw(e))?;
    Ok(found)
}

/// One `try_some_compare` walk: maps direct, vectors indexed,
/// seqs stepped.
#[allow(clippy::too_many_arguments)]
fn some_cmp_walk(
    ev: &mut Evaluator,
    f: &Frame<'_>,
    span: Span,
    cur: &Value,
    ops: Option<&CmpFlat>,
    parts: usize,
    resolved: &CmpT,
    outers: &[crate::vm_ops::InPlace],
    rows: &[CmpNth],
    ovals: &[i64],
    nvals: &[i64],
) -> Result<Value, Signal> {
    ev.with_native_span(span, |ev| {
        let mut ps = Vec::with_capacity(parts);
        let mut pmemo: [Option<i64>; 8] = [None; 8];
        let found = if let Value::Map(m) = cur {
            some_cmp_map(
                ev, f, m, ops, parts, &mut pmemo, ovals, nvals, &mut ps, resolved, outers, rows,
            )?
        } else if let Value::Vector(v) = cur {
            some_cmp_vec(
                ev, f, v, ops, parts, &mut pmemo, ovals, nvals, &mut ps, resolved, outers, rows,
            )?
        } else {
            let owned = cur.clone();
            some_cmp_seq(
                ev, f, owned, ops, parts, &mut pmemo, ovals, nvals, &mut ps, resolved, outers, rows,
            )?
        };
        Ok(if found { Value::Bool(true) } else { Value::Nil })
    })
}

/// One some-compare operator name as a comparison kind.
fn cmp_kind(op: &str) -> Option<CmpKind> {
    match op {
        "=" => Some(CmpKind::Eq),
        "not=" => Some(CmpKind::Ne),
        "<" => Some(CmpKind::Lt),
        ">" => Some(CmpKind::Gt),
        "<=" => Some(CmpKind::Lte),
        ">=" => Some(CmpKind::Gte),
        _ => None,
    }
}

/// Resolve `and`/`or` arms, collecting outer reads and nth rows.
fn cmp_resolve_arms(
    arms: &[CmpTest],
    outers: &mut Vec<crate::vm_ops::InPlace>,
    nths: &mut Vec<(crate::vm_ops::InPlace, CmpNthKey)>,
    compiler: &mut Compiler,
) -> Option<Vec<CmpT>> {
    arms.iter()
        .map(|a| cmp_resolve(a, outers, nths, compiler))
        .collect::<Option<Vec<_>>>()
}

/// Resolve a some-compare test, collecting outer reads and nth
/// rows. Returns the test with the row count.
fn cmp_resolve(
    t: &CmpTest,
    outers: &mut Vec<crate::vm_ops::InPlace>,
    nths: &mut Vec<(crate::vm_ops::InPlace, CmpNthKey)>,
    compiler: &mut Compiler,
) -> Option<CmpT> {
    match t {
        CmpTest::And(arms) => Some(CmpT::And(cmp_resolve_arms(arms, outers, nths, compiler)?)),
        CmpTest::Or(arms) => Some(CmpT::Or(cmp_resolve_arms(arms, outers, nths, compiler)?)),
        CmpTest::Not(x) => Some(CmpT::Not(Box::new(cmp_resolve(x, outers, nths, compiler)?))),
        CmpTest::Cmp { op, a, b, .. } => Some(CmpT::Cmp {
            op: cmp_kind(op)?,
            a: cmp_operand_resolve(a, outers, nths, compiler)?,
            b: cmp_operand_resolve(b, outers, nths, compiler)?,
        }),
    }
}

/// A some-compare nth key: an outer read, a literal, or a pure
/// computed form.
enum CmpNthKey {
    Read(crate::vm_ops::InPlace),
    Lit(Value),
    Exec(Operand),
}

/// Resolve one operand, collecting reads and rows.
fn cmp_operand_resolve(
    e: &CmpOperand,
    outers: &mut Vec<crate::vm_ops::InPlace>,
    nths: &mut Vec<(crate::vm_ops::InPlace, CmpNthKey)>,
    compiler: &mut Compiler,
) -> Option<CmpOpnd> {
    match e {
        CmpOperand::Part(i) => Some(CmpOpnd::Part(*i)),
        CmpOperand::Outer(x) => {
            let pos = outers.len();
            outers.push(compiler.in_place(x)?);
            Some(CmpOpnd::Outer(pos))
        }
        CmpOperand::Lit(v) => Some(CmpOpnd::Lit(v.clone())),
        CmpOperand::Nth(v, k) => {
            let vv = compiler.in_place(v)?;
            let kk = match k {
                Expr::Literal(v) => CmpNthKey::Lit(v.clone()),
                Expr::Local(_) => CmpNthKey::Read(compiler.in_place(k)?),
                _ => CmpNthKey::Exec(compiler.operand(k, false)),
            };
            let pos = nths.len();
            nths.push((vv, kk));
            Some(CmpOpnd::Nth(pos))
        }
    }
}

/// One some-compare comparison: `Int`s compare directly, anything
/// else runs the generic equality or ordering.
/// One `cmp_apply` integer comparison, without boxing.
fn cmp_apply_int(op: CmpKind, x: i64, y: i64) -> bool {
    match op {
        CmpKind::Eq => x == y,
        CmpKind::Ne => x != y,
        CmpKind::Lt => x < y,
        CmpKind::Gt => x > y,
        CmpKind::Lte => x <= y,
        CmpKind::Gte => x >= y,
    }
}

fn cmp_apply(
    ev: &mut Evaluator,
    op: CmpKind,
    a: &Value,
    b: &Value,
) -> Result<bool, crate::error::NativeError> {
    use crate::ns::signal_to_native;
    use std::cmp::Ordering;
    if let (Value::Int(x), Value::Int(y)) = (a, b) {
        return Ok(cmp_apply_int(op, *x, *y));
    }
    match op {
        CmpKind::Eq => crate::lazy::equiv_vals(ev, a, b).map_err(signal_to_native),
        CmpKind::Ne => Ok(!crate::lazy::equiv_vals(ev, a, b).map_err(signal_to_native)?),
        CmpKind::Lt => Ok(crate::core::jvm_compare(a, b)? == Ordering::Less),
        CmpKind::Gt => Ok(crate::core::jvm_compare(a, b)? == Ordering::Greater),
        CmpKind::Lte => Ok(matches!(
            crate::core::jvm_compare(a, b)?,
            Ordering::Less | Ordering::Equal
        )),
        CmpKind::Gte => Ok(matches!(
            crate::core::jvm_compare(a, b)?,
            Ordering::Greater | Ordering::Equal
        )),
    }
}

/// One resolved operand's value: parts, outer reads, and
/// literals borrow; `nth` rows read directly.
fn cmp_operand_eval<'a>(
    ev: &mut Evaluator,
    f: &'a Frame<'_>,
    o: &'a CmpOpnd,
    parts: &'a [Value],
    outers: &'a [crate::vm_ops::InPlace],
    nths: &'a [CmpNth],
) -> Result<std::borrow::Cow<'a, Value>, crate::error::NativeError> {
    use std::borrow::Cow;
    match o {
        CmpOpnd::Part(i) => Ok(Cow::Borrowed(&parts[*i])),
        CmpOpnd::Outer(i) => Ok(Cow::Borrowed(outers[*i].get(f))),
        CmpOpnd::Lit(v) => Ok(Cow::Borrowed(v)),
        CmpOpnd::Nth(p) => {
            let row = &nths[*p];
            match row.v {
                Value::Vector(v) => match usize::try_from(row.k).ok().and_then(|i| v.get(i)) {
                    Some(x) => Ok(Cow::Owned(x)),
                    None => Err(crate::error::NativeError::new(
                        ThrowClass::IndexOutOfBoundsException,
                        String::new(),
                    )),
                },
                Value::Str(s) => Ok(Cow::Owned(crate::coll::nth_str(s, row.k, None)?)),
                _ => Ok(Cow::Owned(crate::coll::native_nth(
                    ev,
                    &[row.v.clone(), Value::Int(row.k as i64)],
                )?)),
            }
        }
    }
}

/// Evaluate a resolved test over an entry's parts.
fn cmp_test_eval(
    ev: &mut Evaluator,
    f: &Frame<'_>,
    t: &CmpT,
    parts: &[Value],
    outers: &[crate::vm_ops::InPlace],
    nths: &[CmpNth<'_>],
) -> Result<bool, crate::error::NativeError> {
    match t {
        CmpT::And(arms) => {
            for a in arms {
                if !cmp_test_eval(ev, f, a, parts, outers, nths)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        CmpT::Or(arms) => {
            for a in arms {
                if cmp_test_eval(ev, f, a, parts, outers, nths)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        CmpT::Not(x) => Ok(!cmp_test_eval(ev, f, x, parts, outers, nths)?),
        CmpT::Cmp { op, a, b } => {
            let av = cmp_operand_eval(ev, f, a, parts, outers, nths)?;
            let bv = cmp_operand_eval(ev, f, b, parts, outers, nths)?;
            cmp_apply(ev, *op, &av, &bv)
        }
    }
}

/// One entry on the `Int` road (`None`: not a long-enough
/// vector row, too many parts for the memo, or a needed part
/// is not an `Int` — the caller runs the general road).
fn cmp_entry_static(
    t: &CmpFlat,
    entry: &Value,
    parts: usize,
    memo: &mut [Option<i64>; 8],
    ovals: &[i64],
    nvals: &[i64],
) -> Option<bool> {
    if parts > 8 {
        return None;
    }
    let Value::Vector(v) = entry else {
        return None;
    };
    if v.len() < parts {
        return None;
    }
    memo[..parts].fill(None);
    cmp_flat_eval_static(t, v, memo, ovals, nvals)
}

/// Destructure one some-compare entry into `out`, throwing like
/// the native `nth` chain.
fn cmp_parts(
    ev: &mut Evaluator,
    entry: &Value,
    parts: usize,
    out: &mut Vec<Value>,
) -> Result<(), crate::error::NativeError> {
    out.clear();
    if let Value::Vector(v) = entry {
        for j in 0..parts {
            match v.get(j) {
                Some(x) => out.push(x),
                None => {
                    return Err(crate::error::NativeError::new(
                        ThrowClass::IndexOutOfBoundsException,
                        String::new(),
                    ));
                }
            }
        }
        return Ok(());
    }
    for j in 0..parts {
        out.push(crate::coll::native_nth(
            ev,
            &[entry.clone(), Value::Int(j as i64)],
        )?);
    }
    Ok(())
}

/// Evaluate a `recur`'s operands (in order) and write the target
/// registers only after every operand has evaluated — the same
/// order `recur1..4`/`recur_n` keep.
fn write_recur_ops(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    t: &[usize],
    ops: &[Operand],
) -> Result<(), Signal> {
    match ops {
        [a] => write_ops1(ev, f, t, a),
        [a, b] => write_ops2(ev, f, t, a, b),
        [a, b, c] => write_ops3(ev, f, t, a, b, c),
        [a, b, c, d] => write_ops4(ev, f, t, a, b, c, d),
        ops => write_ops_n(ev, f, t, ops),
    }
}

fn write_ops1(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    t: &[usize],
    a: &Operand,
) -> Result<(), Signal> {
    let v = a.eval(ev, f)?;
    set_reg(&mut f.regs[t[0]], v);
    Ok(())
}

fn write_ops2(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    t: &[usize],
    a: &Operand,
    b: &Operand,
) -> Result<(), Signal> {
    let (va, vb) = (a.eval(ev, f)?, b.eval(ev, f)?);
    set_reg(&mut f.regs[t[0]], va);
    set_reg(&mut f.regs[t[1]], vb);
    Ok(())
}

fn write_ops3(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    t: &[usize],
    a: &Operand,
    b: &Operand,
    c: &Operand,
) -> Result<(), Signal> {
    let (va, vb, vc) = (a.eval(ev, f)?, b.eval(ev, f)?, c.eval(ev, f)?);
    set_reg(&mut f.regs[t[0]], va);
    set_reg(&mut f.regs[t[1]], vb);
    set_reg(&mut f.regs[t[2]], vc);
    Ok(())
}

fn write_ops4(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    t: &[usize],
    a: &Operand,
    b: &Operand,
    c: &Operand,
    d: &Operand,
) -> Result<(), Signal> {
    let (va, vb, vc, vd) = (
        a.eval(ev, f)?,
        b.eval(ev, f)?,
        c.eval(ev, f)?,
        d.eval(ev, f)?,
    );
    set_reg(&mut f.regs[t[0]], va);
    set_reg(&mut f.regs[t[1]], vb);
    set_reg(&mut f.regs[t[2]], vc);
    set_reg(&mut f.regs[t[3]], vd);
    Ok(())
}

fn write_ops_n(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    t: &[usize],
    ops: &[Operand],
) -> Result<(), Signal> {
    let mut values: SmallVec<[Value; 8]> = SmallVec::new();
    for op in ops {
        values.push(op.eval(ev, f)?);
    }
    for (r, v) in t.iter().zip(values) {
        set_reg(&mut f.regs[*r], v);
    }
    Ok(())
}

/// Run a fused loop body in one Rust loop (no `Recur` signal
/// per iteration): `fused_once`'s `None` continues, its value
/// ends the loop, and a `Recur` signal from an opaque leaf is
/// absorbed like [`run_loop`]'s.
fn run_fused<const TICK: bool>(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    fused: &FusedLoop,
    fuel: &mut u32,
) -> Result<Value, Signal> {
    loop {
        match fused_once(ev, f, code, fused) {
            Ok(Some(v)) => return Ok(v),
            // A plain `recur` (no unpacks: a ticking loop binds symbols).
            Ok(None) if TICK => match tick(ev, f, code, fuel) {
                Turn::Go => {}
                Turn::Done(v) => return Ok(v),
                Turn::Cool => return run_fused::<false>(ev, f, code, fused, fuel),
            },
            Ok(None) => {}
            Err(Signal::Recur(values)) => absorb_recur_values(code, f, values),
            Err(s) => return Err(s),
        }
        run_unpacks(ev, f, code)?;
    }
}

/// One fused iteration: the exit branch's value, or `None` after
/// a `recur` wrote the target registers.
fn fused_once(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    fused: &FusedLoop,
) -> Result<Option<Value>, Signal> {
    if (fused.test)(ev, f)? != fused.recur_when_true {
        return (fused.exit)(ev, f).map(Some);
    }
    write_recur_ops(ev, f, &code.targets, &fused.ops)?;
    Ok(None)
}

/// An unboxed source's value (`None` for a non-`Int` read: the
/// stretch deopts).
#[inline(always)]
fn int_src_value(src: &IntSrc, f: &Frame<'_>, state: &[i64]) -> Option<i64> {
    let v = match src {
        IntSrc::State(p) => return Some(state[*p]),
        IntSrc::Reg(r) => &f.regs[*r],
        IntSrc::Up(u) => &f.up[*u],
        IntSrc::Kst(n) => return Some(*n),
    };
    match v {
        Value::Int(n) => Some(*n),
        _ => None,
    }
}

/// The unboxed test's verdict (`None` deopts).
#[inline(always)]
fn int_test_value(test: &IntTest, f: &Frame<'_>, state: &[i64]) -> Option<bool> {
    match test {
        IntTest::One(op, a) => Some(op.test(int_src_value(a, f, state)?)),
        IntTest::Two(op, a, b) => {
            Some(op.test(int_src_value(a, f, state)?, int_src_value(b, f, state)?))
        }
    }
}

/// The next unboxed state (every operand read from the current
/// state first, like the boxed write-after-all; `next` is
/// pre-sized to the state; `false` deopts).
#[inline(always)]
fn int_next_state(int: &IntFused, f: &Frame<'_>, state: &[i64], next: &mut [i64]) -> bool {
    for (slot, op) in next.iter_mut().zip(&int.ops) {
        let v = match op {
            IntOperand::Src(a) => int_src_value(a, f, state),
            IntOperand::One(op, a) => int_src_value(a, f, state).and_then(|x| op.apply(x)),
            IntOperand::Two(op, a, b) => {
                match (int_src_value(a, f, state), int_src_value(b, f, state)) {
                    (Some(x), Some(y)) => op.apply(x, y),
                    _ => None,
                }
            }
        };
        match v {
            Some(v) => *slot = v,
            None => return false,
        }
    }
    true
}

/// Whether every site of the program still validates, checking
/// under a fresh snapshot (the sentinel start forces the first
/// stretch's validation through here).
#[inline(always)]
fn int_sites_ok(ev: &mut Evaluator, int: &IntFused, snap: &mut (u64, u64)) -> bool {
    if ev.direct_snapshot() == *snap {
        return true;
    }
    let ok = sites_ok(&int.sites, ev);
    *snap = ev.direct_snapshot();
    ok
}

/// The unboxed stretch of a fused loop (see [`IntFused`]): runs
/// plain iterations on `i64` locals and deopts to [`run_fused`]
/// with the state written back at the first miss or exit. The
/// iteration that deopts has run nothing observable (the test
/// and operands are pure int reads), so the boxed road re-runs
/// it whole.
fn run_fused_int(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    code: &LoopCode,
    fused: &FusedLoop,
    int: &IntFused,
) -> Result<Value, Signal> {
    // No scalar program to hand over to (see `run_loop`).
    let mut fuel = u32::MAX;
    let mut cur_buf: SmallVec<[i64; 8]> = SmallVec::new();
    for r in code.targets.iter() {
        match f.regs[*r] {
            Value::Int(n) => cur_buf.push(n),
            _ => return run_fused::<false>(ev, f, code, fused, &mut fuel),
        }
    }
    let mut snap = (u64::MAX, u64::MAX);
    let mut nxt_buf: SmallVec<[i64; 8]> = SmallVec::new();
    nxt_buf.resize(cur_buf.len(), 0);
    // Ping-pong the two buffers (a per-iteration copy of the
    // state would dominate the stretch it saves).
    let mut flipped = false;
    loop {
        let (state, next): (&[i64], &mut [i64]) = if flipped {
            (&nxt_buf, &mut cur_buf)
        } else {
            (&cur_buf, &mut nxt_buf)
        };
        if !int_sites_ok(ev, int, &mut snap) {
            break;
        }
        match int_test_value(&int.test, f, state) {
            Some(t) if t == fused.recur_when_true => {}
            _ => break,
        }
        if !int_next_state(int, f, state, next) {
            break;
        }
        flipped = !flipped;
    }
    let state: &[i64] = if flipped { &nxt_buf } else { &cur_buf };
    for (r, v) in code.targets.iter().zip(state) {
        set_reg(&mut f.regs[*r], Value::Int(*v));
    }
    run_fused::<false>(ev, f, code, fused, &mut fuel)
}

/// A tree-evaluator frame holding `locs`' values at their lexical
/// indexes.
fn frame_env(f: &Frame<'_>, locs: &[Loc]) -> Env {
    if locs.is_empty() {
        Env::new()
    } else {
        Env::new().extend(locs.iter().map(|l| f.get(*l).clone()).collect())
    }
}

/// `case*`'s dispatch shape.
struct CaseShape {
    shift: i32,
    mask: i32,
    skip: Vec<i32>,
    test: CaseTest,
}

/// A constant-message throwable (a fresh identity per evaluation).
fn new_throwable(ev: &mut Evaluator, class: ThrowClass, message: &Arc<str>) -> Value {
    Value::Throwable(Arc::new(Throwable {
        id: ev.next_id(),
        class,
        message: Some(Arc::clone(message)),
        data: None,
        cause: None,
    }))
}

/// Clone with the scalar kinds inline (no call into the clone glue).
#[inline(always)]
pub(crate) fn clone_value(v: &Value) -> Value {
    match v {
        Value::Int(n) => Value::Int(*n),
        Value::Nil => Value::Nil,
        Value::Bool(b) => Value::Bool(*b),
        other => other.clone(),
    }
}

/// Overwrite a register, skipping the drop glue for scalars.
#[inline(always)]
fn set_reg(slot: &mut Value, v: Value) {
    let old = std::mem::replace(slot, v);
    if matches!(
        old,
        Value::Int(_) | Value::Nil | Value::Bool(_) | Value::Char(_) | Value::Double(_)
    ) {
        std::mem::forget(old);
    }
}

fn konst(v: Value) -> Exec {
    Box::new(move |_, _| Ok(v.clone()))
}

/// A last-use read: the value moves out (the register is dead).
fn take_local(r: usize) -> Exec {
    Box::new(move |_, f| Ok(std::mem::replace(&mut f.regs[r], Value::Nil)))
}

pub(crate) fn local(loc: Loc) -> Exec {
    match loc {
        Loc::Reg(r) => Box::new(move |_, f| Ok(clone_value(&f.regs[r]))),
        Loc::Up(u) => Box::new(move |_, f| Ok(f.up[u].clone())),
        Loc::Rec(j) => Box::new(move |_, f| Ok(f.rec[j].clone())),
    }
}

/// The next VM cache site (process-wide numbering: every
/// evaluator indexes its own cache by it).
pub(crate) fn next_site() -> usize {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn global(var: Var) -> Exec {
    let site = next_site();
    Box::new(move |ev, _| Ok(ev.site_global(site, &var)))
}

/// A direct-call argument: literals and locals read in place (no
/// clone for the `Int` fast paths).
pub(crate) enum Operand {
    Const(Value),
    /// A local; `true` marks a last-use register read, which moves
    /// out on evaluation.
    Loc(Loc, bool),
    Exec(Exec),
}

impl Operand {
    /// A computed operand's value (`None` for in-place operands).
    pub(crate) fn computed(
        &self,
        ev: &mut Evaluator,
        f: &mut Frame<'_>,
    ) -> Result<Option<Value>, Signal> {
        match self {
            Operand::Exec(e) => e(ev, f).map(Some),
            _ => Ok(None),
        }
    }

    /// The operand in place (`computed` holds an `Exec`'s value).
    pub(crate) fn read<'v>(&'v self, f: &'v Frame<'_>, computed: Option<&'v Value>) -> &'v Value {
        match self {
            Operand::Const(v) => v,
            Operand::Loc(l, _) => f.get(*l),
            Operand::Exec(_) => computed.expect("computed operands are evaluated first"),
        }
    }

    #[inline]
    pub(crate) fn eval(&self, ev: &mut Evaluator, f: &mut Frame<'_>) -> Result<Value, Signal> {
        match self {
            Operand::Const(v) => Ok(v.clone()),
            Operand::Loc(Loc::Reg(r), true) => Ok(std::mem::replace(&mut f.regs[*r], Value::Nil)),
            Operand::Loc(l, _) => Ok(clone_value(f.get(*l))),
            Operand::Exec(e) => e(ev, f),
        }
    }
}

fn eval_operands(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    ops: &[Operand],
    out: &mut SmallVec<[Value; 4]>,
) -> Result<(), Signal> {
    for op in ops {
        out.push(op.eval(ev, f)?);
    }
    Ok(())
}

/// The slow road (validation miss): re-resolve the head and invoke
/// generally, like the tree evaluator's `invoke_direct_slow`.
fn direct_slow(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    site: &DirectCall,
    ops: &[Operand],
) -> Result<Value, Signal> {
    let callee = ev.deref_var_cached(site.var.id, &site.var.sym);
    let mut values: SmallVec<[Value; 4]> = SmallVec::new();
    eval_operands(ev, f, ops, &mut values)?;
    call_value(ev, &callee, &mut values, site.span)
}

fn direct_general(site: Arc<DirectCall>, ops: Vec<Operand>) -> Exec {
    let sid = next_site();
    Box::new(move |ev, f| {
        if !ev.site_direct_valid(sid, &site) {
            return direct_slow(ev, f, &site, &ops);
        }
        let mut values: SmallVec<[Value; 4]> = SmallVec::new();
        eval_operands(ev, f, &ops, &mut values)?;
        ev.call_direct_values(&site, &mut values)
    })
}

/// The direct call `e` makes to `clojure.core/<name>` with `argc`
/// arguments.
fn core_call<'e>(e: &'e Expr, name: &str, argc: usize) -> Option<&'e DirectCall> {
    match e {
        Expr::DirectNative(call)
            if call.args.len() == argc && crate::vm_ops::core_name(call) == Some(name) =>
        {
            Some(call)
        }
        _ => None,
    }
}

fn deque_method_shape<'a>(
    head: &'a Expr,
    args: &'a [Expr],
) -> Option<(
    &'a Var,
    crate::emucoll::DequeMember,
    &'a Expr,
    Option<&'a Expr>,
)> {
    let Expr::Global(var) = head else {
        return None;
    };
    if var.sym.namespace() != Some("clojure.core") || var.sym.name() != "__meth*" {
        return None;
    }
    let [
        Expr::Quote(Value::Str(name)) | Expr::Literal(Value::Str(name)),
        receiver,
        rest @ ..,
    ] = args
    else {
        return None;
    };
    let member = crate::emucoll::DequeMember::from_name(name, rest.len())?;
    Some((var, member, receiver, rest.first()))
}

fn is_method_dispatch(eval: &mut Evaluator, var: &Var) -> bool {
    let root = eval.deref_var_cached(var.id, &var.sym);
    crate::ext::as_native(&root).is_some_and(|native| {
        matches!(native.func, crate::ext::NativeTarget::Ptr(f)
            if std::ptr::fn_addr_eq(f, crate::types::native_meth as crate::ns::NativeFnPtr))
    })
}

/// A suffix trim expressed as two reversals. The callable and input
/// reads must leave the four native sites' evaluation order intact.
fn trim_vector_tail_shape(call: &DirectCall) -> Option<(&Expr, &Expr, [&DirectCall; 4])> {
    let ([arg], Some("vec")) = (call.args.as_slice(), crate::vm_ops::core_name(call)) else {
        return None;
    };
    let outer = core_call(arg, "reverse", 1)?;
    let drop = core_call(&outer.args[0], "drop-while", 2)?;
    let inner = core_call(&drop.args[1], "reverse", 1)?;
    let predicate = &drop.args[0];
    let input = &inner.args[0];
    (matches!(predicate, Expr::Local(_) | Expr::Literal(_) | Expr::Fn(_))
        && matches!(input, Expr::Local(_) | Expr::Literal(_)))
    .then_some((predicate, input, [call, outer, drop, inner]))
}

/// `(assoc! t k (conj (nth t k) x))`'s parts: the transient local,
/// the key, the appended form, and the `conj` and `nth` calls.
type AssocConj<'e> = (&'e Expr, &'e Expr, &'e Expr, &'e DirectCall, &'e DirectCall);

/// The fused transient update's shape (see
/// `Compiler::try_assoc_conj`): one local `t` and the same key (a
/// local or `Int` literal) in both places.
fn assoc_conj_shape(call: &DirectCall) -> Option<AssocConj<'_>> {
    let ([t, k, upd], Some("assoc!")) = (&call.args[..], crate::vm_ops::core_name(call)) else {
        return None;
    };
    let conj = core_call(upd, "conj", 2)?;
    let nth = core_call(&conj.args[0], "nth", 2)?;
    let same_t = matches!((t, &nth.args[0]), (Expr::Local(a), Expr::Local(b)) if a == b);
    let same_k = match (k, &nth.args[1]) {
        (Expr::Local(a), Expr::Local(b)) => a == b,
        (Expr::Literal(Value::Int(a)), Expr::Literal(Value::Int(b))) => a == b,
        _ => false,
    };
    (same_t && same_k).then_some((t, k, &conj.args[1], conj, nth))
}

/// `(conj (disj h k) v)`'s parts: the inner `disj` call and the
/// set, key, and value forms (`None` for any other shape).
fn conj_disj_shape(call: &DirectCall) -> Option<(&DirectCall, &Expr, &Expr, &Expr)> {
    let ([inner, v], Some("conj")) = (&call.args[..], crate::vm_ops::core_name(call)) else {
        return None;
    };
    let Expr::DirectNative(disj) = inner else {
        return None;
    };
    let ([h, k], Some("disj")) = (&disj.args[..], crate::vm_ops::core_name(disj)) else {
        return None;
    };
    Some((disj, h, k, v))
}

/// Whether the arity is the native static-parser shape (a
/// single `__static*` numeric parse over a symbol param): the
/// native answers those in one Rust loop (see
/// [`crate::classemu::try_mapv_static_parse`]).
fn mapv_static_parse_shape(arity: &Arity) -> bool {
    if !matches!(arity.fixed.as_slice(), [Pattern::Symbol(_)]) {
        return false;
    }
    let [Expr::Invoke { head, args, .. }] = arity.body.as_slice() else {
        return false;
    };
    let Expr::Global(var) = head.as_ref() else {
        return false;
    };
    if var.sym.namespace() != Some("clojure.core") || var.sym.name() != "__static*" {
        return false;
    }
    let [
        Expr::Quote(Value::Str(class)),
        Expr::Quote(Value::Str(method)),
        Expr::Local(_),
    ] = args.as_slice()
    else {
        return false;
    };
    matches!(
        (class.as_ref(), method.as_ref()),
        ("java.lang.Long", "parseLong")
            | ("java.lang.Integer", "parseInt")
            | ("java.lang.Double", "parseDouble")
    )
}

/// Whether a `mapv` fn body inlines into the caller's frame (see
/// `Compiler::try_mapv_inline`): no new numbering (`fn`, `loop`
/// and friends rebind locals the inline scope does not model),
/// no `recur` (it would target the wrong loop) and no `try`
/// (unwinding through the fused loop is untested). Anything
/// unlisted falls back rather than risk a miscompile. Also
/// reports a call anywhere under the body — a general `Invoke`
/// or an analyzer-inlined `InlineCall` (the scalar tier-up
/// signal: only fused callees beat the boxed walk).
fn mapv_inlineable(body: &[Expr], nested: bool) -> (bool, bool) {
    body.iter()
        .map(|e| mapv_inlineable_one(e, nested))
        .fold(ok(), both)
}

/// [`mapv_inlineable`] declining any nested fn (the historical
/// gate for most builders).
fn mapv_inlineable_strict(body: &[Expr]) -> (bool, bool) {
    mapv_inlineable(body, false)
}

/// [`mapv_inlineable`] over bodies with nested fns (each must
/// inline recursively): mapv builders compile nested fusible
/// shapes inline, other nested fns as ordinary closures.
fn mapv_inlineable_nested(body: &[Expr]) -> (bool, bool) {
    mapv_inlineable(body, true)
}

/// Combine two [`mapv_inlineable`] answers.
fn both((a_ok, a_inv): (bool, bool), (b_ok, b_inv): (bool, bool)) -> (bool, bool) {
    (a_ok && b_ok, a_inv || b_inv)
}

/// [`mapv_inlineable`]'s identity.
fn ok() -> (bool, bool) {
    (true, false)
}

/// [`mapv_inlineable_one`] over atoms and fns: `None` for any
/// other form.
fn mapv_inl_atom(e: &Expr, nested: bool) -> Option<(bool, bool)> {
    match e {
        Expr::Recur(_)
        | Expr::Loop { .. }
        | Expr::BoundFn { .. }
        | Expr::LetFn { .. }
        | Expr::Try { .. }
        | Expr::Def { .. }
        | Expr::DefMacro { .. }
        | Expr::Ns { .. }
        | Expr::Declare { .. } => Some((false, false)),
        Expr::Fn(fun) if nested => {
            // A nested fn whose every body inlines (checked
            // recursively, to any depth): the builders compile it
            // inline when its shape fuses, else as an ordinary
            // closure value per item (slower but correct, like an
            // unfused loop). Calls propagate (tiering sees them).
            Some(
                fun.arities
                    .iter()
                    .map(|a| mapv_inlineable(&a.body, true))
                    .fold(ok(), both),
            )
        }
        Expr::Fn(_) => Some((false, false)),
        Expr::Literal(_)
        | Expr::Quote(_)
        | Expr::VarRef(_)
        | Expr::Global(_)
        | Expr::Local(_)
        | Expr::NewThrowable { .. } => Some(ok()),
        _ => None,
    }
}

/// [`mapv_inlineable_one`] over sequencing forms: `None` for any
/// other form.
fn mapv_inl_seq(e: &Expr, nested: bool) -> Option<(bool, bool)> {
    match e {
        Expr::If { test, then, els } => Some(both(
            mapv_inlineable_one(test, nested),
            both(
                mapv_inlineable_one(then, nested),
                mapv_inlineable_one(els, nested),
            ),
        )),
        Expr::Do(body) => Some(mapv_inlineable(body, nested)),
        Expr::Let { bindings, body } => Some(both(
            bindings
                .iter()
                .map(|(_, init)| mapv_inlineable_one(init, nested))
                .fold(ok(), both),
            mapv_inlineable(body, nested),
        )),
        Expr::Throw(inner) => Some(mapv_inlineable_one(inner, nested)),
        Expr::Set { val, .. } => Some(mapv_inlineable_one(val, nested)),
        _ => None,
    }
}

/// [`mapv_inlineable_one`] over binding forms: `None` for any
/// other form.
fn mapv_inl_bind(e: &Expr, nested: bool) -> Option<(bool, bool)> {
    match e {
        Expr::Binding { pairs, body } | Expr::WithRedefs { pairs, body } => Some(both(
            pairs
                .iter()
                .map(|(_, init)| mapv_inlineable_one(init, nested))
                .fold(ok(), both),
            mapv_inlineable(body, nested),
        )),
        Expr::WithBindings { map, body } => Some(both(
            mapv_inlineable_one(map, nested),
            mapv_inlineable(body, nested),
        )),
        Expr::Assert { test, message, .. } => Some(both(
            mapv_inlineable_one(test, nested),
            message
                .as_ref()
                .map(|m| mapv_inlineable_one(m, nested))
                .unwrap_or_else(ok),
        )),
        Expr::Time { expr } => Some(mapv_inlineable_one(expr, nested)),
        Expr::WithOutStr { body, .. } => Some(mapv_inlineable(body, nested)),
        _ => None,
    }
}

/// [`mapv_inlineable_one`] over context forms: `None` for any
/// other form.
fn mapv_inl_ctx(e: &Expr, nested: bool) -> Option<(bool, bool)> {
    match e {
        Expr::WithInStr { s, body, .. } => Some(both(
            mapv_inlineable_one(s, nested),
            mapv_inlineable(body, nested),
        )),
        Expr::LazySeqStar { body } => Some(mapv_inlineable(body, nested)),
        Expr::DelayStar { body, .. } => Some(mapv_inlineable(body, nested)),
        Expr::Locking { lockee, body } => Some(both(
            mapv_inlineable_one(lockee, nested),
            mapv_inlineable(body, nested),
        )),
        Expr::Sync { body } | Expr::Io { body } => Some(mapv_inlineable(body, nested)),
        Expr::CaseStar {
            expr,
            default,
            cases,
            ..
        } => Some(both(
            mapv_inlineable_one(expr, nested),
            both(
                mapv_inlineable_one(default, nested),
                cases
                    .iter()
                    .map(|(_, test, then)| {
                        both(
                            mapv_inlineable_one(test, nested),
                            mapv_inlineable_one(then, nested),
                        )
                    })
                    .fold(ok(), both),
            ),
        )),
        _ => None,
    }
}

/// [`mapv_inlineable_one`] over calls and literals (the remaining
/// forms).
fn mapv_inl_call(e: &Expr, nested: bool) -> (bool, bool) {
    match e {
        Expr::Invoke { head, args, .. } => {
            let (kids_ok, _) = both(
                mapv_inlineable_one(head, nested),
                mapv_inlineable(args, nested),
            );
            (kids_ok, true)
        }
        Expr::DirectNative(call) => mapv_inlineable(&call.args, nested),
        Expr::InlineCall(inner) => {
            let (kids_ok, _) = both(
                mapv_inlineable(&inner.args, nested),
                mapv_inlineable(&inner.body, nested),
            );
            (kids_ok, true)
        }
        Expr::VecLit(items, _) => mapv_inlineable(items, nested),
        Expr::SetLit(items, _) => mapv_inlineable(items, nested),
        Expr::MapLit(pairs, _) => pairs
            .iter()
            .map(|(k, v)| {
                both(
                    mapv_inlineable_one(k, nested),
                    mapv_inlineable_one(v, nested),
                )
            })
            .fold(ok(), both),
        _ => unreachable!("mapv groups cover every form"),
    }
}

fn mapv_inlineable_one(e: &Expr, nested: bool) -> (bool, bool) {
    if let Some(out) = mapv_inl_atom(e, nested) {
        return out;
    }
    if let Some(out) = mapv_inl_seq(e, nested) {
        return out;
    }
    if let Some(out) = mapv_inl_bind(e, nested) {
        return out;
    }
    if let Some(out) = mapv_inl_ctx(e, nested) {
        return out;
    }
    mapv_inl_call(e, nested)
}

/// A `(Math/pow x y)` static call's parts (`None` for any
/// other shape): the head var, the class and member consts, and
/// the value operands.
fn static_pow_shape<'e>(
    head: &'e Expr,
    args: &'e [Expr],
) -> Option<(&'e Var, Value, Value, &'e Expr, &'e Expr)> {
    let Expr::Global(var) = head else {
        return None;
    };
    if var.sym.namespace() != Some("clojure.core") || var.sym.name() != "__static*" {
        return None;
    }
    let [fqn, member, x, y] = args else {
        return None;
    };
    let (Some(fqn), Some(member)) = (str_const(fqn), str_const(member)) else {
        return None;
    };
    (&fqn[..] == "java.lang.Math" && &member[..] == "pow").then_some((
        var,
        Value::Str(fqn),
        Value::Str(member),
        x,
        y,
    ))
}

/// A `(Math/abs x)` static call's parts (`None` for any other
/// shape): the head var, the class and member consts, and the
/// value operand.
fn static_abs_shape<'e>(
    head: &'e Expr,
    args: &'e [Expr],
) -> Option<(&'e Var, Value, Value, &'e Expr)> {
    let Expr::Global(var) = head else {
        return None;
    };
    if var.sym.namespace() != Some("clojure.core") || var.sym.name() != "__static*" {
        return None;
    }
    let [fqn, member, x] = args else {
        return None;
    };
    let (Some(fqn), Some(member)) = (str_const(fqn), str_const(member)) else {
        return None;
    };
    (&fqn[..] == "java.lang.Math" && &member[..] == "abs").then_some((
        var,
        Value::Str(fqn),
        Value::Str(member),
        x,
    ))
}

/// A string constant's text (quoted or literal).
fn str_const(e: &Expr) -> Option<Arc<str>> {
    if let Expr::Quote(Value::Str(s)) | Expr::Literal(Value::Str(s)) = e {
        Some(Arc::clone(s))
    } else {
        None
    }
}

fn is_native_static(eval: &mut Evaluator, var: &Var) -> bool {
    let root = eval.deref_var_cached(var.id, &var.sym);
    let Some(want) = eval.static_fp else {
        return false;
    };
    crate::ext::as_native(&root).is_some_and(|native| {
        matches!(native.func, crate::ext::NativeTarget::Ptr(f) if std::ptr::fn_addr_eq(f, want))
    })
}

/// A `(= local "lit")` test's parts in either order (`None`
/// for any other shape): the call, the local's index, the local
/// form, and the literal string.
fn cond_dispatch_head(test: &Expr) -> Option<(&DirectCall, usize, &Expr, &Arc<str>)> {
    let Expr::DirectNative(call) = test else {
        return None;
    };
    let ([a, b], Some("=")) = (&call.args[..], crate::vm_ops::core_name(call)) else {
        return None;
    };
    match (a, b) {
        (Expr::Local(i), Expr::Literal(Value::Str(s))) => Some((call, *i, a, s)),
        (Expr::Literal(Value::Str(s)), Expr::Local(i)) => Some((call, *i, b, s)),
        _ => None,
    }
}

/// Snapshot owned direct-call sites for a fused shape (a
/// rebound op falls back).
fn shape_sites(sites: &[Arc<DirectCall>]) -> Vec<crate::vm_ops::Site> {
    sites
        .iter()
        .map(|c| crate::vm_ops::Site::new(Arc::clone(c)))
        .collect()
}

/// Snapshot borrowed direct-call sites for a fused shape.
fn shape_sites_ref(sites: &[&DirectCall]) -> Vec<crate::vm_ops::Site> {
    sites
        .iter()
        .map(|c| crate::vm_ops::Site::new(site_of(c)))
        .collect()
}

/// Whether every fused-shape site still holds.
fn sites_ok(sites: &[crate::vm_ops::Site], ev: &mut Evaluator) -> bool {
    sites.iter().all(|s| s.valid(ev))
}

/// Replay a freeze-plan into the running frame.
fn freeze_regs(f: &mut Frame<'_>, frozen: &[(usize, usize, usize)]) {
    for (_, src, dst) in frozen {
        f.regs[*dst] = f.regs[*src].clone();
    }
}

/// A direct call's site record (the analyzed call minus its
/// argument forms, which compile to operands).
fn site_of(call: &DirectCall) -> Arc<DirectCall> {
    Arc::new(DirectCall {
        var: call.var.clone(),
        expect: Arc::clone(&call.expect),
        func: call.func.clone(),
        owned: call.owned.clone(),
        fast: call.fast,
        args: Vec::new(),
        span: call.span,
    })
}

/// [`direct_slow`] over already-evaluated args.
pub(crate) fn direct_slow_values(
    ev: &mut Evaluator,
    site: &DirectCall,
    mut values: SmallVec<[Value; 4]>,
) -> Result<Value, Signal> {
    let callee = ev.deref_var_cached(site.var.id, &site.var.sym);
    call_value(ev, &callee, &mut values, site.span)
}

#[cfg(test)]
mod tests {
    use clj_value::Value;

    #[test]
    fn deque_shape_leaves_computed_names_to_general_invocation() {
        use super::{Expr, Var};

        let head = Expr::Global(Var {
            id: 0,
            sym: clj_value::Symbol::new(Some("clojure.core"), "__meth*"),
        });
        assert!(super::deque_method_shape(&head, &[Expr::Local(0), Expr::Local(1)]).is_none());
    }

    #[test]
    fn static_pow_shape_leaves_computed_names_to_general_invocation() {
        use super::{Expr, Var};

        let head = Expr::Global(Var {
            id: 0,
            sym: clj_value::Symbol::new(Some("clojure.core"), "__static*"),
        });
        let pow = clj_value::Value::Str("pow".into());
        // Computed names (not string consts) never match.
        assert!(
            super::static_pow_shape(
                &head,
                &[
                    Expr::Local(0),
                    Expr::Quote(pow.clone()),
                    Expr::Local(1),
                    Expr::Local(2)
                ]
            )
            .is_none()
        );
        assert!(
            super::static_pow_shape(
                &head,
                &[
                    Expr::Quote(pow.clone()),
                    Expr::Local(0),
                    Expr::Local(1),
                    Expr::Local(2)
                ]
            )
            .is_none()
        );
        // Other classes, members, and arities never match.
        let math = clj_value::Value::Str("java.lang.Math".into());
        assert!(
            super::static_pow_shape(
                &head,
                &[
                    Expr::Quote(math.clone()),
                    Expr::Quote(pow.clone()),
                    Expr::Local(0)
                ]
            )
            .is_none()
        );
        assert!(
            super::static_pow_shape(
                &head,
                &[
                    Expr::Quote(math),
                    Expr::Quote(pow),
                    Expr::Local(0),
                    Expr::Local(1),
                    Expr::Local(2)
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn is_native_static_uninstalled_is_false() {
        use super::Var;

        let mut eval = crate::eval::Evaluator::new_bare("user");
        let var = Var {
            id: 0,
            sym: clj_value::Symbol::new(Some("clojure.core"), "__static*"),
        };
        assert!(!super::is_native_static(&mut eval, &var));
    }

    #[test]
    fn vec_concat_fuses_parts_and_falls_back_on_redefinition() {
        // `(vec (concat ...))` splices without the lazy seq. The
        // fallback runs calls compiled fused before the rebind.
        let mut eval = crate::boot();
        eval.eval_source("(defn vc2 [a b] (vec (concat a b)))")
            .unwrap();
        for src in [
            "(= (vec (concat [1 2] [3])) [1 2 3])",
            "(= (vec (concat nil [1] nil [2 3] nil)) [1 2 3])",
            "(= (vec (concat)) [])",
            "(= (vec (concat [1] (list 2 3) (range 3 5))) [1 2 3 3 4])",
            "(= (vec (concat \"ab\" [1])) [\\a \\b 1])",
            "(= (try (vec (concat [1] 2)) (catch IllegalArgumentException _ :err)) :err)",
            // Runs of longs copy whole: windows, ranges, nils, vectors.
            "(= (vec (concat (subvec [1 2 3 4] 1 3) (range 5 8) nil [9])) [2 3 5 6 7 9])",
            "(= (vec (concat (range 10 0 -3) [])) [10 7 4 1])",
            // Anything else splices item by item.
            "(= (vec (concat (subvec [:a :b :c] 1) [1])) [:b :c 1])",
            "(= (vec (concat (range 0.5 2) [1])) [0.5 1.5 1])",
            "(= (vec (concat [1.5] [2])) [1.5 2])",
            "(= (vc2 [1 2] [3]) [1 2 3])",
            "(= (with-redefs [concat (fn [& _] [:rebound])] (vc2 [1] [2])) [:rebound])",
            "(= (with-redefs [vec (fn [_] :v)] (vc2 [1] [2])) :v)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn mapv_inline_runs_literal_bodies_without_calls() {
        // `(mapv (fn [x] ...) coll)` over a one-arg anonymous fn
        // inlines the body per item; captures resolve, and the rest
        // falls back.
        let mut eval = crate::boot();
        eval.eval_source("(defn mv2 [c] (mapv (fn [x] (* x 2)) c))")
            .unwrap();
        eval.eval_source("(defn plus1 [x] (+ x 1))").unwrap();
        // A hot call-bearing site tiers up past 64 items (the
        // later calls run natively); results match either way.
        eval.eval_source("(defn tiermv [c] (mapv (fn [x] (plus1 (* x x))) c))")
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                eval.eval_source(
                    "(= (tiermv (vec (range 40))) (vec (map #(+ (* % %) 1) (range 40))))"
                )
                .unwrap()
                .last(),
                Some(&Value::Bool(true)),
            );
        }
        // A call-bearing body the scalar tier declines walks
        // inline at any heat.
        eval.eval_source("(defn tiermv2 [c] (mapv (fn [x] [(plus1 x)]) c))")
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                eval.eval_source(
                    "(= (tiermv2 (vec (range 40))) (vec (map #(vector (plus1 %)) (range 40))))"
                )
                .unwrap()
                .last(),
                Some(&Value::Bool(true)),
            );
        }
        for src in [
            "(= (mapv (fn [x] (* x 2)) [1 2 3]) [2 4 6])",
            "(= (let [k 10] (mapv (fn [x] (+ x k)) [1 2])) [11 12])",
            "(= (mapv (fn [x] (if (pos? x) :p :n)) [-1 2]) [:n :p])",
            "(= (mapv (fn [x] x) nil) [])",
            "(= (mapv (fn [[a b]] (+ a b)) [[1 2] [3 4]]) [3 7])",
            "(= (mapv (fn [[[a b] c]] (+ a b c)) [[[1 2] 3]]) [6])",
            "(= (mapv (fn [{x :x y :y}] (+ x y)) [{:x 1 :y 2}]) [3])",
            "(= (mapv (fn [{x :x :or {x 9}}] x) [{:x 1} {}]) [1 9])",
            "(= (mapv (fn [[x :as v]] [x v]) [[1 2]]) [[1 [1 2]]])",
            "(= (let [u [1]] (mapv (fn [x] (+ x (first u))) u)) [2])",
            "(= (let [k 5] (mapv (fn [{x :x :or {x k}}] x) (vector {} k))) [5 5])",
            "(= (let [o 100] ((fn [c] (mapv (fn [x] (+ x o c)) [1 2])) 10)) [111 112])",
            "(= (mapv #(Long/parseLong %) [\"1\" \"2\"]) [1 2])",
            "(= (mapv #(Integer/parseInt %) [\"3\"]) [3])",
            "(= (mapv (fn [s] (Long/parseLong s)) [\"4\"]) [4])",
            "(= (mapv (fn [[x]] (Long/parseLong x)) [[\"5\"]]) [5])",
            "(= (mapv (fn [f] (f 1)) [inc]) [2])",
            "(= (nth (mapv (fn [x] (+ (* x x) 1)) (range 100)) 7) 50)",
            "(= (mapv (fn [c] c) \"ab\") [\\a \\b])",
            "(= (mapv (fn [x] (plus1 x)) [1]) [2])",
            "(= (mapv (fn [s] (Long/parseLong s 16)) [\"ff\"]) [255])",
            "(= (mapv (fn [x] (Long/bitCount x)) [255]) [8])",
            "(= (mapv str [1 2]) [\"1\" \"2\"])",
            "(= (mapv (fn ([x] x) ([x y] y)) [1]) [1])",
            "(= (mapv (fn [& xs] xs) [1]) [[1]])",
            "(= (mapv (fn foo [x] x) [1 2]) [1 2])",
            "(= (mapv (fn [x] ((fn [y] y) x)) [1 2]) [1 2])",
            "(= (mapv (fn [x] (loop [i x] (if (zero? i) :d (recur (dec i))))) [2]) [:d])",
            "(= (try (mapv (fn [x] x) 5) (catch IllegalArgumentException _ :err)) :err)",
            "(= (let [p {:a 1}] (mapv (fn [k] (get p k)) (keys p))) [1])",
            "(= (mv2 [1 2]) [2 4])",
            "(= (with-redefs [mapv (fn [& _] :v)] (mv2 [1])) :v)",
            "(= (with-redefs [mapv (fn [& _] :v)] (mapv (fn [x] x) [1])) :v)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn reduce_inline_runs_literal_bodies_without_calls() {
        // `(reduce (fn [a x] ...) init coll)` threads the
        // accumulator through registers; the rest falls back.
        let mut eval = crate::boot();
        eval.eval_source("(defn rd2 [c] (reduce (fn [a x] (+ a x)) 0 c))")
            .unwrap();
        // A hot call-bearing site tiers up past 64 items; a
        // declined body walks inline at any heat.
        eval.eval_source("(defn rplus1 [x] (+ x 1))").unwrap();
        eval.eval_source("(defn tierrd [c] (reduce (fn [a x] (+ a (rplus1 x))) 0 c))")
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                eval.eval_source("(= (tierrd (vec (range 40))) 820)")
                    .unwrap()
                    .last(),
                Some(&Value::Bool(true)),
            );
        }
        eval.eval_source("(defn tierrd2 [c] (reduce (fn [a x] (conj a (rplus1 x))) [] c))")
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                eval.eval_source("(= (tierrd2 (vec (range 40))) (vec (range 1 41)))")
                    .unwrap()
                    .last(),
                Some(&Value::Bool(true)),
            );
        }
        for src in [
            "(= (reduce (fn [a x] (+ a x)) 0 [1 2 3]) 6)",
            "(= (reduce (fn bar [a x] (+ a x)) 0 [1 2]) 3)",
            "(= (reduce (fn [a & xs] a) 0 [1]) 0)",
            "(= (rd2 [1 2]) 3)",
            "(= (with-redefs [reduce (fn [& _] :v)] (rd2 [1])) :v)",
            "(= (let [k 10] (reduce (fn [a x] (+ a (* x k))) 0 [1 2])) 30)",
            "(= (reduce (fn [a x] (if (pos? x) (inc a) a)) 0 [-1 2 -3 4]) 2)",
            "(= (reduce (fn [a x] (+ a x)) 99 nil) 99)",
            "(= (reduce (fn [a x] (if (> x 2) (reduced a) (+ a x))) 0 [1 2 3 4]) 3)",
            "(= (reduce (fn [a x] (+ a x)) 0 (range 4)) 6)",
            "(= (let [p {:a 1}] (reduce (fn [a k] (conj a (get p k))) [] (keys p))) [1])",
            "(= (reduce + 0 [1 2 3]) 6)",
            "(= (reduce + 0.0 [1 2]) 3.0)",
            "(= (try (reduce + 9223372036854775807 [1]) (catch ArithmeticException _ :err)) :err)",
            "(= (with-redefs [+ (fn [& _] :v)] (reduce + 0 [1])) :v)",
            "(= (reduce (fn ([a x] (+ a x)) ([a x y] x)) 0 [1 2]) 3)",
            "(= (reduce (fn [a [x y]] (+ a x y)) 0 [[1 2]]) 3)",
            "(= (reduce (fn [[q d] w] (if (neg? w) [(conj q w) d] [q (conj d w)])) [[] []] [1 -2]) [[-2] [1]])",
            "(= (reduce (fn [[x m] [q e]] [(+ x (* q e)) (inc m)]) [0 0] {1 10, 2 20}) [50 2])",
            "(= (reduce (fn [[a [b c]] x] [(+ a x) [(+ b x) (+ c x)]]) [0 [0 0]] [1 2]) [3 [3 3]])",
            "(= (reduce (fn [{a :a} x] (assoc {:a a} :a (+ a x))) {:a 10} [1 2]) {:a 13})",
            "(= (try (reduce (fn [{a :a} x] (+ a x)) {:a 10} [1 2]) (catch NullPointerException _ :npe)) :npe)",
            "(= (let [d [10 20]] (reduce (fn [a x] (+ a x (first d))) 0 d)) 50)",
            "(= (let [d 100] (reduce (fn [a x] (+ a x d)) d [1 2])) 303)",
            "(= (reduce (fn [a x] (+ a x)) 0 (eduction (map inc) [1 2 3])) 9)",
            "(= (let [k 100] (reduce (fn [a x] (+ a x k)) 0 (eduction (map inc) [1 2]))) 205)",
            "(= (reduce (fn [a x] (+ a (* x x))) 0 (range 100)) 328350)",
            "(= (reduce (fn [a x] (conj a x)) [] (range 20)) (vec (range 20)))",
            "(= (let [o 100] ((fn [c] (reduce (fn [a x] (+ a x o c)) 0 [1 2])) 10)) 223)",
            "(= (try (reduce (fn [a x] x) 0 5) (catch IllegalArgumentException _ :err)) :err)",
            "(= (with-redefs [reduce (fn [& _] :v)] (reduce (fn [a x] x) 0 [1])) :v)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn vec_concat_owned_walks_non_vector_parts() {
        // Defensive: the fused call filters to vectors first, so
        // this arm only runs when called directly.
        let mut eval = crate::boot();
        let range = eval.eval_source("(range 3)").unwrap().pop().unwrap();
        let mut parts: smallvec::SmallVec<[Value; 4]> = smallvec::SmallVec::new();
        parts.push(Value::Vector(clj_value::Vector::from_ints(vec![9])));
        parts.push(range);
        let out = crate::coll::vec_concat_owned(&mut eval, parts).unwrap();
        let mut eval2 = crate::boot();
        let want = eval2.eval_source("[9 0 1 2]").unwrap().pop().unwrap();
        assert_eq!(out, want);
    }

    #[test]
    fn some_inline_runs_literal_bodies_without_calls() {
        // `(some (fn [x] ...) coll)` returns the first truthy
        // value, stopping early; the rest falls back.
        let mut eval = crate::boot();
        eval.eval_source("(defn sm2 [c] (some (fn [x] (and (pos? x) x)) c))")
            .unwrap();
        eval.eval_source("(defn splus1 [x] (+ x 1))").unwrap();
        eval.eval_source("(defn tiersm [c] (some (fn [x] (splus1 x)) c))")
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                eval.eval_source("(= (tiersm (vec (range 40))) 1)")
                    .unwrap()
                    .last(),
                Some(&Value::Bool(true)),
            );
        }
        for src in [
            "(= (some (fn [x] (and (pos? x) x)) [-1 0 3]) 3)",
            "(= (some (fn [x] (and (pos? x) x)) [-1 0]) nil)",
            "(= (some (fn [x] false) [1 2]) nil)",
            "(= (some (fn [[a b]] (and (= a 1) b)) [[0 9] [1 7]]) 7)",
            "(= (some (fn [[rx0 _ rx1 _]] (and (= rx0 1) rx1)) [[0 0 0 0] [1 2 3 4]]) 3)",
            "(= (let [k 2] (some (fn [x] (and (= x k) :hit)) [1 2 3])) :hit)",
            "(= (some (fn [x] x) nil) nil)",
            "(= (some (fn [x] x) []) nil)",
            "(= (let [seen (atom [])] (some (fn [x] (swap! seen conj x) (= x 2)) [1 2 3]) @seen) [1 2])",
            "(= (some (fn [x] x) {:a 1}) [:a 1])",
            "(= (some (fn [_] :never) {}) nil)",
            "(= (some (fn [[k v]] (when (= v 2) k)) (sorted-map :a 1 :b 2 :c 3)) :b)",
            "(= (some (fn [[k v]] (when (= v 9) k)) (sorted-map :a 1)) nil)",
            "(= (some pos? [1]) true)",
            "(= (some (fn bar [x] x) [1]) 1)",
            "(= (some (fn [x] ((fn [y] y) x)) [1]) 1)",
            "(= (sm2 [-1 4]) 4)",
            "(= (with-redefs [some (fn [& _] :v)] (sm2 [1])) :v)",
            "(= (with-redefs [some (fn [& _] :v)] (some (fn [x] x) [1])) :v)",
            "(= (try (some (fn [x] x) 5) (catch IllegalArgumentException _ :err)) :err)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn every_inline_runs_literal_bodies_without_calls() {
        // `(every? (fn [x] ...) coll)` stops false at the first
        // falsy value; the rest falls back.
        let mut eval = crate::boot();
        eval.eval_source("(defn ev2 [c] (every? (fn [x] (pos? x)) c))")
            .unwrap();
        eval.eval_source("(defn eplus1 [x] (+ x 1))").unwrap();
        eval.eval_source("(defn tierev [c] (every? (fn [x] (pos? (eplus1 x))) c))")
            .unwrap();
        for _ in 0..3 {
            assert_eq!(
                eval.eval_source("(= (tierev (vec (range 40))) true)")
                    .unwrap()
                    .last(),
                Some(&Value::Bool(true)),
            );
        }
        for src in [
            "(= (every? (fn [x] (pos? x)) [1 2]) true)",
            "(= (every? (fn [x] (pos? x)) [1 -2]) false)",
            "(= (every? (fn [x] (pos? x)) []) true)",
            "(= (every? (fn [x] (pos? x)) nil) true)",
            "(= (every? (fn [[a b]] (= a b)) [[1 1] [2 2]]) true)",
            "(= (let [k 0] (every? (fn [x] (> x k)) [1 2])) true)",
            "(= (let [seen (atom [])] (every? (fn [x] (swap! seen conj x) (pos? x)) [1 -2 3]) @seen) [1 -2])",
            "(= (every? pos? [1]) true)",
            "(= (every? (fn bar [x] x) [1]) true)",
            "(= (ev2 [3]) true)",
            "(= (with-redefs [every? (fn [& _] :v)] (ev2 [1])) :v)",
            "(= (with-redefs [every? (fn [& _] :v)] (every? (fn [x] x) [1])) :v)",
            "(= (try (every? (fn [x] x) 5) (catch IllegalArgumentException _ :err)) :err)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn reduce_add_map_fuses_sums_over_maps() {
        // `(reduce f init (map fn coll))` walks the coll directly
        // (no map thunk), folding the inlined body per item; the
        // rest falls back.
        let mut eval = crate::boot();
        for src in [
            "(= (reduce + 0 (map (fn [x] (* x x)) [1 2 3])) 14)",
            "(= (reduce + 0.0 (map (fn [[a b]] (+ a b)) [[1 2] [3 4]])) 10.0)",
            "(= (let [k 10] (reduce + 0 (map (fn [x] (+ x k)) [1 2]))) 23)",
            "(= (reduce + 99 (map (fn [x] x) [])) 99)",
            "(= (reduce + 99 (map (fn [x] x) nil)) 99)",
            "(= (reduce + 0 (map (fn [x] (* x 2)) (range 5))) 20)",
            "(= (reduce + 0 (map (fn [e] 1) {:a 1 :b 2})) 2)",
            "(= (reduce + 0 (map * [1 2] [3 4])) 11)",
            "(= (reduce + 0 (map inc [1 2])) 5)",
            "(= (let [n (atom 0)] (reduce + (do (swap! n inc) 0) (map (fn [x] x) [1])) @n) 1)",
            "(= (with-redefs [+ (fn [& xs] :v)] (reduce + 0 (map (fn [x] x) [1]))) :v)",
            "(= (let [+ *] (reduce + 1 (map (fn [x] x) [2 3]))) 6)",
            "(= (reduce * 1 (map (fn [x] x) [2 3])) 6)",
            "(= (reduce ((fn [] +)) 0 (map (fn [x] x) [1])) 1)",
            "(= (reduce + 0 (map (fn [& xs] (count xs)) [[1] [2]])) 2)",
            "(= (reduce + 0 (map (fn nm [x] x) [1 2])) 3)",
            "(= (reduce + 0 (map (fn [x] ((fn [y] y) x)) [1 2])) 3)",
            "(= (with-redefs [map (fn [& _] :v)] (try (reduce + 0 (map (fn [x] x) [1])) (catch IllegalArgumentException _ :err))) :err)",
            "(= (with-redefs [reduce (fn [& _] :v)] (reduce + 0 (map (fn [x] x) [1]))) :v)",
            "(= (let [m (map inc [1 2])] (reduce + 0 m)) 5)",
            "(= (reduce + 0 (filter pos? [-1 2])) 2)",
            "(= (reduce + (map (fn [x] (* x x)) [1 2 3])) 14)",
            "(= (reduce + (map (fn [x] x) [])) 0)",
            "(= (reduce + (map (fn [x] x) nil)) 0)",
            "(= (reduce + (map (fn [x] \"a\") [1])) \"a\")",
            "(= (reduce + (map (fn [[a b]] (+ a b)) [[1 2]])) 3)",
            "(= (reduce max 0 (map (fn [x] (* x x)) [1 2 3])) 9)",
            "(= (reduce min 9 (map (fn [x] (* x x)) [1 2 3])) 1)",
            "(= (reduce max (map (fn [x] x) [1 3 2])) 3)",
            "(= (let [f (fn [a x] (if (> x 2) (reduced :stop) (+ a x)))] (reduce f 0 (map (fn [x] x) [1 2 3 4]))) :stop)",
            "(= (let [f (fn [a x] (+ a x))] (reduce f 0 (map (fn [x] x) [1 2 3]))) 6)",
            "(= (reduce str \"\" (map (fn [x] x) [1 2])) \"12\")",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        // A rebound `+` over a fused site must not poison later
        // ones (the `+` read never moves).
        assert_eq!(
            eval.eval_source("(do (with-redefs [+ (fn [& xs] :v)] (reduce + 0 (map (fn [x] x) [1]))) (let [+ *] (reduce + 1 (map (fn [x] x) [2 3]))))")
                .unwrap()
                .last(),
            Some(&Value::Int(6)),
        );
    }

    #[test]
    fn some_compare_searches_without_calls() {
        // `(some (fn [[a ...]] bool) coll)` with boolean
        // combinations of comparisons evaluates directly; the rest
        // falls back.
        let mut eval = crate::boot();
        let before = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        for src in [
            "(= (some (fn [[a b]] (and (= a 1) (= b 2))) [[0 0] [1 2] [3 4]]) true)",
            "(= (some (fn [[a b]] (and (= a 1) (= b 2))) [[0 0] [3 4]]) nil)",
            "(= (some (fn [[a b]] (or (= a 1) (= b 2))) [[0 0] [0 2]]) true)",
            "(= (some (fn [[a b]] (not (= a 1))) [[1 1] [0 0]]) true)",
            "(= (some (fn [[a b]] (and (> a 0) (< b 3))) [[0 0] [1 2]]) true)",
            "(= (some (fn [[a b]] (and (>= a 1) (<= b 2))) [[0 0] [1 2]]) true)",
            "(= (some (fn [[a b]] (and (not= a 0) (= b 2))) [[0 0] [1 2]]) true)",
            "(= (let [x 1] (some (fn [[a b]] (= a x)) [[0 0] [1 2]])) true)",
            "(= (let [ys [7 8]] (some (fn [[a b]] (= a (nth ys 0))) [[0 0] [7 2]])) true)",
            "(= (let [ys [7 8] j 0] (some (fn [[a b]] (= b (nth ys (inc j)))) [[0 0] [1 8]])) true)",
            "(= (let [ys [7 8] j 1] (some (fn [[a b]] (= a (nth ys j))) [[0 0]])) nil)",
            "(= (some (fn [[a b]] (= a (nth [7 8] 1))) [[0 0] [8 2]]) true)",
            "(= (some (fn [[a b]] (and (= a 1) (= b 2))) []) nil)",
            "(= (some (fn [[a b c d]] (and (or (= a 1) (= c 1)) (<= b 2))) [[0 9 0 9] [9 1 1 9]]) true)",
            "(= (some (fn [[a b]] (= a :x)) {:x [1 2]}) true)",
            "(= (some (fn [x] (= x 1)) [0 1]) true)",
            "(= (some (fn [[a b]] (+ a b)) [[1 2]]) 3)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        let after = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "some-compare never fused");
    }

    #[test]
    fn some_compare_matches_inc_key() {
        let mut eval = crate::boot();
        let before = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        let src = "(= (let [ys [7 8] j 0] (some (fn [[a b]] (= b (nth ys (inc j)))) [[0 0] [1 8]])) true)";
        assert_eq!(
            eval.eval_source(src).unwrap().last(),
            Some(&Value::Bool(true)),
            "{src}"
        );
        let after = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "inc-key shape never fused");
    }

    #[test]
    fn some_compare_matches_three_and() {
        let mut eval = crate::boot();
        let before = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        let src = "(= (some (fn [[a b]] (and (= a 1) (= b 2) (> a 0))) [[0 0] [1 2]]) true)";
        assert_eq!(
            eval.eval_source(src).unwrap().last(),
            Some(&Value::Bool(true)),
            "{src}"
        );
        let after = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "three-and shape never fused");
    }

    #[test]
    fn some_compare_matches_motion_rays() {
        let mut eval = crate::boot();
        let before = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        let src = "(= (let [x 1 ys [0 5] j 0] (some (fn [[ex lo hi]] (and (= ex x) (<= lo (nth ys j)) (<= (nth ys (inc j)) hi))) [[9 9 9] [1 0 9]])) true)";
        assert_eq!(
            eval.eval_source(src).unwrap().last(),
            Some(&Value::Bool(true)),
            "{src}"
        );
        let after = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "motion rays shape never fused");
    }

    #[test]
    fn some_compare_matches_motion_hsealed() {
        let mut eval = crate::boot();
        let before = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        let src = "(= (let [y 1 xs [0 5] i 0] (some (fn [[rx0 ry0 rx1 ry1]] (and (or (= ry0 y) (= ry1 y)) (<= rx0 (nth xs i)) (<= (nth xs (inc i)) rx1))) [[9 9 9 9] [0 1 9 9]])) true)";
        assert_eq!(
            eval.eval_source(src).unwrap().last(),
            Some(&Value::Bool(true)),
            "{src}"
        );
        let after = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "motion hsealed shape never fused");
    }

    #[test]
    fn some_compare_takes_int_road() {
        let mut eval = crate::boot();
        let before = super::SOME_COMPARE_INT_ITEMS.load(std::sync::atomic::Ordering::Relaxed);
        let src = "(some (fn [[a b]] (and (= a 1) (= b 2))) [[0 0] [1 2] [3 4]])";
        eval.eval_source(src).unwrap();
        let after = super::SOME_COMPARE_INT_ITEMS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "some-compare never took the int road");
    }

    #[test]
    fn some_compare_matches_motion_sealed() {
        // The motion_planning sealed check, verbatim shape.
        let mut eval = crate::boot();
        let before = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        let src = "(= (let [x 1 ys [0 5] j 0] (some (fn [[rx0 ry0 rx1 ry1]] (and (or (= rx0 x) (= rx1 x)) (<= ry0 (nth ys j)) (<= (nth ys (inc j)) ry1))) [[9 9 9 9] [1 0 2 9]])) true)";
        assert_eq!(
            eval.eval_source(src).unwrap().last(),
            Some(&Value::Bool(true)),
            "{src}"
        );
        let after = super::SOME_COMPARE_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "motion sealed shape never fused");
    }

    #[test]
    fn some_compare_memoizes_repeat_scans() {
        // Repeat (outer, `nth`) keys over one collection share
        // the memoized scan; a collection switch re-scans; a
        // throwing scan stores nothing.
        let mut eval = crate::boot();
        for src in [
            "(= (let [rs [[0 0] [1 2]] f (fn [x] (some (fn [[a b]] (= a x)) rs))] [(f 1) (f 9) (f 1) (f 9)]) [true nil true nil])",
            "(= (let [r1 [[1 2]] r2 [[9 9]] f (fn [c x] (some (fn [[a b]] (= a x)) c))] [(f r1 1) (f r2 1) (f r1 1)]) [true nil true])",
            "(= (let [ys [0 5] rs [[1 0] [2 9]] f (fn [j] (some (fn [[a b]] (= a (nth ys j))) rs))] [(f 0) (f 1) (f 0)]) [nil nil nil])",
            "(= (let [rs [[1 2]]] [(some (fn [[a b]] (= a 1)) rs) (some (fn [[a b]] (= a 1)) [[9 9]])]) [true nil])",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        assert!(
            eval.eval_source("(some (fn [[a b c d]] (= a 1)) [[1 2]])")
                .is_err()
        );
        assert_eq!(
            eval.eval_source("(some (fn [[a b]] (= a 1)) [[0 0] [1 2]])")
                .unwrap()
                .last(),
            Some(&Value::Bool(true)),
        );
        // A rebound `=` over a fused site falls back and stores
        // nothing; later calls scan fresh.
        assert_eq!(
            eval.eval_source("(= (do (with-redefs [= (fn [& xs] :v)] (some (fn [[a b]] (= a 1)) [[1 2]])) (some (fn [[a b]] (= a 1)) [[0 0] [1 2]])) true)")
                .unwrap()
                .last(),
            Some(&Value::Bool(true)),
        );
    }

    #[test]
    fn some_compare_covers_roads() {
        // Near-miss shapes decline; wide tests, string operands,
        // seq colls, and failing keys run the general, closure,
        // and fallback roads with the same values.
        let mut eval = crate::boot();
        for src in [
            // Shape: multi-arity fn.
            "(= (some (fn ([x] x) ([x y] [x y])) [1 2]) 1)",
            // Shape: rest param.
            "(= (some (fn [x & _] (= x 1)) [0 1]) true)",
            // Shape: vector rest.
            "(= (some (fn [[a & r]] (= a 1)) [[1 2]]) true)",
            // Shape: nested pattern.
            "(= (some (fn [[a [b]]] (= a 1)) [[1 [2]]]) true)",
            // Shape: empty pattern.
            "(= (some (fn [[]] true) [[]]) true)",
            // Shape: two-form body.
            "(= (some (fn [[a b]] (= a 1) (= b 2)) [[0 2]]) true)",
            // Shape: nth over a part.
            "(= (some (fn [[a b]] (= (nth a 0) 1)) [[[1] 2] [[0] 0]]) true)",
            // Shape: computed key.
            "(= (let [ys [7 8] j 0] (some (fn [[a b]] (= a (nth ys (+ j 1)))) [[0 0] [8 2]])) true)",
            // Shape: two-binding and-let.
            "(= (some (fn [[a b]] (let [x 1 y 2] (= a x))) [[1 0]]) true)",
            // Shape: two-form and-let.
            "(= (some (fn [[a b]] (let [x 1] x (= a x))) [[1 0]]) true)",
            // Shape: non-if and-let.
            "(= (some (fn [[a b]] (let [x 1] (= a x))) [[1 0]]) true)",
            // Shape: and-let answering a part.
            "(= (some (fn [[a b]] (let [g (= a 1)] (if g true b))) [[1 0]]) true)",
            // Shape: or-let answering its temp.
            "(= (some (fn [[a b]] (let [g (= a 1)] (if g g g))) [[1 0]]) true)",
            // Road: nine parts skip the flat skeleton.
            "(= (some (fn [[a b c d e f g h i]] (= a 999)) [[1 2 3 4 5 6 7 8 9]]) nil)",
            // Road: general junctions over strings.
            "(= (let [s \"b\"] (some (fn [[a b]] (or (= a s) (= b 1))) [[\"a\" 0] [\"b\" 1]])) true)",
            "(= (let [s \"b\"] (some (fn [[a b]] (not (= a s))) [[\"a\" 0]])) true)",
            "(= (let [s \"b\"] (some (fn [[a b]] (and (= a s) (= b 1))) [[\"a\" 0] [\"b\" 1]])) true)",
            // Road: map misses keep walking.
            "(= (some (fn [[a b]] (= a :y)) {:x [1 2]}) nil)",
            // Road: string operands per operator.
            "(= (let [s \"b\"] (some (fn [[a b]] (not= a s)) [[\"a\" 0] [\"b\" 1]])) true)",
            "(= (let [s \"b\"] (some (fn [[a b]] (< a s)) [[\"a\" 0]])) true)",
            "(= (let [s \"b\"] (some (fn [[a b]] (> a s)) [[\"c\" 0]])) true)",
            "(= (let [s \"b\"] (some (fn [[a b]] (<= a s)) [[\"b\" 0]])) true)",
            "(= (let [s \"b\"] (some (fn [[a b]] (>= a s)) [[\"b\" 0]])) true)",
            // Road: nth over rows off the int road.
            "(= (let [s \"b\" ys [7 8]] (some (fn [[a b]] (and (= a s) (= b (nth ys 0)))) [[\"b\" 7]])) true)",
            "(= (let [s \"xyz\"] (some (fn [[a b]] (= a (nth s 0))) [[\\x 1]])) true)",
            "(= (let [ys '(7 8)] (some (fn [[a b]] (= a (nth ys 0))) [[7 0]])) true)",
            // Road: seq colls step statically and generally.
            "(= (some (fn [[a b]] (= a 2)) '([1 1] [2 2])) true)",
            "(= (some (fn [[a b]] (= a 2)) '((1 1) (2 2))) true)",
            "(= (some (fn [[a b]] (= a \"x\")) '((\"a\" 1) (\"x\" 2))) true)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        // Failing keys replay ordinarily (closure) or throw like
        // the source (fallback); bad arities error.
        for src in [
            "(let [v [1] s \"x\"] (some (fn [[a b]] (= a (nth v (inc s)))) [[0 0]]))",
            "(let [v [1] k \"x\"] (some (fn [[a b]] (= a (nth v k))) [[0 0]]))",
            "(let [s \"b\" ys [7 8]] (some (fn [[a b]] (and (= a s) (= b (nth ys 5)))) [[\"b\" 7]]))",
            "(some (fn [x y] (= x 1)) [0 1])",
            "(some (fn [[a b]] (= a 1)) '([1] [2 3]))",
        ] {
            assert!(eval.eval_source(src).is_err(), "{src}");
        }
        // A rebound `=` over a fused site falls back.
        eval.eval_source("(def redop2 =)").unwrap();
        eval.eval_source("(defn scmp [c] (some (fn [[a b]] (= a 1)) c))")
            .unwrap();
        assert_eq!(
            eval.eval_source(
                "(= (with-redefs [= (fn [a b] (redop2 a b))] (scmp [[0 0] [1 2]])) true)"
            )
            .unwrap()
            .last(),
            Some(&Value::Bool(true)),
        );
    }

    #[test]
    fn some_compare_dead_arms_hold() {
        // Unreachable guards answer safely when poked directly.
        use super::{CmpFlat, CmpKind, CmpOpnd, CmpT, Expr, Pattern};
        assert!(super::cmp_kind("foo").is_none());
        // The static road never sees nine parts (the skeleton
        // refuses them first).
        let flat = CmpFlat { ops: Vec::new() };
        assert!(super::cmp_entry_static(&flat, &Value::Nil, 9, &mut [None; 8], &[], &[]).is_none());
        let cmp = CmpT::Cmp {
            op: CmpKind::Eq,
            a: CmpOpnd::Part(0),
            b: CmpOpnd::Part(1),
        };
        assert!(super::cmp_flatten(&cmp, &mut Vec::new(), 33).is_none());
        let local = Expr::Local(0);
        let g = Expr::Local(1);
        // `(let [g A] (if g g B))` is the or shape, never `and`.
        assert!(
            super::cmp_and_shape(&Expr::Let {
                bindings: vec![(Pattern::Symbol("g".to_string()), local.clone())],
                body: vec![Expr::If {
                    test: Box::new(g.clone()),
                    then: Box::new(g.clone()),
                    els: Box::new(local.clone()),
                }],
            })
            .is_none()
        );
    }

    #[test]
    fn some_map_kv_searches_maps_borrowed() {
        // `(some (fn [[k v]] (when (= (:kw v) x) k)) m)` walks
        // the map in order without allocating entries.
        let mut eval = crate::boot();
        let before = super::SOME_MAP_KV_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        for src in [
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) {1 {:state "BG"} 2 {:state "FG"}}) 2)"#,
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) {1 {:state "BG"}}) nil)"#,
            r#"(= (some (fn [[k v]] (when (= "FG" (:state v)) k)) {1 {:state "FG"}}) 1)"#,
            r#"(= (let [pid 7] (some (fn [[k v]] (when (= (:pid v) pid) k)) {1 {:pid 5} 2 {:pid 7}})) 2)"#,
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) (sorted-map 2 {:state "FG"} 1 {:state "FG"})) 1)"#,
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) {}) nil)"#,
            r#"(= (some (fn [[k v]] (when (= (:n v) 1) k)) {1 {:n 1.0}}) nil)"#,
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) {1 {:other 2}}) nil)"#,
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) {1 nil 2 {:state "FG"}}) 2)"#,
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) {1 [1 2] 2 {:state "FG"}}) 2)"#,
            r#"(= (some (fn [[k v]] (when (= (:state v) "FG") k)) [[1 {:state "FG"}]]) 1)"#,
            r#"(= (with-redefs [= (fn [& xs] :v)] (some (fn [[k v]] (when (= (:state v) "FG") k)) {1 {:state "FG"}})) 1)"#,
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        let after = super::SOME_MAP_KV_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "some-map-kv shape never fused");
    }

    #[test]
    fn some_map_kv_shapes_and_scalars_277() {
        // Near-miss branches and keyword targets decline; fused
        // walks compare every same-variant scalar pair.
        let mut eval = crate::boot();
        for src in [
            // A bare-`if` return fuses; exotic branches decline.
            r#"(= (some (fn [[k v]] (if (= (:s v) 1) k nil)) {1 {:s 1}}) 1)"#,
            r#"(= (some (fn [[k v]] (if (= (:s v) 1) 42 nil)) {1 {:s 1}}) 42)"#,
            r#"(= (some (fn [[k v]] (if (= (:s v) 1) k 42)) {1 {:s 1}}) 1)"#,
            r#"(= (some (fn [[k v]] (if k k nil)) {1 {:s 1}}) 1)"#,
            r#"(= (some (fn [[k v]] (if (nil? v) k nil)) {1 {:s 1}}) nil)"#,
            r#"(= (some (fn [[k v]] (if (= (:s v) 1 2) k nil)) {1 {:s 1}}) nil)"#,
            // Keyword targets: heads, arities, and slots.
            r#"(= (some (fn [[k v]] (when (= (v :s) 1) k)) {1 {:s 1}}) 1)"#,
            r#"(= (some (fn [[k v]] (when (= (:s v :dflt) 1) k)) {1 {:s 1}}) 1)"#,
            r#"(= (some (fn [[k v]] (when (= (:s 42) 1) k)) {1 {:s 1}}) nil)"#,
            r#"(= (some (fn [[k v]] (when (= (:s k) 1) k)) {1 {:s 1}}) nil)"#,
            // Multi-arity preds decline.
            r#"(= (some (fn ([[k v]] (= (:s v) 1)) ([x y] x)) {1 {:s 1}}) true)"#,
            // Same-variant scalars compare inline.
            r#"(= (some (fn [[k v]] (when (= (:n v) 1.5) k)) {1 {:n 1.5}}) 1)"#,
            r#"(= (some (fn [[k v]] (when (= (:b v) true) k)) {1 {:b true}}) 1)"#,
            r#"(= (some (fn [[k v]] (when (= (:c v) \a) k)) {1 {:c \a}}) 1)"#,
            r#"(= (some (fn [[k v]] (when (= (:k v) :yes) k)) {1 {:k :yes}}) 1)"#,
            r#"(= (let [s 'yes] (some (fn [[k v]] (when (= (:s v) s) k)) {1 {:s 'yes}})) 1)"#,
            r#"(= (some (fn [[k v]] (when (= (:m v) nil) k)) {1 {}}) 1)"#,
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn some_compare_misses_and_throws_277() {
        // A fused map walk with no hit answers nil; entry errors
        // fail the force through map and seq walks alike.
        let mut eval = crate::boot();
        assert_eq!(
            eval.eval_source("(= (some (fn [[a b]] (= a :y)) {:x [1 2]}) nil)")
                .unwrap()
                .last(),
            Some(&Value::Bool(true)),
        );
        assert!(
            eval.eval_source("(some (fn [[a b c]] (= a :x)) {:x [1]})")
                .is_err()
        );
        assert!(
            eval.eval_source("(some (fn [[a b c]] (= a 0)) '([0 1]))")
                .is_err()
        );
    }

    #[test]
    fn mapv_map_str_builds_rows_borrowed() {
        // `(mapv (fn [[k v]] (str part ...)) m)` walks the map in
        // order without allocating entries.
        let mut eval = crate::boot();
        let before = super::MAPV_MAP_STR_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        for src in [
            r#"(= (mapv (fn [[k v]] (str k " " (:s v))) {1 {:s "a"}}) ["1 a"])"#,
            r#"(= (mapv (fn [[k v]] (str k " " (:s v))) (sorted-map 2 {:s "b"} 1 {:s "a"})) ["1 a" "2 b"])"#,
            r#"(= (mapv (fn [[k v]] (str k v)) {1 2}) ["12"])"#,
            r#"(= (let [sep ","] (mapv (fn [[k v]] (str k sep v)) {1 2})) ["1,2"])"#,
            r#"(= (mapv (fn [[k v]] (str k " " (:s v))) {1 {}}) ["1 "])"#,
            r#"(= (mapv (fn [[k v]] (str k " " (:s v))) {1 nil}) ["1 "])"#,
            r#"(= (mapv (fn [[k v]] (str k " " (:s v))) {1 [1]}) ["1 "])"#,
            r#"(= (mapv (fn [[k v]] (str k " " (:s v))) [[1 {:s "a"}]]) ["1 a"])"#,
            r#"(= (mapv (fn [[k v]] (str k " " (:s v))) {}) [])"#,
            r#"(= (mapv (fn [[k v]] (str k :a v nil)) {1 2}) ["1:a2"])"#,
            r#"(= (with-redefs [str (fn [& xs] "R")] (mapv (fn [[k v]] (str k (:s v))) {1 {:s "a"}})) ["R"])"#,
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        let after = super::MAPV_MAP_STR_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "mapv-map-str shape never fused");
    }

    #[test]
    fn mapv_inline_nests_fns() {
        // mapv/mapv-multi inline bodies with nested fns (dot
        // products, matrix nests, two-collection walks); effects
        // run in order, exotic nests stay ordinary.
        let mut eval = crate::boot();
        for src in [
            "(= (mapv (fn [j] (* 2.0 (reduce + (map (fn [i] (* i j)) (range 4))))) (range 3)) [0.0 12.0 24.0])",
            "(= (mapv (fn [i] (mapv (fn [j] (+ (* i 10) j)) (range 3))) (range 2)) [[0 1 2] [10 11 12]])",
            "(= (mapv (fn [a b] (+ a (* 2 b))) [1 2] [10 20]) [21 42])",
            "(= (mapv (fn [r c] (reduce + (map (fn [k] (* (nth r k) (nth c k))) (range 2)))) [[1.0 2.0] [3.0 4.0]] [[5.0 6.0] [7.0 8.0]]) [17.0 53.0])",
            "(= (do (def nlog (atom [])) (mapv (fn [j] (reduce + (map (fn [i] (do (swap! nlog conj [j i]) (* i j))) (range 2)))) (range 2)) @nlog) [[0 0] [0 1] [1 0] [1 1]])",
            "(= (mapv (fn [j] (try (reduce + (map (fn [i] (quot i j)) (range 1 3))) (catch ArithmeticException _ :div0))) [4 0]) [0 :div0])",
            "(= (do (def nmapv mapv) (with-redefs [mapv (fn [f c] (nmapv f c))] (mapv (fn [j] (reduce + (map (fn [i] (* i j)) (range 3)))) (range 2)))) [0 3])",
            "(= (do (defn ncap [f b coll] (mapv (fn [c] ((fn [] (reduce f b c)))) coll)) (ncap + 0 [[1 2] [3 4] [5]])) [3 7 5])",
            "(= (do (defn nfut [f b coll] (mapv (fn [c] (future (reduce f b c))) coll)) (mapv deref (nfut + 0 [[1 2] [3 4]]))) [3 7])",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn doseq_print_walks_without_calls() {
        // `(doseq [x coll] (print (str part ...)))` prints row by
        // row with no per-item closure call. (`with-out-str`
        // escapes compilation, so output bytes are covered by the
        // recipe diff; here the return value, edges, and the
        // rebind guard.)
        let mut eval = crate::boot();
        let before = super::DOSEQ_PRINT_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        for src in [
            "(do (defn dq1 [xs] (doseq [x xs] (print (str \"\\n\" x)))) (= (dq1 [1 2]) nil))",
            "(do (defn dq2 [xs] (doseq [x xs] (print x))) (= (dq2 [1 2]) nil))",
            "(do (defn dq3 [xs s] (doseq [x xs] (print (str x s)))) (= (dq3 [1 2] \"!\") nil))",
            "(do (defn dq4 [xs] (doseq [x xs] (print (str x)))) (= (dq4 []) nil))",
            "(do (defn dq5 [n] (doseq [x (range n)] (print (str x \",\")))) (= (dq5 3) nil))",
            "(do (defn dq6 [m] (doseq [x m] (print (str (first x) (second x))))) (= (dq6 {:a 1}) nil))",
            "(do (defn dq7 [xs] (doseq [x xs] (print (str x)))) (def dqlog (atom [])) (with-redefs [print (fn [& xs] (swap! dqlog into xs))] (dq7 [1 2])) (= @dqlog [\"1\" \"2\"]))",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        let after = super::DOSEQ_PRINT_FIRED.load(std::sync::atomic::Ordering::Relaxed);
        assert!(after > before, "doseq-print shape never fused");
    }

    #[test]
    fn update_arith_fuses_native_adds() {
        // `(update coll k f x)` over native arithmetic applies
        // the op inline; the rest runs the native's own tail.
        let mut eval = crate::boot();
        for src in [
            "(= (update [1 2] 0 + 10) [11 2])",
            "(= (update [1.0] 0 + 2) [3.0])",
            "(= (update [5] 0 - 2) [3])",
            "(= (update [5] 0 * 2) [10])",
            "(= (update [5] 0 / 2) [5/2])",
            "(= (update {:a 1} :a + 10) {:a 11})",
            "(= (update [1] 0 (fn [a b] (+ a b 100)) 10) [111])",
            "(= (update [[]] 0 conj 1) [[1]])",
            "(= (update [1] 0 inc) [2])",
            "(= (try (update [1] 5 + 10) (catch NullPointerException _ :err)) :err)",
            "(= (try (update {:a 1} :b + 10) (catch NullPointerException _ :err)) :err)",
            "(= (try (update [9223372036854775807] 0 + 1) (catch ArithmeticException _ :err)) :err)",
            "(= (with-redefs [update (fn [& _] :v)] (update [1] 0 + 1)) :v)",
            "(= (let [n (atom 0)] (update [(do (swap! n inc) 1)] 0 + (do (swap! n inc) 10)) @n) 2)",
            "(= (loop [j 0 cp [1 2 3 4 5 6]] (if (>= j 5) cp (recur (inc j) (update cp (inc j) + (nth cp j))))) [1 3 6 10 15 21])",
            "(= (let [n (atom [])] (update (do (swap! n conj :m) [1]) (do (swap! n conj :k) 0) + (do (swap! n conj :x) 10)) @n) [:m :k :x])",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn tuple_accumulators_stay_in_registers() {
        // A `[a b]` accumulator whose tails build the next tuple keeps
        // it in registers; every other tail, `reduced`, an empty coll
        // and a non-vector init answer exactly like the plain reduce.
        let mut eval = crate::boot();
        eval.eval_source(
            "(defn t1 [xs] (reduce (fn [[a b] x] [(+ a x) (* b x)]) [0 1] xs))
             (defn t2 [xs] (reduce (fn [[a b] x] (if (odd? x) [(+ a x) b] (vector a (+ b x)))) [0 0] xs))
             (defn t3 [xs] (reduce (fn [[a b] x] (if (> x 2) (reduced [a b :stop]) [(+ a x) b])) [0 0] xs))
             (defn t4 [init xs] (reduce (fn [[a b] x] [b a]) init xs))
             (defn t5 [xs] (reduce (fn [[a b] x] [a b x]) [0 0] xs))
             (defn t6 [xs] (reduce (fn [[lo hi] x]
                                     (let [y (* 2 x)]
                                       (case (mod x 3) 0 [lo hi] 1 [(min lo y) hi] [lo (max hi y)])))
                                   [100 -100] xs))
             (defn t7 [xs] (reduce (fn [[a b] x] [(conj (or a []) x) b]) nil xs))
             (defn t8 [xs] (reduce (fn [[a b] x] (if (= x 3) {:done a} [(+ a x) b])) [0 0] xs))
             (defn t9 [xs] (reduce (fn [[a b] x] (if (= x 2) (list (+ a x) b) [(+ a x) b])) [0 0] xs))
             (defn t10 [xs] (reduce (fn [[q d] w] [(conj q w) (assoc d w 1)]) [[] (vec (repeat 4 0))] xs))
             (defn t11 [xs] (reduce (fn [[a b] x] [(/ a x) b]) [1 1] xs))
             (defn t12 [xs] (reduce (fn [[a] x] (cond (neg? x) [a] :else [(+ a x)])) [0] xs))
             (defn t13 [xs] (reduce (fn [[a b] x] ^:m [b a]) [1 2] xs))
             (defn t14 [xs] (reduce (fn [[a b] x] (do (identity x) [b a])) [1 2] xs))
             (defn t15 [xs] (reduce (fn [[a :as all] x] [(+ a x) (count all)]) [0] xs))
             (defn t16 [xs] (reduce (fn [[a & r] x] [(+ a x)]) [0] xs))
             (defn t17 [xs] (reduce (fn [[a b] x] [(+ a x) b]) [0 :b] (eduction (map inc) xs)))
             (defn t18 [i xs] (reduce (fn [[a b] x] [(+ a x) b]) [i (* 2 i)] xs))
             (defn t19 [init xs] (reduce (fn [[a b] x] [(+ a x) b]) init (eduction (map inc) xs)))
             (defn t20 [xs] (reduce (fn [[a b] x]) [1 2] xs))
             (defn t21 [xs] (reduce (fn [[a b] x] (if (odd? x) [b a] (let [y x]))) [1 2] xs))",
        )
        .unwrap();
        for (src, want) in [
            ("(t1 [1 2 3])", "[6 6]"),
            ("(t1 [])", "[0 1]"),
            ("(t2 (range 5))", "[4 6]"),
            ("(t3 [1 2 3 4])", "[3 0 :stop]"),
            ("(let [i [1 2]] (identical? i (t4 i [])))", "true"),
            ("(t4 [1 2] [:x :y :z])", "[2 1]"),
            ("(t4 '(1 2) [:x])", "[2 1]"),
            ("(t5 [1 2])", "[0 0 2]"),
            ("(t6 (range 10))", "[2 16]"),
            ("(t7 [1 2])", "[[1 2] nil]"),
            ("(t8 [1 2 3])", "{:done 3}"),
            ("(t9 [1 2 3])", "[6 0]"),
            ("(t10 [0 2])", "[[0 2] [1 0 1 0]]"),
            (
                "(try (t11 [1 0]) (catch ArithmeticException _ :div0))",
                ":div0",
            ),
            ("(t12 [1 -5 2])", "[3]"),
            ("[(t13 [0]) (meta (t13 [0]))]", "[[2 1] {:m true}]"),
            ("(t14 [0 0 0])", "[2 1]"),
            ("(t15 [1 2])", "[3 2]"),
            ("(t16 [1 2])", "[3]"),
            ("(t17 [1 2])", "[5 :b]"),
            ("(t18 1 [])", "[1 2]"),
            ("(t18 1 [5 6])", "[12 2]"),
            ("(t19 [0 :b] [1 2])", "[5 :b]"),
            ("[(t20 []) (t20 [1])]", "[[1 2] nil]"),
            ("[(t21 [1]) (t21 [2 1])]", "[[2 1] [nil nil]]"),
            ("(with-redefs [reduce (fn [& _] :v)] (t1 [1 2]))", ":v"),
            (
                "[(apply peek [(conj clojure.lang.PersistentQueue/EMPTY 4 5)]) (apply range [1 4])]",
                "[4 (1 2 3)]",
            ),
        ] {
            let check = format!("(= {src} (quote {want}))");
            assert_eq!(
                eval.eval_source(&check).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn update_in_arith_walks_literal_paths() {
        // `(update-in coll [k ...] f [x])` over a literal path steps
        // each level in place and applies native arithmetic inline;
        // everything else answers exactly like the native.
        let mut eval = crate::boot();
        for src in [
            "(= (update-in {:a [[0 0] [0 0]]} [:a 1 0] + 5) {:a [[0 0] [5 0]]})",
            "(= (update-in {:a [1 2]} [:a 0] inc) {:a [2 2]})",
            "(= (update-in {:d [1.0]} [:d 0] + 0.5) {:d [1.5]})",
            "(= (update-in {:a {:b [1]}} [:a :b] conj 2) {:a {:b [1 2]}})",
            "(= (update-in {:a 1} [:a] (fn [x] (* x 10))) {:a 10})",
            "(= (update-in {} [:a :b] (fnil + 0) 3) {:a {:b 3}})",
            "(= (try (update-in {:a {}} [:a :b] + 1) (catch NullPointerException _ :err)) :err)",
            "(= (try (update-in [[9223372036854775807]] [0 0] + 1) (catch ArithmeticException _ :err)) :err)",
            "(= (with-redefs [update-in (fn [& _] :v)] (update-in {} [:a] inc)) :v)",
            "(= (let [n (atom [])] (update-in (do (swap! n conj :m) {:a 1}) [(do (swap! n conj :k) :a)] + (do (swap! n conj :x) 10)) @n) [:m :k :x])",
            "(= (reduce (fn [m j] (update-in m [:a (mod j 2)] + j)) {:a [0 0]} (range 5)) {:a [6 4]})",
            "(= (update-in {:a {:b {:c {:d {:e 1}}}}} [:a :b :c :d :e] inc) {:a {:b {:c {:d {:e 2}}}}})",
            "(= (update-in {:a 1} [:a] + 1 2) {:a 4})",
            "(= (let [p [:a]] (update-in {:a 1} p inc)) {:a 2})",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn mapv_multi_walks_vectors_and_ranges_in_lockstep() {
        // `(mapv f c1 c2 ...)` over vectors and ranges indexes
        // them to the shortest; the rest runs the ordinary call
        // on the evaluated values.
        let mut eval = crate::boot();
        for src in [
            "(= (mapv (fn [a b] (+ a b)) [1 2] [10 20]) [11 22])",
            "(= (mapv (fn [a i] (+ a i)) [10 20] (range 2)) [10 21])",
            "(= (mapv (fn [j g1 g2] (+ j g1 g2)) (range 2) [10 20] [100 200]) [110 221])",
            "(= (mapv (fn [a b] [a b]) [1 2 3] [10]) [[1 10]])",
            "(= (mapv (fn [a b] [a b]) [] [1]) [])",
            "(= (mapv (fn [a b] [a b]) [1] (range 0)) [])",
            "(= (mapv (fn [[a b] c] (+ a b c)) [[1 2] [3 4]] [10 20]) [13 27])",
            "(= (let [k 100] (mapv (fn [a b] (+ a b k)) [1] [2])) [103])",
            "(= (mapv (fn [a b] (+ a b)) [1 2] (map inc [10 20])) [12 23])",
            "(= (mapv + [1] [2]) [3])",
            "(= (mapv (fn [a b c d] (+ a b c d)) [1] [2] [3] [4]) [10])",
            "(= (mapv (fn [a] a) [1]) [1])",
            "(= (try (mapv (fn [a] a) [1] [2]) (catch clojure.lang.ArityException _ :err)) :err)",
            "(= (mapv (fn [a & r] [a r]) [1] [2]) [(vector 1 (list 2))])",
            "(= (mapv (fn nm [a b] (+ a b)) [1] [2]) [3])",
            "(= (mapv (fn [a b] ((fn [x] x) a)) [1] [2]) [1])",
            "(= (with-redefs [mapv (fn [& _] :v)] (mapv (fn [a b] a) [1] [2])) :v)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn for_count_fuses_two_level_comprehensions() {
        // `(count (for [i r1 j r2] ...))` walks both levels
        // directly; anything else counts normally.
        let mut eval = crate::boot();
        for src in [
            "(= (count (for [i (range 3) j (range 3)] [i j])) 9)",
            "(= (count (for [i (range 3) j (range (inc i) 3)] 1)) 3)",
            "(= (count (for [i [1 2] j [10 20]] (+ i j))) 4)",
            "(= (count (for [i (range 3) j (range 3) :when (> j i)] 1)) 3)",
            "(= (count (for [i (range 3) j (range 3) :when (> j 10)] 1)) 0)",
            "(= (let [k 1] (count (for [i (range 2) j (range 2) :when (= (+ i j) k)] 1))) 2)",
            "(= (count (for [[a b] [[1 2] [3 4]] j (range a)] 1)) 4)",
            "(= (count (for [i [] j (range 3)] 1)) 0)",
            "(= (count (for [i (range 3) j []] 1)) 0)",
            "(= (count (for [i (range 2) j (map inc [10 20])] 1)) 4)",
            "(= (count (for [i (map inc [1 2]) j (range 2)] 1)) 4)",
            "(= (count [1 2 3]) 3)",
            "(= (count (map inc [1 2])) 2)",
            "(= (count (mapcat (fn [i] [i]) [1 2])) 2)",
            "(= (count (mapcat list [1 2])) 2)",
            "(= (count (mapcat (fn nm [i] [i]) [1])) 1)",
            "(= (count (mapcat (fn [& xs] xs) [1])) 1)",
            "(= (count (mapcat (fn ([i] [i]) ([i j] [i j])) [1])) 1)",
            "(= (count (mapcat (fn [i] i [i]) [1 2])) 2)",
            "(= (count (mapcat (fn [i] (filter pos? [i])) [1 -2])) 1)",
            "(= (count (mapcat (fn [i] (map vector [i] [i])) [1])) 1)",
            "(= (try (count (mapcat (fn [i] (map (fn [a b] a) [i])) [1 2])) (catch clojure.lang.ArityException _ :err)) :err)",
            "(= (count (mapcat (fn [i] (map (fn nm [j] j) [i])) [1])) 1)",
            "(= (count (mapcat (fn [i] (map (fn [j] ((fn [x] x) j)) [i])) [1 2])) 2)",
            "(= (count (for [i (range 2) j (range 2) k (range 2)] 1)) 8)",
            "(= (with-redefs [count (fn [& _] :v)] (count (for [i [1] j [2]] 1))) :v)",
            "(= (try (with-redefs [mapcat (fn [& _] :v)] (count (for [i [1] j [2]] 1))) (catch UnsupportedOperationException _ :err)) :err)",
            "(= (try (count (mapcat (fn [a b] a) [1])) (catch clojure.lang.ArityException _ :err)) :err)",
            "(= (try (count (mapcat (fn [i] (map (fn [a b] a) [i])) [1])) (catch clojure.lang.ArityException _ :err)) :err)",
            "(= (count (for [i [1 2] [a b] [[10 20] [30 40]]] 1)) 4)",
            "(= (count (for [[a b] [[1 2] [3 4]] j [10 20]] 1)) 4)",
            "(= (count (for [i [1 2] j (map inc [10 20]) :when (even? j)] 1)) 0)",
            "(= (count (for [i (map vector [1 2] [3 4]) j [10]] 1)) 2)",
            "(= (count (for [i (concat [1 2] [3]) j [10]] 1)) 3)",
            "(= (count (mapcat (fn [i] (__for-keep* (fn [j] j) [i] i)) [1 2])) 2)",
            "(= (count (mapcat (fn [i] (__for-keep* (fn [j] (loop [k 0] (if (= k j) k (recur (inc k))))) [i] clojure.core/__for-keep*)) [1 2])) 2)",
            "(= (try (count (mapcat vector)) (catch UnsupportedOperationException _ :err)) :err)",
            "(= (try (count (mapcat (fn [i] (__for-keep* (fn [j] j) [i])) [1 2])) (catch clojure.lang.ArityException _ :err)) :err)",
            "(= (try (count (mapcat (fn [i] (__for-keep* (fn [j k] j) [i] clojure.core/__for-keep*)) [1 2])) (catch clojure.lang.ArityException _ :err)) :err)",
            "(= (count (mapcat (fn [i] (map (fn [[a b]] a) [[i]])) [1 2])) 2)",
            "(= (count (mapcat (fn [[a b]] (map (fn [j] j) [a])) [[1 2] [3 4]])) 2)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn for_reduce_fuses_two_level_comprehensions() {
        // `(reduce f init (for [i r1 j r2] ...))` walks both
        // levels directly, combining per item; anything else
        // reduces the evaluated comprehension normally.
        let mut eval = crate::boot();
        for src in [
            "(= (reduce + 0 (for [i (range 3) j (range 3)] (+ i j))) 18)",
            "(= (reduce + (for [i (range 3) j (range 3)] (+ i j))) 18)",
            "(= (reduce + (for [i [] j [1]] 1)) 0)",
            "(= (reduce + (for [i [1] j [1]] \"a\")) \"a\")",
            "(= (reduce (fn [a x] (+ a x)) 0 (for [i (range 2) j (range (inc i) 2)] 1)) 1)",
            "(= (reduce conj [] (for [i (range 2) j (range 2)] [i j])) [[0 0] [0 1] [1 0] [1 1]])",
            "(= (let [k 10] (reduce + 0 (for [i (range 2) j (range 2) :when (= (+ i j) k)] 1))) 0)",
            "(= (reduce + 0 (for [i (range 2) j (map inc [1 2])] j)) 10)",
            "(= (reduce + 0 (for [i (map inc [1 2]) j (range 2)] 1)) 4)",
            "(= (reduce (fn [a x] (if (> a 3) (reduced :done) (+ a x))) 0 (for [i (range 5) j (range 5)] 1)) :done)",
            "(= (reduce (fn [a x] (if (> a 3) (reduced :done) (+ a x))) 0 (for [i [1] j (map inc [1 2 3 4 5])] 1)) :done)",
            "(= (reduce + 0 (for [i (range 2) j (range 2) :when (even? (+ i j))] 1)) 2)",
            "(= (reduce + 0 (for [i (range 2) j (map inc [1 2]) :when (even? j)] j)) 4)",
            "(= (let [op +] (reduce op 0 (for [i (range 2) j (range 2)] 1))) 4)",
            "(= (try (reduce 5 0 (for [i (range 2) j (range 2)] 1)) (catch ClassCastException _ :err)) :err)",
            "(= (try (reduce 5 0 (for [i (range 2) j (map inc [1])] 1)) (catch ClassCastException _ :err)) :err)",
            "(= (reduce + 0 [1 2]) 3)",
            "(= (reduce + 0 (map inc [1 2])) 5)",
            "(= (try (reduce +) (catch clojure.lang.ArityException _ :err)) :err)",
            "(= (with-redefs [reduce (fn [& _] :v)] (reduce + 0 (for [i [1] j [2]] 1))) :v)",
            "(= (with-redefs [mapcat (fn [& _] [5])] (reduce + 0 (for [i [1] j [2]] 1))) 5)",
            "(= (reduce + 0 (for [i [1 2] [a b] [[10 20] [30 40]]] 1)) 4)",
            "(= (reduce + 0 (for [[a b] [[1 2] [3 4]] j [10 20]] 1)) 4)",
            "(= (reduce + 0 (mapcat (fn [i] (map (fn [[a b]] a) [[i]])) [1 2])) 3)",
            "(= (reduce + 0 (mapcat (fn [[a b]] (map (fn [j] j) [a])) [[1 2] [3 4]])) 4)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn static_abs_runs_ints_and_doubles_inline() {
        // `(Math/abs x)` answers ints and doubles without the
        // static dispatch; anything else re-resolves.
        let mut eval = crate::boot();
        for src in [
            "(= (Math/abs -5) 5)",
            "(= (Math/abs 5) 5)",
            "(= (Math/abs -5.5) 5.5)",
            "(= (Math/abs -9223372036854775808) -9223372036854775808)",
            "(= (Math/abs -0.0) 0.0)",
            "(= (Math/abs 5N) 5.0)",
            "(= (try (Math/abs \"a\") (catch ClassCastException _ :err)) :err)",
            "(= (with-redefs [clojure.core/__static* (fn [& _] :v)] (Math/abs -5)) :v)",
            "(= (Math/pow 2.0 3.0) 8.0)",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn static_abs_shape_leaves_computed_names_to_general_invocation() {
        use super::{Expr, Var};

        let head = Expr::Global(Var {
            id: 0,
            sym: clj_value::Symbol::new(Some("clojure.core"), "__static*"),
        });
        let abs = clj_value::Value::Str("abs".into());
        // Computed names (not string consts) never match.
        assert!(
            super::static_abs_shape(
                &head,
                &[Expr::Local(0), Expr::Quote(abs.clone()), Expr::Local(1)]
            )
            .is_none()
        );
        assert!(
            super::static_abs_shape(
                &head,
                &[Expr::Quote(abs.clone()), Expr::Local(0), Expr::Local(1)]
            )
            .is_none()
        );
        // Other classes, members, and arities never match.
        let math = clj_value::Value::Str("java.lang.Math".into());
        assert!(
            super::static_abs_shape(
                &head,
                &[
                    Expr::Quote(math.clone()),
                    Expr::Quote(abs.clone()),
                    Expr::Local(0),
                    Expr::Local(1)
                ]
            )
            .is_none()
        );
        let max = clj_value::Value::Str("max".into());
        assert!(
            super::static_abs_shape(
                &head,
                &[
                    Expr::Quote(math.clone()),
                    Expr::Quote(max.clone()),
                    Expr::Local(0)
                ]
            )
            .is_none()
        );
        let long = clj_value::Value::Str("java.lang.Long".into());
        assert!(
            super::static_abs_shape(
                &head,
                &[
                    Expr::Quote(long.clone()),
                    Expr::Quote(abs.clone()),
                    Expr::Local(0)
                ]
            )
            .is_none()
        );
    }

    #[test]
    fn mapv_inlineable_walks_exotic_forms() {
        use super::{Expr, Var};

        let local = Expr::Local(0);
        let var = Var {
            id: 0,
            sym: clj_value::Symbol::new(None, "x"),
        };
        let sym = clj_value::Symbol::new(None, "s");
        assert!(
            super::mapv_inlineable_strict(&[
                Expr::Set {
                    var: var.clone(),
                    val: Box::new(local.clone()),
                },
                Expr::WithBindings {
                    map: Box::new(local.clone()),
                    body: vec![local.clone()],
                },
                Expr::Assert {
                    test: Box::new(local.clone()),
                    message: Some(Box::new(local.clone())),
                    form: String::new(),
                },
                Expr::Assert {
                    test: Box::new(local.clone()),
                    message: None,
                    form: String::new(),
                },
                Expr::Time {
                    expr: Box::new(local.clone()),
                },
                Expr::WithOutStr {
                    out: sym.clone(),
                    body: vec![local.clone()],
                },
                Expr::WithInStr {
                    input: sym.clone(),
                    s: Box::new(local.clone()),
                    body: vec![local.clone()],
                },
                Expr::LazySeqStar {
                    body: std::sync::Arc::new(vec![local.clone()]),
                },
                Expr::DelayStar {
                    display: String::new(),
                    body: vec![local.clone()],
                },
                Expr::Locking {
                    lockee: Box::new(local.clone()),
                    body: vec![local.clone()],
                },
                Expr::Sync {
                    body: vec![local.clone()],
                },
                Expr::Io {
                    body: vec![local.clone()],
                },
            ])
            .0
        );
        assert!(!super::mapv_inlineable_strict(&[Expr::Recur(vec![local])]).0);
    }

    #[test]
    fn mapv_shapes_decline_near_misses() {
        // Near-miss mapvs decline every shape arm; exotic bodies
        // (throw, redefs, case) inline with the same values.
        let mut eval = crate::boot();
        for src in [
            // map_str: multi-form body.
            "(= (mapv (fn [[k v]] (str k) (str v)) {:a 1}) [\"1\"])",
            // map_str: body is a local.
            "(= (mapv (fn [[k v]] k) {:a 1}) [:a])",
            // map_str: empty str.
            "(= (mapv (fn [[k v]] (str)) {:a 1}) [\"\"])",
            // multi: multi-arity fn.
            "(= (mapv (fn ([x] x) ([x y] [x y])) [1] [2]) [[1 2]])",
            // multi: nested loop declines inlining.
            "(= (mapv (fn [x y] ((fn [z] (loop [i 0] (if (= i z) i (recur (inc i))))) x)) [1 2] [3 4]) [1 2])",
            // inline: multi-arity fn.
            "(= (mapv (fn ([x] x) ([x y] [x y])) [1 2]) [1 2])",
            // inline: body with its own loop.
            "(= (mapv (fn [x] (loop [i 0] (if (= i x) i (recur (inc i))))) [1 2]) [1 2])",
            // inline: global call stays tiered.
            "(= (do (defn mfoo ([x] x) ([x y] [x y])) (mapv (fn [x] (mfoo x)) [1 2])) [1 2])",
            // inline: static parse defers to its native.
            "(= (mapv (fn [x] (Long/parseLong x)) [\"1\" \"2\"]) [1 2])",
            "(= (mapv (fn [x] (java.lang.Long/parseLong x)) [\"1\" \"2\"]) [1 2])",
            "(= (mapv (fn [x] (java.lang.Integer/parseInt x)) [\"3\"]) [3])",
            "(= (mapv (fn [x] (java.lang.Double/parseDouble x)) [\"1.5\"]) [1.5])",
            // inline: redefs inside the body.
            "(= (mapv (fn [x] (with-redefs [+ -] (+ x 1))) [1 2]) [0 1])",
            // inline: case inside the body.
            "(= (mapv (fn [x] (case x 1 :one :other)) [1 2]) [:one :other])",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
        // Arity errors surface like the source call.
        for src in [
            "(mapv (fn [x y] [x y]) [1])",
            "(mapv (fn [x] (throw (ex-info \"e\" {}))) [1])",
        ] {
            assert!(eval.eval_source(src).is_err(), "{src}");
        }
        // Rebound sites run the ordinary call.
        eval.eval_source("(def strop str)").unwrap();
        eval.eval_source("(defn mms [m] (mapv (fn [[k v]] (str k v)) m))")
            .unwrap();
        assert_eq!(
            eval.eval_source(
                "(= (with-redefs [str (fn [& xs] (apply strop xs))] (mms {:a 1})) [\":a1\"])"
            )
            .unwrap()
            .last(),
            Some(&Value::Bool(true)),
        );
        eval.eval_source("(defn mmv [a b] (mapv (fn [x y] (+ x y)) a b))")
            .unwrap();
        assert_eq!(
            eval.eval_source("(= (with-redefs [mapv (fn [f & cs] :rb)] (mmv [1] [2])) :rb)")
                .unwrap()
                .last(),
            Some(&Value::Bool(true)),
        );
    }

    #[test]
    #[should_panic(expected = "mapv groups cover every form")]
    fn mapv_inl_call_rejects_non_call_forms() {
        let _ = super::mapv_inl_call(&super::Expr::Local(0), false);
    }

    #[test]
    fn cond_dispatch_falls_back_to_shared_generic_when_eq_rebound() {
        // A string dispatch fuses; rebinding `=` invalidates the
        // fused site, so the shared generic chain runs instead and
        // observes the rebound `=` on both its branches.
        let mut eval = crate::boot();
        let defn = "
            (defn pick [op]
              (cond
                (= op \"aa\") :first
                (= op \"bb\") :second
                :else :other))";
        eval.eval_source(defn).unwrap();
        for src in [
            "(= [(pick \"aa\") (pick \"bb\") (pick \"zz\")] [:first :second :other])",
            "(= (with-redefs [= (fn [& _] true)] [(pick \"aa\") (pick \"zz\")]) [:first :first])",
            "(= (with-redefs [= (fn [& _] false)] [(pick \"aa\") (pick \"bb\")]) [:other :other])",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn hot_scalar_calls_preserve_checked_inputs_and_redefinition() {
        let mut eval = crate::boot();
        let src = "
            (defn score [xs i factor]
              (let [x (nth xs i) y (nth xs (inc i)) z (* x factor)]
                (if (< x y) (+ z (* y y) (inc i)) (- z y))))
            (dotimes [_ 128] (let [f score] (f [1 2 6] 0 2)))
            score";
        let forms = eval.eval_source(src).unwrap();
        let (code, arity) = super::fixed_target(forms.last().unwrap(), 3).expect("fixed closure");
        let mut args = [
            Value::Vector(clj_value::Vector::from_ints(vec![1, 2, 6])),
            Value::Int(0),
            Value::Int(2),
        ];
        assert_eq!(
            super::scalar_call(&mut eval, code, arity, &mut args),
            Some(Value::Int(7))
        );
        args[1] = Value::Bool(false);
        assert_eq!(super::scalar_call(&mut eval, code, arity, &mut args), None);
        for src in [
            "(= 7 (score (subvec [0 1 2 6] 1) 0 2))",
            "(= 3 (with-redefs [nth (fn [_ _] 3)] (score [1 2 6] 0 2)))",
            "(try (score [1 2 6] 7 2) (catch IndexOutOfBoundsException _ true))",
        ] {
            assert_eq!(
                eval.eval_source(src).unwrap().last(),
                Some(&Value::Bool(true)),
                "{src}"
            );
        }
    }

    #[test]
    fn compiled_closures_debug_their_display() {
        // `Closure`'s derived `Debug` reaches the compiled fn, which
        // shows its display name only (its code is closures).
        let mut eval = crate::boot();
        let v = eval.eval_source("(fn named-for-debug [x] x)").unwrap();
        assert!(matches!(v.last(), Some(Value::Extension(_))));
        let shown = format!("{:?}", v.last());
        assert!(shown.contains("CompiledFun"), "{shown}");
        assert!(shown.contains("named-for-debug"), "{shown}");
        assert!(shown.contains("rec: Some(1)"), "{shown}");
    }

    #[test]
    fn prepared_inc_dec_run_inline_and_overflow_through_the_native() {
        // `mapv` prepares its fn once: a genuine `inc`/`dec` on a long
        // steps inline, while overflow and other numbers take the native.
        let mut eval = crate::boot();
        for src in [
            "(= (mapv inc [1 2]) [2 3])",
            "(= (mapv dec [1 2]) [0 1])",
            "(= (mapv dec [1.5 3N]) [0.5 2N])",
        ] {
            let v = eval.eval_source(src).unwrap();
            assert_eq!(v.last(), Some(&Value::Bool(true)), "{src}");
        }
        let overflow = eval.eval_source("(mapv dec [-9223372036854775808])");
        assert!(overflow.is_err());
    }

    #[test]
    fn patch_jump_ignores_non_jump_step() {
        let mut steps = [super::Step::Recur(Box::default())];
        super::patch_jump(&mut steps, 0);
    }

    #[test]
    fn and_or_test_recognizes_and_or_and_rejects_live_reads() {
        use crate::expr::{Expr, Pattern};
        let sym = || Pattern::Symbol("g".to_owned());
        let g0 = || Expr::Local(0);
        let a = Expr::Literal(Value::Bool(true));
        let b_pure = Expr::Literal(Value::Int(7));
        let b_reads = Expr::Local(0);

        let and_pure = Expr::Let {
            bindings: vec![(sym(), a.clone())],
            body: vec![Expr::If {
                test: Box::new(g0()),
                then: Box::new(b_pure.clone()),
                els: Box::new(g0()),
            }],
        };
        assert!(matches!(
            super::and_or_test(&and_pure, 0),
            Some((_, _, true))
        ));

        let or_pure = Expr::Let {
            bindings: vec![(sym(), a.clone())],
            body: vec![Expr::If {
                test: Box::new(g0()),
                then: Box::new(g0()),
                els: Box::new(b_pure),
            }],
        };
        assert!(matches!(
            super::and_or_test(&or_pure, 0),
            Some((_, _, false))
        ));

        let reads_g = Expr::Let {
            bindings: vec![(sym(), a)],
            body: vec![Expr::If {
                test: Box::new(g0()),
                then: Box::new(b_reads),
                els: Box::new(g0()),
            }],
        };
        assert!(super::and_or_test(&reads_g, 0).is_none());
        assert!(super::and_or_test(&super::Expr::Literal(Value::Nil), 0).is_none());
    }
    /// Define `defs`, then check each `(form, printed)` row in the
    /// same evaluator: `printed` is the form's `pr-str`. Bodies sit
    /// in `defn`s so the VM (not the top-level tree walk) compiles
    /// them.
    fn rows_277(defs: &str, rows: &[(&str, &str)]) {
        let mut eval = crate::boot();
        eval.eval_source(defs).unwrap();
        for (src, want) in rows {
            let got = eval.eval_source(&format!("(pr-str {src})")).unwrap();
            assert_eq!(got.last(), Some(&Value::Str((*want).into())), "{src}");
        }
    }

    #[test]
    fn count_eq_counts_hoisted_values_277() {
        // Char `E`s count directly (closed locals and pure core
        // calls hoist), other `E`s run the count-filter road over
        // the same items, maps walk entries, and a rebound site or
        // an unwalkable coll behaves like the ordinary call.
        rows_277(
            "(binding [*warn-on-reflection* *warn-on-reflection*] (require 'clojure.string))
             (defn ce1 [s ch] (count (filter (fn [x] (= x ch)) s)))
             (defn ce2 [s] (count (filter (fn [x] (= (char 97) x)) s)))
             (defn ce3 [s] (count (filter (fn [x] (= x (first s))) s)))
             (defn ce4 [s] (count (filter (fn [x] (= x (clojure.string/trim s))) s)))
             (defn ce5 [m] (count (filter (fn [[k v]] (= v \\a)) m)))
             (defn ce6 [m] (count (filter (fn [[k v]] (= v 1)) m)))
             (defn ce7 [c] (count (filter (fn [x] (= x 1)) c)))
             (defn ce8 [c] (count (filter (fn [x] 1 (= x 2)) c)))
             (defn ce9 [c] (count (filter (fn [x] (= x 2 2)) c)))",
            &[
                ("(ce1 \"banana\" \\a)", "3"),
                ("(ce1 \"\" \\a)", "0"),
                ("(ce1 [\\a 1 \\a] \\a)", "2"),
                ("(ce2 \"abca\")", "2"),
                ("(ce3 \"abca\")", "2"),
                ("(ce4 \" a \")", "0"),
                ("(ce5 {:x \\a :y \\b :z \\a})", "2"),
                ("(ce6 {:x 1 :y 2 :z 1})", "2"),
                ("(ce7 [1 2 1])", "2"),
                ("(ce8 [2 3 2])", "2"),
                ("(ce9 [2 3 2])", "2"),
                ("(try (ce1 5 \\a) (catch Throwable _ :threw))", ":threw"),
                (
                    "(with-redefs [filter (fn [p c] [1 2 3])] (ce1 \"aaa\" \\a))",
                    "3",
                ),
            ],
        );
    }

    #[test]
    fn count_filter_walks_and_declines_277() {
        // Destructured and map walks count inline; multi-arity,
        // rest, two-param, and nested-fn predicates decline to the
        // ordinary call; a rebound site or an unwalkable coll
        // behaves like the ordinary call.
        rows_277(
            "(defn cf1 [c] (count (filter (fn [[a b]] (> a b)) c)))
             (defn cf2 [m] (count (filter (fn [[k v]] (odd? v)) m)))
             (defn cf3 [c] (count (filter (fn ([x] x) ([x y] x)) c)))
             (defn cf4 [c] (count (filter (fn [x & r] x) c)))
             (defn cf5 [c] (count (filter (fn [x y] x) c)))
             (defn cf6 [c] (count (filter (fn [x] (fn? (fn [] x))) c)))",
            &[
                ("(cf1 [[2 1] [1 2] [3 0]])", "2"),
                ("(cf2 {:a 1 :b 2 :c 3})", "2"),
                ("(cf3 [1 nil 2])", "2"),
                ("(cf4 [1 nil])", "1"),
                ("(cf5 [])", "0"),
                ("(cf6 [1 nil])", "2"),
                ("(try (cf1 5) (catch Throwable _ :threw))", ":threw"),
                (
                    "(with-redefs [filter (fn [p c] [1])] (cf1 [[2 1] [3 1]]))",
                    "1",
                ),
            ],
        );
    }

    #[test]
    fn every_inline_declines_non_unary_literals_277() {
        // Multi-arity, rest, and two-param predicates decline to
        // the ordinary `every?`.
        rows_277(
            "(defn ev1 [c] (every? (fn ([x] x) ([x y] y)) c))
             (defn ev2 [c] (every? (fn [x & r] x) c))
             (defn ev3 [c] (every? (fn [x y] x) c))",
            &[
                ("(ev1 [1 2])", "true"),
                ("(ev2 [1 nil])", "false"),
                ("(ev3 [])", "true"),
            ],
        );
    }

    #[test]
    fn doseq_print_declines_and_edges_277() {
        // Near-miss print loops decline; an empty `str` prints
        // nothing; a throwing seq propagates from the walk.
        rows_277(
            "(defn dp1 [c] (doseq [x c] (print (str))))
             (defn dp2 [c] (doseq [x c] (print x)))
             (defn dp3 [s] (dorun s))
             (defn dp4 [] (dorun (map (fn [a b] (print a)) [])))
             (defn dp5 [] (dorun (map (fn [[a]] (print a)) [])))
             (defn dp6 [] (dorun (map (fn [a] (print a) (print a)) [])))
             (defn dp7 [c] (doseq [x c] (print (inc x))))
             (defn dp8 [c y] (doseq [x c] (print y)))",
            &[
                ("(with-out-str (dp1 [1 2]))", "\"\""),
                ("(with-out-str (dp1 (map inc [1 2])))", "\"\""),
                (
                    "(try (dp2 (map (fn [y] (/ 1 y)) [0])) (catch Throwable _ :threw))",
                    ":threw",
                ),
                ("(dp3 (map inc [1]))", "nil"),
                ("(dp4)", "nil"),
                ("(dp5)", "nil"),
                ("(dp6)", "nil"),
                ("(with-out-str (dp7 [1 2]))", "\"23\""),
                ("(with-out-str (dp8 [1 2] 7))", "\"77\""),
            ],
        );
    }

    #[test]
    fn fused_sites_fall_back_when_rebound_277() {
        // Each fused road re-checks its core sites per call: a
        // rebound op runs the ordinary call (which sees the
        // rebinding).
        rows_277(
            "(defn fc1 [n] (count (for [i (range n) j (range n)] [i j])))
             (defn fc2 [n] (count (for [i (range n) j (map (fn [y] (/ 1 y)) [0])] [i j])))
             (defn fr1 [n] (reduce + 0 (for [i (range n) j (range n)] (* i j))))
             (defn ua [m] (update m :a + 1))
             (defn uia [m] (update-in m [:a :b] + 1))
             (defn smk [m x] (some (fn [[k v]] (when (= (:id v) x) k)) m))
             (defn rfm [c] (reduce + 0 (map (fn [x] (* x x)) c)))
             (defn ab1 [x] (Math/abs x))",
            &[
                ("(fc1 2)", "4"),
                ("(try (fc2 2) (catch Throwable _ :threw))", ":threw"),
                ("(with-redefs [count (fn [_] :c)] (fc1 2))", ":c"),
                ("(fr1 3)", "9"),
                ("(with-redefs [reduce (fn [& _] :r)] (fr1 2))", ":r"),
                ("(ua {:a 1})", "{:a 2}"),
                ("(with-redefs [update (fn [& _] :u)] (ua {:a 1}))", ":u"),
                ("(uia {:a {:b 1}})", "{:a {:b 2}}"),
                ("(with-redefs [update-in (fn [& _] :u)] (uia {}))", ":u"),
                ("(smk {:a {:id 1} :b {:id 2}} 2)", ":b"),
                (
                    "(with-redefs [some (fn [& _] :s)] (smk {:a {:id 1}} 1))",
                    ":s",
                ),
                ("(rfm [1 2])", "5"),
                ("(with-redefs [map (fn [& _] [5])] (rfm [1 2]))", "5"),
                ("(with-redefs [reduce (fn [& _] :r)] (rfm [1 2]))", ":r"),
                ("(ab1 -5)", "5"),
                (
                    "(with-redefs [clojure.core/__static* (fn [& _] :v)] (ab1 -5))",
                    ":v",
                ),
            ],
        );
    }

    #[test]
    fn reduce_shapes_decline_and_short_ranges_277() {
        // Multi-coll and non-literal maps decline the fold; short
        // ranges walk inline.
        rows_277(
            "(defn rf2 [a b] (reduce + 0 (map (fn [x y] (+ x y)) a b)))
             (defn rf3 [c] (reduce + 0 (map inc c)))
             (defn rf4 [c] (reduce + 0 (map (fn [x y] x) c)))
             (defn rr [n] (reduce (fn [a x] (+ a (* x x))) 0 (range n)))",
            &[
                ("(rf2 [1 2] [3 4])", "10"),
                ("(rf3 [1 2])", "5"),
                ("(rf4 [])", "0"),
                ("(rr 3)", "5"),
                ("(rr 10)", "285"),
            ],
        );
    }
}
