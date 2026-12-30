// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! The unboxed loop tier (#254, spec §1.8): a whole `loop` body
//! over scalars.
//!
//! The fused and flat tiers pay a boxed `Value` and a closure call
//! per operation; string and vector scans (Boyer-Moore and KMP
//! tables, their search loops) are nothing but such operations. A
//! loop whose body is a tree of `if`/`let`/nested `loop` forms over
//! `Int`/`Char`/`Bool` values compiles here into a program that
//! keeps the loop state, every `let` temp, and every nested loop's
//! state as tagged scalars ([`Sv`]), reads invariant locals in
//! place, and performs `assoc!`/`conj!`/`pop!` on transient vectors
//! where the source puts them: as statements anywhere in a body,
//! under `if`/`when`, and inside nested loops. Calls through vars
//! holding closures inline (the program enters only while each var
//! still holds its closure, see [`RootSite`]).
//!
//! Every operation answers exactly what its boxed op answers, or
//! nothing: a non-scalar read, an overflow, an out-of-range
//! index, a non-ASCII-safe miss, an invalid call site, or an
//! unsupported form. Everything runs in source order, and every
//! effect logs how to undo itself ([`Undo`]); the log clears at
//! each iteration's head. A miss undoes the iteration's effects,
//! newest first, writes the iteration's starting state back to the
//! registers, and hands the loop to the boxed tiers, which re-run
//! that iteration whole. Nothing else observes a transient while an
//! iteration runs (the program calls no code of its own), so results,
//! errors, evaluation order and redefinition behavior all come from
//! the ordinary road.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use std::sync::Arc;

use clj_value::{ExtensionValue, Transient, TransientKind, TransientVector, Value, ValueRef, Var};
use smallvec::SmallVec;

use crate::eval::Evaluator;
use crate::expr::{Arity, DirectCall, Expr, InlineCall, Pattern, VecPattern};
use crate::vm::{Frame, Loc};
use crate::vm_ops::{IntCtor, IntOp1, IntOp2, IntTest1, IntTest2, IntTestCtor, Site};

/// A scalar's kind.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum K {
    Int,
    Char,
    Bool,
    Double,
}

/// An unboxed scalar: its kind and payload (a char's code, a
/// boolean's 0/1, or a double's IEEE 754 bit pattern).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sv {
    pub k: K,
    pub v: i64,
}

impl Sv {
    const ZERO: Sv = Sv { k: K::Int, v: 0 };

    #[inline(always)]
    fn int(v: i64) -> Self {
        Sv { k: K::Int, v }
    }

    #[inline(always)]
    fn bool(b: bool) -> Self {
        Sv {
            k: K::Bool,
            v: i64::from(b),
        }
    }

    #[inline(always)]
    fn double(d: f64) -> Self {
        Sv {
            k: K::Double,
            v: d.to_bits() as i64,
        }
    }

    /// The scalar at a borrowed item (a packed one read without
    /// building its `Value`).
    #[inline(always)]
    fn of_ref(r: ValueRef<'_>) -> Option<Self> {
        match r {
            ValueRef::Int(n) => Some(Sv::int(n)),
            ValueRef::Double(d) => Some(Sv::double(d)),
            ValueRef::Char(c) => Some(Sv {
                k: K::Char,
                v: i64::from(u32::from(c)),
            }),
            ValueRef::Ref(v) => Sv::of(v),
            ValueRef::Str(_) => None,
        }
    }

    /// The scalar representation of a boxed primitive.
    #[inline(always)]
    #[must_use]
    pub fn of(v: &Value) -> Option<Self> {
        match v {
            Value::Int(n) => Some(Sv::int(*n)),
            Value::Char(c) => Some(Sv {
                k: K::Char,
                v: i64::from(u32::from(*c)),
            }),
            Value::Bool(b) => Some(Sv::bool(*b)),
            Value::Double(d) => Some(Sv::double(*d)),
            _ => None,
        }
    }

    fn value(self) -> Value {
        match self.k {
            K::Int => Value::Int(self.v),
            K::Char => char::from_u32(self.v as u32).map_or(Value::Nil, Value::Char),
            K::Bool => Value::Bool(self.v != 0),
            K::Double => Value::Double(f64::from_bits(self.v as u64)),
        }
    }

    #[inline(always)]
    fn int_of(self) -> Option<i64> {
        (self.k == K::Int).then_some(self.v)
    }

    #[inline(always)]
    fn f64_of(self) -> Option<f64> {
        match self.k {
            K::Double => Some(f64::from_bits(self.v as u64)),
            K::Int => Some(self.v as f64),
            _ => None,
        }
    }

    /// Clojure truth: only `false` is falsy among scalars.
    #[inline(always)]
    fn truthy(self) -> bool {
        self.k != K::Bool || self.v != 0
    }
}

/// A numeric cast (`int`, `long`, `double`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cast {
    Int,
    Long,
    Double,
}

/// Table row for a unary `java.lang.Math` op (`(method, shim, fn)`).
pub type MathUnarySpec = (&'static str, &'static str, fn(f64) -> f64);

/// Table row for a binary `java.lang.Math` op (`(method, shim, fn)`).
pub type MathBinarySpec = (&'static str, &'static str, fn(f64, f64) -> f64);

/// Unary `java.lang.Math` functions lowered as direct `f64 -> f64` shims
/// (single source of truth shared by VM scalar execution and AOT lowering).
pub const MATH_UNARY: &[MathUnarySpec] = &[
    ("exp", "rt_n_math_exp", f64::exp),
    ("log", "rt_n_math_log", libm::log),
    ("log10", "rt_n_math_log10", libm::log10),
    ("ceil", "rt_n_math_ceil", libm::ceil),
    ("floor", "rt_n_math_floor", libm::floor),
    ("sin", "rt_n_math_sin", libm::sin),
    ("cos", "rt_n_math_cos", libm::cos),
    ("tan", "rt_n_math_tan", libm::tan),
    ("asin", "rt_n_math_asin", libm::asin),
    ("acos", "rt_n_math_acos", libm::acos),
    ("atan", "rt_n_math_atan", libm::atan),
    ("sinh", "rt_n_math_sinh", libm::sinh),
    ("cosh", "rt_n_math_cosh", libm::cosh),
    ("tanh", "rt_n_math_tanh", libm::tanh),
    ("cbrt", "rt_n_math_cbrt", libm::cbrt),
];

/// Binary `java.lang.Math` functions lowered as direct `(f64, f64) -> f64` shims.
pub const MATH_BINARY: &[MathBinarySpec] = &[
    ("pow", "rt_n_math_pow", crate::classemu::math_pow),
    ("atan2", "rt_n_math_atan2", libm::atan2),
    ("hypot", "rt_n_math_hypot", libm::hypot),
];

/// A unary math operation over scalars (`abs`, `sqrt`, or a [`MATH_UNARY`] index).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MathOp1 {
    Abs,
    Sqrt,
    Unary(u8),
}

/// A binary math operation over scalars (a [`MATH_BINARY`] index).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MathOp2(pub u8);

/// A scalar expression.
#[derive(Clone)]
pub enum IExpr {
    /// A loop variable, `let` temp, or nested loop variable.
    Slot(usize),
    /// A local bound outside the loop, read in place.
    Loc(Loc),
    /// A top-level var read once at loop entry (scalar loops cannot rebind vars).
    Global(Var),
    Kst(Sv),
    Calc(Box<Calc>),
    Ctl(Box<Ctl>),
    /// An unsupported form: always misses.
    Deopt,
}

/// A computing operation.
#[derive(Clone)]
pub enum Calc {
    Op1(IntOp1, IExpr),
    Op2(IntOp2, IExpr, IExpr),
    Fp(FpCalc),
    /// Read a scalar at an index in an invariant collection.
    Index(Loc, IExpr, IndexRead),
    /// `(count coll)` over an invariant collection.
    Count(Loc),
    /// Item `j` of the vector at `coll[i]` (destructured `(let [[a b …] (nth coll i)] …)`
    /// nested `(nth (nth coll i) j)`, or `(get-in coll [i j])`).
    Nth2(Loc, IExpr, IExpr),
}

#[derive(Clone, Copy)]
pub enum IndexRead {
    Nth,
    Aget,
}

/// Floating-point, math, and numeric cast operations.
#[derive(Clone)]
pub enum FpCalc {
    /// Floating-point division (`/` with at least one `Double` operand).
    Div(IExpr, IExpr),
    Math1(MathOp1, IExpr),
    Math2(MathOp2, IExpr, IExpr),
    Cast(Cast, IExpr),
}

/// A control form in value position.
#[derive(Clone)]
pub enum Ctl {
    If(Cond, IExpr, IExpr),
    Let(Box<[(usize, IExpr)]>, IExpr),
    /// Statements, then the value (`(do stmt… x)`).
    Seq(Box<[Stmt]>, IExpr),
    /// A nested loop's value.
    Loop(Inner),
    /// A test as a boolean value.
    Test(Cond),
}

/// A branch test.
#[derive(Clone)]
pub enum Cond {
    Leaf(Cmp),
    Not(Box<Cond>),
    And(Box<Cond>, Box<Cond>),
    Or(Box<Cond>, Box<Cond>),
}

/// A comparison or truth test.
#[derive(Clone)]
pub enum Cmp {
    Truthy(IExpr),
    T1(IntTest1, IExpr),
    /// `<`/`<=`/`>`/`>=`/`==` over `Int`s.
    T2(IntTest2, IExpr, IExpr),
    /// `=` over two scalars of any kinds.
    Eq(IExpr, IExpr),
}

/// A transient vector mutation.
#[derive(Clone)]
pub enum Effect {
    /// `(assoc! t k v)` (`k` at most the count, which appends), or an
    /// owned `(assoc-in t [i k] v)` on row `i` (see [`Path`]).
    Assoc(Loc, Path, IExpr),
    /// `(conj! t v)`.
    Conj(Loc, IExpr),
    /// `(pop! t)`.
    Pop(Loc),
}

/// Where an [`Effect::Assoc`] stores: index `k` of the target, or
/// index `k` of the vector at index `i` (an owned loop variable's
/// `(assoc-in v [i k] x)`, see [`Host::owned_vectors`]. The current AOT
/// lowerer keeps row-path effects on the boxed loop path.
#[derive(Clone)]
pub enum Path {
    Flat(IExpr),
    Row(IExpr, IExpr),
}

impl Path {
    /// The one index of a flat path (`None` for a row's).
    #[must_use]
    pub fn flat(&self) -> Option<&IExpr> {
        match self {
            Path::Flat(k) => Some(k),
            Path::Row(..) => None,
        }
    }

    /// The path's index expressions, in source order.
    pub fn exprs(&self) -> impl Iterator<Item = &IExpr> {
        let (first, second) = match self {
            Path::Flat(k) => (k, None),
            Path::Row(i, k) => (i, Some(k)),
        };
        std::iter::once(first).chain(second)
    }
}

/// A form run for its effect, in source order.
#[derive(Clone)]
pub enum Stmt {
    Effect(Effect),
    /// `(if test then… else…)` over statements (`when`, `when-not`).
    If(Cond, Box<[Stmt]>, Box<[Stmt]>),
    Let(Box<[(usize, IExpr)]>, Box<[Stmt]>),
    /// A nested loop run for effect (its value dropped).
    Loop(Inner),
    /// A scalar expression computed for its misses (value dropped).
    Expr(IExpr),
}

/// A loop's exit value.
#[derive(Clone)]
pub enum ExitVal {
    Expr(IExpr),
    /// A literal (`nil`, a keyword …).
    Const(Value),
    /// A boxed local: a passthrough loop variable or an invariant
    /// (an outer loop's own variables are read from their slots,
    /// see [`Leaf::Exit`]).
    Box(Loc),
    /// An outer loop variable (its slot when scalar, else its
    /// register).
    Var(usize),
    /// An exit the boxed lowering evaluates when the loop ends (#271):
    /// its scalar form always misses and it reads only locals bound
    /// before the loop, so no scalar state (`(persistent! acc)` of a
    /// transient the loop fills). The VM's scalar loops deopt there.
    Boxed(Expr),
}

/// The end of one iteration.
#[derive(Clone)]
pub enum Leaf {
    /// `recur`: one operand per target (`None` passes the
    /// variable through unchanged).
    Recur(Box<[Option<IExpr>]>),
    Exit(ExitVal),
}

/// A loop body: a tree of tests, temps and statements ending in
/// leaves.
#[derive(Clone)]
pub enum Node {
    If(Cond, Box<Node>, Box<Node>),
    Let(Box<[(usize, IExpr)]>, Box<Node>),
    /// Statements, then the rest of the body.
    Seq(Box<[Stmt]>, Box<Node>),
    Leaf(Leaf),
    Deopt,
}

/// A nested loop used as a value.
#[derive(Clone)]
pub struct Inner {
    pub slots: Box<[usize]>,
    pub inits: Box<[IExpr]>,
    pub body: Node,
}

/// A slot of the program's scalar file.
type Sl = u16;

/// One straight-line step over slots.
#[derive(Clone, Copy)]
enum Step {
    Op1(IntOp1, Sl, Sl),
    Op2(IntOp2, Sl, Sl, Sl),
    Fp(FpStep),
    Mov(Sl, Sl),
    Set(Sl, bool),
}

/// Floating-point, math, and cast steps over slots.
#[derive(Clone, Copy)]
enum FpStep {
    Div(Sl, Sl, Sl),
    Math1(MathOp1, Sl, Sl),
    Math2(MathOp2, Sl, Sl, Sl),
    Cast(Cast, Sl, Sl),
}

/// A collection read: result, collection index (and index slot).
#[derive(Clone, Copy)]
enum Co {
    Nth(Sl, u16, Sl),
    Aget(Sl, u16, Sl),
    Count(Sl, u16),
    /// Result, collection index, outer index slot, inner index slot.
    Nth2(Sl, u16, Sl, Sl),
}

/// A branch test over slots.
#[derive(Clone, Copy)]
enum Br {
    T1(IntTest1, Sl),
    T2(IntTest2, Sl, Sl),
    Eq(Sl, Sl),
    Truthy(Sl),
}

/// One instruction. Jump targets are label ids until the program
/// is laid out, code indexes after.
#[derive(Clone, Copy)]
enum Ins {
    /// The outer loop's head: re-validate the call sites (and clear
    /// the undo log: the last iteration's effects stand).
    Top,
    Do(Step),
    Co(Co),
    /// Run an effect (the effect table index), logging its undo
    /// unless nothing after it can miss before the iteration ends
    /// (see [`mark_unlogged`]).
    Eff(u16, bool),
    /// Jump unless the test holds.
    Br(Br, u32),
    Jmp(u32),
    Exit(u16),
    Miss,
}

impl Ins {
    /// Point a computing instruction that writes slot `from` at slot
    /// `to` (moves and sets may be one of an `if`'s several writers,
    /// so only single-writer steps retarget).
    fn retarget(&mut self, from: Sl, to: Sl) -> bool {
        let d = match self {
            Ins::Do(
                Step::Op1(_, d, _)
                | Step::Op2(_, d, ..)
                | Step::Fp(
                    FpStep::Div(d, ..)
                    | FpStep::Math1(_, d, _)
                    | FpStep::Math2(_, d, ..)
                    | FpStep::Cast(_, d, _),
                ),
            )
            | Ins::Co(Co::Nth(d, ..) | Co::Aget(d, ..) | Co::Count(d, _) | Co::Nth2(d, ..)) => d,
            _ => return false,
        };
        let hit = *d == from;
        if hit {
            *d = to;
        }
        hit
    }
}

/// An effect over slots and a collection index.
enum EffI {
    Assoc(u16, Sl, Sl),
    /// [`Path::Row`]: row, index, value.
    AssocIn(u16, Sl, Sl, Sl),
    Conj(u16, Sl),
    Pop(u16),
}

/// How to undo one applied effect (plain data: a replaced or popped
/// item that is not an `Int` waits in [`Log::boxed`]).
#[derive(Clone, Copy)]
enum UndoOp {
    /// Drop this many appended items.
    Pops(usize),
    /// Put the replaced item back.
    Put(usize, Old),
    /// Put the replaced item of a row back.
    PutIn(usize, usize, Old),
    /// Append the popped item back.
    Push(Old),
}

/// An item an undo puts back: an `Int`, or a boxed item's index in
/// [`Log::boxed`].
#[derive(Clone, Copy)]
enum Old {
    Int(i64),
    Boxed(usize),
}

impl Old {
    /// `v` as an undo's item (one that is not an `Int` waits in
    /// `boxed`; rare: the tier's effects store scalars).
    fn of(v: Value, boxed: &mut Vec<Value>) -> Self {
        match v {
            Value::Int(n) => Old::Int(n),
            v => {
                boxed.push(v);
                Old::Boxed(boxed.len() - 1)
            }
        }
    }

    /// The item back (a boxed one taken from `boxed`).
    fn value(self, boxed: &mut [Value]) -> Value {
        match self {
            Old::Int(n) => Value::Int(n),
            Old::Boxed(i) => std::mem::replace(&mut boxed[i], Value::Nil),
        }
    }
}

/// One applied effect's undo, on its transient.
#[derive(Clone, Copy)]
struct Undo<'v> {
    t: &'v Transient,
    op: UndoOp,
}

/// An iteration's undo log: its undos (plain data, so clearing them
/// is free) and the items they put back that are not `Int`s.
#[derive(Default)]
struct Log<'v> {
    undos: Vec<Undo<'v>>,
    boxed: Vec<Value>,
}

/// The undo entries an iteration may log before it misses instead
/// (bounds the log's memory; runs of appends share one entry). A
/// program that fills it leaves the tier.
const MAX_UNDO: usize = 1024;

/// A program whose iterations average more undo entries than this,
/// over all its runs once [`HEAVY_AFTER`] iterations have run (judged
/// as a run ends), leaves the tier: its nested loops of effects cost
/// more logged than on their own programs, which the boxed tiers then
/// run. (One long run is not judged midway: a tree walk logs heavily
/// near its root and lightly after.)
const HEAVY_LOG: usize = 32;
const HEAVY_AFTER: usize = 1024;

/// An exit's value.
enum ExitI {
    Slot(Sl),
    Const(Value),
    Loc(Loc),
}

/// A compiled scalar loop (see the module docs).
pub(crate) struct ScalarLoop {
    /// Per loop target: whether its value lives in a slot.
    scalar: Box<[bool]>,
    /// Per loop target: whether the runner holds it as an owned
    /// transient (see [`own_vectors`]); whether some `recur` leaf runs
    /// without such an update.
    owned: Box<[bool]>,
    plain: bool,
    /// The slot file at entry: constants in place, zeros elsewhere.
    init: Box<[Sv]>,
    code: Box<[Ins]>,
    /// Invariant scalars, loaded at entry.
    loads: Box<[(Sl, Loc)]>,
    /// Invariant top-level globals, loaded at entry.
    globals: Box<[(Sl, Var)]>,
    colls: Box<[Loc]>,
    effs: Box<[EffI]>,
    exits: Box<[ExitI]>,
    sites: Box<[Site]>,
    /// The inlined callees' vars, each still holding its closure.
    roots: Box<[RootSite]>,
    /// The deepest inlined call nesting (the calls it stands for
    /// must fit under the call-depth limit).
    depth: usize,
    /// Whether some effect logs its undo (see [`mark_unlogged`]).
    logs: bool,
    /// The site-group id the sites validate under together.
    gid: usize,
    /// Iterations and undo entries over all runs, for [`weigh`].
    log_iters: AtomicUsize,
    logged: AtomicUsize,
    /// Entries and iterations (the boxed ones first), and the first
    /// runs and early misses, for [`judge`].
    entries: AtomicU32,
    iters: AtomicU32,
    runs: AtomicU32,
    misses: AtomicU32,
    off: AtomicBool,
}

/// Entries before a loop's average trip count is judged.
pub(crate) const JUDGE_AFTER: u32 = 32;

/// The average iterations per entry a loop needs to keep the tier
/// (measured: a one- or two-iteration loop costs more to enter than
/// its boxed iterations).
const MIN_TRIPS: u32 = 2;

/// A run that misses after finishing fewer iterations than this
/// wasted its entry and its undo: a program whose first
/// [`JUDGE_AFTER`] runs all end so leaves the tier (one long run
/// among them can pay for the rest).
const MISS_TRIPS: u32 = 8;

/// A collection resolved once per run (its local cannot change
/// while the loop runs).
enum Coll<'v> {
    Ascii(&'v [u8]),
    Str(&'v std::sync::Arc<str>),
    Vec(&'v clj_value::Vector),
    Window(&'v clj_value::SubVectorValue),
    Trans(&'v clj_value::Transient),
    Array(&'v clj_value::Array),
    Other,
}

fn coll_of(v: &Value) -> Coll<'_> {
    match v {
        Value::Str(s) if crate::coll::str_ascii(s) => Coll::Ascii(s.as_bytes()),
        Value::Str(s) => Coll::Str(s),
        Value::Vector(v) => Coll::Vec(v),
        Value::Transient(t) => Coll::Trans(t),
        Value::Array(a) => Coll::Array(a),
        _ => crate::lazy::as_subvector(v).map_or(Coll::Other, Coll::Window),
    }
}

/// The scalar at `coll[i]` (`nth`'s in-range answer, else `None`).
#[inline(always)]
fn nth(coll: &Coll<'_>, i: Sv) -> Option<Sv> {
    let idx = usize::try_from(i.int_of()?).ok()?;
    match coll {
        Coll::Ascii(b) => b.get(idx).map(|c| Sv {
            k: K::Char,
            v: i64::from(*c),
        }),
        Coll::Str(s) => crate::coll::str_char_at(s, idx).map(|c| Sv {
            k: K::Char,
            v: i64::from(u32::from(c)),
        }),
        Coll::Vec(v) => v.read_at(idx, Sv::of),
        Coll::Window(v) => {
            if idx >= v.len() {
                return None;
            }
            v.vec().read_at(v.start() + idx, Sv::of)
        }
        Coll::Trans(t) => match &*t.lock() {
            TransientKind::Vector(tv) => tv.read_at(idx, Sv::of),
            _ => None,
        },
        Coll::Array(_) | Coll::Other => None,
    }
}

fn aget(coll: &Coll<'_>, i: Sv) -> Option<Sv> {
    let Coll::Array(array) = coll else {
        return None;
    };
    let index = usize::try_from(i.int_of()?).ok()?;
    Sv::of(&crate::arrays::aget_fast(array, index)?)
}

/// A scalar at two vector indexes. Wider indexes take the general path,
/// where `get-in` narrows integer keys and `nth` checks them.
fn nth2(coll: &Coll<'_>, i: Sv, j: Sv) -> Option<Sv> {
    let idx = i32::try_from(i.int_of()?).and_then(usize::try_from).ok()?;
    let k = i32::try_from(j.int_of()?).and_then(usize::try_from).ok()?;
    let item = |v: &Value| match v {
        Value::Vector(inner) => inner.get_val_ref(k).and_then(Sv::of_ref),
        _ => None,
    };
    match coll {
        Coll::Vec(v) => v.read_at(idx, item),
        Coll::Trans(t) => vector(&mut t.lock())?.read_at(idx, item),
        _ => None,
    }
}

/// `count` of a string, vector, subvector, or transient vector.
fn count(coll: &Coll<'_>) -> Option<Sv> {
    let n = match coll {
        Coll::Ascii(b) => b.len(),
        Coll::Str(s) => crate::coll::str_utf16_len(s),
        Coll::Vec(v) => v.len(),
        Coll::Window(v) => v.len(),
        Coll::Trans(t) => match &*t.lock() {
            TransientKind::Vector(tv) => tv.len().ok()?,
            _ => return None,
        },
        Coll::Array(_) | Coll::Other => return None,
    };
    i64::try_from(n).ok().map(Sv::int)
}

/// `int`/`long`/`double` of a scalar.
#[inline(always)]
fn cast(c: Cast, x: Sv) -> Option<Sv> {
    match (c, x.k) {
        (Cast::Double, K::Int) => Some(Sv::double(x.v as f64)),
        (Cast::Double, K::Double) => Some(x),
        (Cast::Long, K::Int | K::Char) | (Cast::Int, K::Char) => Some(Sv::int(x.v)),
        (Cast::Int, K::Int) => i32::try_from(x.v).ok().map(|_| Sv::int(x.v)),
        (Cast::Long, K::Double) => cast_double_int(f64::from_bits(x.v as u64), true),
        (Cast::Int, K::Double) => cast_double_int(f64::from_bits(x.v as u64), false),
        _ => None,
    }
}

#[inline(always)]
fn cast_double_int(d: f64, long: bool) -> Option<Sv> {
    if d.is_nan() {
        return Some(Sv::int(0));
    }
    let in_range = if long {
        (-9223372036854775808.0..9223372036854775808.0).contains(&d)
    } else {
        (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&d)
    };
    in_range.then(|| Sv::int(d.trunc() as i64))
}

/// `assoc!` of a scalar (an `Int` keeps a packed buffer packed).
#[inline(always)]
fn store(tv: &mut TransientVector, i: usize, v: Sv) -> bool {
    match v {
        Sv { k: K::Int, v: n } => tv.assoc_int_opt(i, n),
        v => tv.assoc(i, v.value()).is_ok(),
    }
}

/// `conj!` of a scalar (an `Int` keeps a packed buffer packed).
#[inline(always)]
fn push(tv: &mut TransientVector, v: Sv) -> bool {
    match v {
        Sv { k: K::Int, v: n } => tv.conj_int_opt(n),
        v => tv.conj(v.value()).is_ok(),
    }
}

/// An `assoc!` index: an `int` (the native's `intValue` would
/// truncate a wider one, which the boxed road answers).
fn index(i: i64) -> Option<usize> {
    usize::try_from(i).ok().filter(|i| *i <= i32::MAX as usize)
}

/// An effect nothing after which can miss (so it needs no undo):
/// the natives' fast paths, which check the vector and the index and
/// change nothing when they fail. `false`: it cannot run.
#[inline(always)]
fn effect_bare(e: &EffI, s: &[Sv], colls: &[Coll<'_>]) -> bool {
    let (EffI::Assoc(c, ..) | EffI::AssocIn(c, ..) | EffI::Conj(c, _) | EffI::Pop(c)) = e;
    let Coll::Trans(t) = &colls[usize::from(*c)] else {
        return false;
    };
    let mut guard = t.lock();
    let Some(tv) = vector(&mut guard) else {
        return false;
    };
    match e {
        EffI::Conj(_, v) => push(tv, s[usize::from(*v)]),
        EffI::Assoc(_, k, v) => s[usize::from(*k)]
            .int_of()
            .and_then(index)
            .is_some_and(|i| store(tv, i, s[usize::from(*v)])),
        EffI::AssocIn(_, i, k, v) => cell(s, *i, *k)
            .is_some_and(|(i, k)| tv.assoc_in_row(i, k, s[usize::from(*v)].value()).is_some()),
        EffI::Pop(_) => tv.pop().is_ok(),
    }
}

/// A row effect's two `int` indexes (see [`index`]).
fn cell(s: &[Sv], i: Sl, k: Sl) -> Option<(usize, usize)> {
    let at = |x: Sl| s[usize::from(x)].int_of().and_then(index);
    Some((at(i)?, at(k)?))
}

/// Run one effect now and log its undo: `false` (nothing changed)
/// when it cannot run — it needs a live transient vector, an `int`
/// `assoc!` index of at most its count (the count appends), a
/// non-empty vector to `pop!`, and room in the log (checked before
/// the effect runs).
#[inline(never)]
fn effect_logged<'v>(e: &EffI, s: &[Sv], colls: &[Coll<'v>], log: &mut Log<'v>) -> bool {
    let (EffI::Assoc(c, ..) | EffI::AssocIn(c, ..) | EffI::Conj(c, _) | EffI::Pop(c)) = e;
    let (Coll::Trans(t), true) = (&colls[usize::from(*c)], log.undos.len() < MAX_UNDO) else {
        return false;
    };
    let mut guard = t.lock();
    let Some(tv) = vector(&mut guard) else {
        return false;
    };
    let op = logged(tv, e, s, &mut log.boxed);
    drop(guard);
    op.map(|op| log_undo(&mut log.undos, t, op)).is_some()
}

/// [`effect_logged`]'s effect: its undo, or `None` when it cannot
/// run (nothing changed).
fn logged(tv: &mut TransientVector, e: &EffI, s: &[Sv], boxed: &mut Vec<Value>) -> Option<UndoOp> {
    match e {
        EffI::Conj(_, v) => push(tv, s[usize::from(*v)]).then_some(UndoOp::Pops(1)),
        EffI::Assoc(_, k, v) => {
            let i = s[usize::from(*k)].int_of().and_then(index)?;
            logged_assoc(tv, i, s[usize::from(*v)], boxed)
        }
        EffI::AssocIn(_, i, k, v) => {
            let (i, k) = cell(s, *i, *k)?;
            let old = tv.assoc_in_row(i, k, s[usize::from(*v)].value())?;
            Some(UndoOp::PutIn(i, k, Old::of(old, boxed)))
        }
        EffI::Pop(_) => {
            let old = tv.nth_opt(tv.len().ok()?.checked_sub(1)?)?;
            tv.pop().is_ok().then(|| UndoOp::Push(Old::of(old, boxed)))
        }
    }
}

/// [`logged`]'s `assoc!` at index `i`: its undo, or `None` when the
/// store fails (nothing changed).
fn logged_assoc(
    tv: &mut TransientVector,
    i: usize,
    v: Sv,
    boxed: &mut Vec<Value>,
) -> Option<UndoOp> {
    // A packed-int buffer swaps in place.
    let swapped = match v {
        Sv { k: K::Int, v: n } => tv.swap_int(i, n),
        _ => None,
    };
    if let Some(old) = swapped {
        return Some(old.map_or(UndoOp::Pops(1), |o| UndoOp::Put(i, Old::Int(o))));
    }
    // `None` exactly when the index is the count (an append); past it
    // the store fails and nothing changes.
    let old = tv.nth_opt(i);
    store(tv, i, v).then(|| old.map_or(UndoOp::Pops(1), |old| UndoOp::Put(i, Old::of(old, boxed))))
}

/// Log an undo, folding an append into the run of appends to the
/// same transient just before it.
fn log_undo<'v>(log: &mut Vec<Undo<'v>>, t: &'v Transient, op: UndoOp) {
    if matches!(op, UndoOp::Pops(1)) {
        if let Some(Undo {
            t: last,
            op: UndoOp::Pops(k),
        }) = log.last_mut()
        {
            if std::ptr::eq(*last, t) {
                *k += 1;
                return;
            }
        }
    }
    log.push(Undo { t, op });
}

/// Undo an iteration's effects, newest first (each inverse runs on
/// the state its effect left, so it cannot fail).
fn rollback(log: &mut Log<'_>) {
    while let Some(Undo { t, op }) = log.undos.pop() {
        let _ = undo(t, op, &mut log.boxed);
    }
    log.boxed.clear();
}

/// One effect's inverse (on the vector the effect ran on).
fn undo(t: &Transient, op: UndoOp, boxed: &mut [Value]) -> Option<()> {
    let mut guard = t.lock();
    let tv = vector(&mut guard)?;
    match op {
        UndoOp::Pops(k) => (0..k).try_for_each(|_| tv.pop()).ok(),
        UndoOp::Put(i, v) => tv.assoc(i, v.value(boxed)).ok(),
        UndoOp::PutIn(i, k, v) => tv.assoc_in_row(i, k, v.value(boxed)).map(drop),
        UndoOp::Push(v) => tv.conj(v.value(boxed)).ok(),
    }
}

/// A transient's vector (`None` for a map or a set).
fn vector(k: &mut TransientKind) -> Option<&mut TransientVector> {
    match k {
        TransientKind::Vector(tv) => Some(tv),
        _ => None,
    }
}

#[inline(always)]
fn test1_sv(op: IntTest1, a: Sv) -> Option<bool> {
    match a.k {
        K::Int => Some(op.test(a.v)),
        K::Double => {
            let d = f64::from_bits(a.v as u64);
            Some(match op {
                IntTest1::Zero => d == 0.0,
                IntTest1::Pos => d > 0.0,
                IntTest1::Neg => d < 0.0,
            })
        }
        _ => None,
    }
}

#[inline(always)]
fn test2_sv(op: IntTest2, a: Sv, b: Sv) -> Option<bool> {
    if a.k == K::Int && b.k == K::Int {
        return Some(op.test(a.v, b.v));
    }
    let (x, y) = (a.f64_of()?, b.f64_of()?);
    Some(match op {
        IntTest2::Lt => x < y,
        IntTest2::Lte => x <= y,
        IntTest2::Gt => x > y,
        IntTest2::Gte => x >= y,
        _ => x == y,
    })
}

#[inline(always)]
fn eq_sv(a: Sv, b: Sv) -> bool {
    if a.k != b.k {
        return false;
    }
    if a.k == K::Double {
        f64::from_bits(a.v as u64) == f64::from_bits(b.v as u64)
    } else {
        a.v == b.v
    }
}

#[inline(always)]
fn branch(b: Br, s: &[Sv]) -> Option<bool> {
    let at = |x: Sl| s[usize::from(x)];
    match b {
        Br::T1(op, a) => test1_sv(op, at(a)),
        Br::T2(op, a, b) => test2_sv(op, at(a), at(b)),
        Br::Eq(a, b) => Some(eq_sv(at(a), at(b))),
        Br::Truthy(a) => Some(at(a).truthy()),
    }
}

#[inline(always)]
fn op1_sv(op: IntOp1, a: Sv) -> Option<Sv> {
    match a.k {
        K::Int => Some(Sv::int(op.apply(a.v)?)),
        K::Double => {
            let d = f64::from_bits(a.v as u64);
            Some(Sv::double(match op {
                IntOp1::Inc | IntOp1::UInc => d + 1.0,
                IntOp1::Dec | IntOp1::UDec => d - 1.0,
                IntOp1::Negate | IntOp1::UNegate => -d,
                IntOp1::BitNot => return None,
            }))
        }
        _ => None,
    }
}

#[inline(always)]
fn op2_sv(op: IntOp2, a: Sv, b: Sv) -> Option<Sv> {
    if a.k == K::Int && b.k == K::Int {
        return Some(Sv::int(op.apply(a.v, b.v)?));
    }
    let (x, y) = (a.f64_of()?, b.f64_of()?);
    float_op2_sv(op, a, b, x, y)
}

#[inline(always)]
fn float_op2_sv(op: IntOp2, a: Sv, b: Sv, x: f64, y: f64) -> Option<Sv> {
    match op {
        IntOp2::Add | IntOp2::UAdd => Some(Sv::double(x + y)),
        IntOp2::Sub | IntOp2::USub => Some(Sv::double(x - y)),
        IntOp2::Mul | IntOp2::UMul => Some(Sv::double(x * y)),
        IntOp2::Max => Some(if x.is_nan() || x > y { a } else { b }),
        IntOp2::Min => Some(if x.is_nan() || x < y { a } else { b }),
        _ => None,
    }
}

#[inline(always)]
fn div_sv(a: Sv, b: Sv) -> Option<Sv> {
    if a.k != K::Double && b.k != K::Double {
        return None;
    }
    Some(Sv::double(a.f64_of()? / b.f64_of()?))
}

#[inline(always)]
fn math1_sv(op: MathOp1, a: Sv) -> Option<Sv> {
    match op {
        MathOp1::Abs => match a.k {
            K::Int => Some(Sv::int(a.v.wrapping_abs())),
            K::Double => Some(Sv::double(f64::from_bits(a.v as u64).abs())),
            _ => None,
        },
        MathOp1::Sqrt => Some(Sv::double(a.f64_of()?.sqrt())),
        MathOp1::Unary(i) => Some(Sv::double((MATH_UNARY[usize::from(i)].2)(a.f64_of()?))),
    }
}

#[inline(always)]
fn math2_sv(op: MathOp2, a: Sv, b: Sv) -> Option<Sv> {
    let (x, y) = (a.f64_of()?, b.f64_of()?);
    Some(Sv::double((MATH_BINARY[usize::from(op.0)].2)(x, y)))
}

#[inline(always)]
fn step(st: Step, s: &mut [Sv]) -> Option<()> {
    let at = |s: &[Sv], x: Sl| s[usize::from(x)];
    let (d, v) = match st {
        Step::Op1(op, d, a) => (d, op1_sv(op, at(s, a))?),
        Step::Op2(op, d, a, b) => (d, op2_sv(op, at(s, a), at(s, b))?),
        Step::Fp(fp) => step_fp(fp, s)?,
        Step::Mov(d, a) => (d, at(s, a)),
        Step::Set(d, b) => (d, Sv::bool(b)),
    };
    s[usize::from(d)] = v;
    Some(())
}

#[inline(always)]
fn step_fp(fp: FpStep, s: &[Sv]) -> Option<(Sl, Sv)> {
    let at = |x: Sl| s[usize::from(x)];
    match fp {
        FpStep::Div(d, a, b) => Some((d, div_sv(at(a), at(b))?)),
        FpStep::Math1(op, d, a) => Some((d, math1_sv(op, at(a))?)),
        FpStep::Math2(op, d, a, b) => Some((d, math2_sv(op, at(a), at(b))?)),
        FpStep::Cast(c, d, a) => Some((d, cast(c, at(a))?)),
    }
}

#[inline(always)]
fn co_step(co: Co, s: &mut [Sv], colls: &[Coll<'_>]) -> Option<()> {
    let (d, v) = match co {
        Co::Nth(d, c, i) => (d, nth(&colls[usize::from(c)], s[usize::from(i)])?),
        Co::Aget(d, c, i) => (d, aget(&colls[usize::from(c)], s[usize::from(i)])?),
        Co::Nth2(d, c, i, j) => (
            d,
            nth2(&colls[usize::from(c)], s[usize::from(i)], s[usize::from(j)])?,
        ),
        Co::Count(d, c) => (d, count(&colls[usize::from(c)])?),
    };
    s[usize::from(d)] = v;
    Some(())
}

fn exit_value(x: &ExitI, s: &[Sv], f: &Frame<'_>) -> Value {
    match x {
        ExitI::Slot(v) => s[usize::from(*v)].value(),
        ExitI::Const(v) => v.clone(),
        ExitI::Loc(l) => f.get(*l).clone(),
    }
}

/// An effect, logged or not (see [`mark_unlogged`]).
#[inline(never)]
fn effect<'v>(e: &EffI, logged: bool, s: &[Sv], colls: &[Coll<'v>], log: &mut Log<'v>) -> bool {
    if logged {
        effect_logged(e, s, colls, log)
    } else {
        effect_bare(e, s, colls)
    }
}

/// The loop head: in a program that logs (`LOGS`), the last
/// iteration's effects stand (the log clears, its entries counted for
/// [`weigh`]); then [`head`].
#[inline(always)]
fn top<const COUNT: bool, const LOGS: bool>(
    ev: &Evaluator,
    w: &mut Watch,
    log: &mut Log<'_>,
    pc: usize,
) -> Option<usize> {
    if LOGS {
        w.iters += 1;
        if !log.undos.is_empty() {
            w.logged += log.undos.len();
            log.undos.clear();
            log.boxed.clear();
        }
    }
    head::<COUNT>(ev, w, pc)
}

/// After a run of a program that logs: count its iterations and
/// undo entries, and send a program that logs heavily (see
/// [`HEAVY_LOG`]) to the boxed tiers for good.
fn weigh(sc: &ScalarLoop, w: &Watch) {
    let iters = sc.log_iters.fetch_add(w.iters, Ordering::Relaxed) + w.iters;
    let logged = sc.logged.fetch_add(w.logged, Ordering::Relaxed) + w.logged;
    if iters >= HEAVY_AFTER && logged > HEAVY_LOG * iters {
        sc.off.store(true, Ordering::Relaxed);
    }
}

/// The loop head: count the trip while judging (the trips before it
/// belong to finished iterations), and go on unless the direct
/// snapshot moved (another thread redefined a var, or this one's
/// bindings changed), which hands the loop back to the boxed road,
/// where every call validates itself.
#[inline(always)]
fn head<const COUNT: bool>(ev: &Evaluator, w: &mut Watch, pc: usize) -> Option<usize> {
    if COUNT {
        w.done = w.trips;
        w.trips += 1;
    }
    (ev.direct_snapshot() == w.snap).then_some(pc + 1)
}

/// A run's bookkeeping: the direct snapshot the sites validated
/// under at entry; while judging, the trips begun and those
/// finished; and (in a program that logs) the iterations begun and
/// the undo entries they logged.
struct Watch {
    snap: (u64, u64),
    trips: u32,
    done: u32,
    iters: usize,
    logged: usize,
}

/// Run the program from its head: the loop's value, or `None` at
/// the first miss (the state slots then hold the iteration's start,
/// and `log` its effects). `COUNT` also counts the iterations begun
/// (for [`judge`]); `LOGS`: the program has logged effects.
#[inline(never)]
fn exec<'v, const COUNT: bool, const LOGS: bool>(
    sc: &ScalarLoop,
    ev: &mut Evaluator,
    f: &Frame<'_>,
    s: &mut [Sv],
    colls: &[Coll<'v>],
    log: &mut Log<'v>,
    w: &mut Watch,
) -> Option<Value> {
    let mut pc = 0usize;
    loop {
        let next = match sc.code[pc] {
            Ins::Do(st) => step(st, s).map(|()| pc + 1),
            Ins::Co(co) => co_step(co, s, colls).map(|()| pc + 1),
            Ins::Eff(e, logged) => {
                effect(&sc.effs[usize::from(e)], logged, s, colls, log).then_some(pc + 1)
            }
            Ins::Br(b, t) => branch(b, s).map(|holds| if holds { pc + 1 } else { t as usize }),
            Ins::Jmp(t) => Some(t as usize),
            Ins::Top => top::<COUNT, LOGS>(ev, w, log, pc),
            Ins::Exit(x) => return Some(exit_value(&sc.exits[usize::from(x)], s, f)),
            Ins::Miss => None,
        };
        pc = next?;
    }
}

/// Run the loop on scalars from its bound registers: `Some` is the
/// loop's value; `None` leaves the registers at the start of the
/// iteration that missed, for the boxed tiers to resume.
#[inline(never)]
fn run(ev: &mut Evaluator, f: &mut Frame<'_>, sc: &ScalarLoop, targets: &[usize]) -> Option<Value> {
    // A program that recurs only through owned updates runs only when
    // they may convert (the boxed tiers are cheaper for short loops).
    if !sc.plain && !own_worth(sc) {
        return None;
    }
    let mut buf: SmallVec<[Sv; 16]> = SmallVec::from_slice(&sc.init);
    let s: &mut [Sv] = &mut buf;
    for (p, r) in targets.iter().enumerate() {
        if sc.scalar[p] {
            s[p] = Sv::of(&f.regs[*r])?;
        }
    }
    load_scalar_inputs(ev, f, sc, s)?;
    if !may_enter(ev, sc) {
        return None;
    }
    let swapped = own_vectors(f, sc, targets)?;
    let out = run_program(ev, f, sc, s);
    let out = release_vectors(f, swapped, out);
    if out.is_none() {
        for (p, r) in targets.iter().enumerate() {
            if sc.scalar[p] {
                f.regs[*r] = s[p].value();
            }
        }
    }
    out
}

/// Hold each owned loop variable (see [`Host::owned_vectors`]) that is
/// a vector no other place holds (nothing can then observe the swap,
/// identity included), and short enough for the loop's usual trips to
/// repay the copy a trie's items take, as a transient over its items,
/// so its persistent updates run in place. Any other value stays: an
/// update on it misses, which the boxed road answers. `None` (nothing
/// changed) when one holds a transient, which a persistent op must
/// not touch; else the registers swapped, with their transients.
fn own_vectors(f: &mut Frame<'_>, sc: &ScalarLoop, targets: &[usize]) -> Option<Swapped> {
    let owned: SmallVec<[usize; 4]> = sc
        .owned
        .iter()
        .zip(targets)
        .filter(|(o, _)| **o)
        .map(|(_, r)| *r)
        .collect();
    if owned
        .iter()
        .any(|r| matches!(f.regs[*r], Value::Transient(_)))
    {
        return None;
    }
    let worth = own_worth(sc);
    let span = OWN_SPAN + OWN_PER_TRIP * own_trips(sc) as usize;
    let mut swapped = SmallVec::new();
    for r in owned {
        f.regs[r] = match std::mem::replace(&mut f.regs[r], Value::Nil) {
            Value::Vector(v) if worth && v.is_unique() && v.len() <= span => {
                let meta = v.meta().cloned();
                let tv = clj_value::TransientVector::from_vector_owned(v);
                let t = clj_value::Transient::with_meta(clj_value::TransientKind::Vector(tv), meta);
                swapped.push((r, t.clone()));
                Value::Transient(t)
            }
            other => other,
        };
    }
    Some(swapped)
}

/// The registers [`own_vectors`] swapped, with the transients they got.
type Swapped = SmallVec<[(usize, clj_value::Transient); 4]>;

/// Vectors an owned loop variable may hold beyond [`OWN_PER_TRIP`] per
/// usual trip (a trie's items copy in and out once per entry).
const OWN_SPAN: usize = 1024;
const OWN_PER_TRIP: usize = 32;

/// The usual trips per entry a loop needs before its owned variables
/// convert: the conversion and the tier's setup cost about as much as
/// that many boxed iterations save.
const OWN_MIN_TRIPS: u32 = 24;

/// The loop's average trips per entry so far (judged entries and the
/// boxed history, see [`judge`]).
fn own_trips(sc: &ScalarLoop) -> u32 {
    sc.iters.load(Ordering::Relaxed) / sc.entries.load(Ordering::Relaxed).max(1)
}

/// Whether the loop's owned variables may convert: no history yet, or
/// [`OWN_MIN_TRIPS`] per entry.
fn own_worth(sc: &ScalarLoop) -> bool {
    sc.entries.load(Ordering::Relaxed) == 0 || own_trips(sc) >= OWN_MIN_TRIPS
}

/// Turn the `swapped` registers back into the vectors they stand for
/// (see [`own_vectors`]), the loop's value included when it is one.
fn release_vectors(f: &mut Frame<'_>, swapped: Swapped, mut out: Option<Value>) -> Option<Value> {
    for (r, t) in swapped {
        let in_out = matches!(&out, Some(Value::Transient(x)) if x.same_cell(&t));
        let v = owned_vector(t);
        out = if in_out { Some(v.clone()) } else { out };
        f.regs[r] = v;
    }
    out
}

/// The vector an owned transient (see [`own_vectors`]) stands for
/// (nothing else reaches it, so it is live and holds a vector).
fn owned_vector(t: clj_value::Transient) -> Value {
    let meta = t.source_meta().cloned();
    let frozen = vector(&mut t.lock()).and_then(|tv| tv.persistent().ok());
    frozen.map_or(Value::Transient(t), |v| Value::Vector(v.with_meta(meta)))
}

/// Run the program over a loaded slot file; a miss undoes the
/// missed iteration's effects.
fn run_program(ev: &mut Evaluator, f: &Frame<'_>, sc: &ScalarLoop, s: &mut [Sv]) -> Option<Value> {
    let mut w = Watch {
        snap: ev.direct_snapshot(),
        trips: 0,
        done: 0,
        iters: 0,
        logged: 0,
    };
    let colls: SmallVec<[Coll<'_>; 8]> = sc.colls.iter().map(|l| coll_of(f.get(*l))).collect();
    let mut log = Log::default();
    // Trips are counted only while the loop is being judged.
    let judging = sc.runs.load(Ordering::Relaxed) < JUDGE_AFTER;
    let (c, l) = (&colls[..], &mut log);
    let out = match (judging, sc.logs) {
        (true, true) => exec::<true, true>(sc, ev, f, s, c, l, &mut w),
        (true, false) => exec::<true, false>(sc, ev, f, s, c, l, &mut w),
        (false, true) => exec::<false, true>(sc, ev, f, s, c, l, &mut w),
        (false, false) => exec::<false, false>(sc, ev, f, s, c, l, &mut w),
    };
    if judging {
        judge(sc, out.is_some(), &w);
    }
    if sc.logs {
        weigh(sc, &w);
    }
    if out.is_none() {
        // A full log: this program logs too much to stay.
        if log.undos.len() >= MAX_UNDO {
            sc.off.store(true, Ordering::Relaxed);
        }
        rollback(&mut log);
    }
    out
}

/// Load captured scalars and dereference globals in the current evaluator.
fn load_scalar_inputs(
    ev: &mut Evaluator,
    frame: &Frame<'_>,
    sc: &ScalarLoop,
    slots: &mut [Sv],
) -> Option<()> {
    for (slot, loc) in &sc.loads {
        slots[usize::from(*slot)] = Sv::of(frame.get(*loc))?;
    }
    for (slot, var) in &sc.globals {
        slots[usize::from(*slot)] = Sv::of(&ev.deref_var_cached(var.id, &var.sym))?;
    }
    Some(())
}

pub(crate) struct ScalarFunction {
    scalar: ScalarLoop,
    dot: Option<[DotRead; 2]>,
    scale: Option<Sl>,
}

#[inline(never)]
pub(crate) fn run_scalar_call(
    ev: &mut Evaluator,
    frame: &Frame<'_>,
    plan: &ScalarFunction,
) -> Option<Value> {
    if plan.scalar.code.len() < 8 {
        return None;
    }
    run_scalar_value(ev, frame, plan)
}

pub(crate) fn run_scalar_value(
    ev: &mut Evaluator,
    frame: &Frame<'_>,
    plan: &ScalarFunction,
) -> Option<Value> {
    let sc = &plan.scalar;
    let snap = ev.direct_snapshot();
    if !may_enter(ev, sc) {
        return None;
    }
    let mut slots: SmallVec<[Sv; 64]> = SmallVec::from_slice(&sc.init);
    for (index, used) in sc.scalar.iter().copied().enumerate() {
        if used {
            slots[index] = Sv::of(frame.get(Loc::Reg(index)))?;
        }
    }
    load_scalar_inputs(ev, frame, sc, &mut slots)?;
    let colls: SmallVec<[Coll<'_>; 8]> = sc.colls.iter().map(|l| coll_of(frame.get(*l))).collect();
    if !immutable_reads(&colls) {
        return None;
    }
    let mut watch = Watch {
        snap,
        trips: 0,
        done: 0,
        iters: 0,
        logged: 0,
    };
    let result = exec::<false, false>(
        sc,
        ev,
        frame,
        &mut slots,
        &colls,
        &mut Log::default(),
        &mut watch,
    )?;
    (ev.direct_snapshot() == snap).then_some(result)
}

fn immutable_reads(colls: &[Coll<'_>]) -> bool {
    colls.iter().all(|c| {
        matches!(
            c,
            Coll::Ascii(_) | Coll::Str(_) | Coll::Vec(_) | Coll::Window(_)
        )
    })
}

/// Attempt a pure range fold. On a miss, the caller can restart the
/// general reduction because this program observes immutable inputs only.
pub(crate) fn run_reduce(
    ev: &mut Evaluator,
    frame: &Frame<'_>,
    plan: &ScalarFunction,
    acc: &Value,
    mut index: i64,
    step: i64,
    count: usize,
) -> Option<Value> {
    let sc = &plan.scalar;
    let mut acc = Sv::of(acc)?;
    let snap = ev.direct_snapshot();
    if !may_enter(ev, sc) {
        return None;
    }
    let mut watch = Watch {
        snap,
        trips: 0,
        done: 0,
        iters: 0,
        logged: 0,
    };
    let mut slots: SmallVec<[Sv; 16]> = SmallVec::from_slice(&sc.init);
    load_scalar_inputs(ev, frame, sc, &mut slots)?;
    let colls: SmallVec<[Coll<'_>; 8]> = sc.colls.iter().map(|l| coll_of(frame.get(*l))).collect();
    if !immutable_reads(&colls) {
        return None;
    }
    if let (Some(dot), K::Double) = (plan.dot, acc.k) {
        if let Some(out) = reduce_double_dot(dot, acc, index, step, count, &slots, &colls) {
            return (ev.direct_snapshot() == watch.snap).then_some(out);
        }
    }
    let mut log = Log::default();
    for _ in 0..count {
        slots[0] = acc;
        slots[1] = Sv::int(index);
        let result = exec::<false, false>(sc, ev, frame, &mut slots, &colls, &mut log, &mut watch)?;
        acc = Sv::of(&result)?;
        index = index.wrapping_add(step);
    }
    (ev.direct_snapshot() == watch.snap).then(|| acc.value())
}

pub(crate) fn run_reverse_fold(
    ev: &mut Evaluator,
    frame: &Frame<'_>,
    plan: &ScalarFunction,
    acc: &Value,
    items: &[f64],
) -> Option<Value> {
    let scale = usize::from(plan.scale?);
    let sc = &plan.scalar;
    let Value::Double(initial) = *acc else {
        return None;
    };
    let snap = ev.direct_snapshot();
    if !may_enter(ev, sc) {
        return None;
    }
    let mut slots: SmallVec<[Sv; 16]> = SmallVec::from_slice(&sc.init);
    load_scalar_inputs(ev, frame, sc, &mut slots)?;
    let factor = slots[scale].f64_of()?;
    let result = reverse_scale_add(initial, factor, items);
    (ev.direct_snapshot() == snap).then_some(Value::Double(result))
}

pub(crate) fn reverse_scale_add(initial: f64, factor: f64, items: &[f64]) -> f64 {
    items
        .iter()
        .rev()
        .fold(initial, |acc, &item| acc * factor + item)
}

/// The straight-line double fold `(+ (* acc factor) item)` in its
/// original operand order. The factor is a constant or a captured scalar.
fn double_scale_add(code: &[Ins], out: Sl) -> Option<Sl> {
    let [
        Ins::Do(Step::Op2(IntOp2::Mul, product, 0, scale)),
        Ins::Do(Step::Op2(IntOp2::Add, result, addend, 1)),
        Ins::Exit(0),
    ] = code
    else {
        return None;
    };
    (*product == *addend && *result == out && *scale > 1 && ![product, result].contains(&scale))
        .then_some(*scale)
}

/// The two packed reads in a sequential sum of products. Analyze the
/// shape once, when the reducer is compiled.
fn double_dot(code: &[Ins], out: Sl) -> Option<[DotRead; 2]> {
    let [
        Ins::Co(a),
        Ins::Co(b),
        Ins::Do(Step::Op2(IntOp2::Mul, product, lhs, rhs)),
        Ins::Do(Step::Op2(IntOp2::Add, result, 0, addend)),
        Ins::Exit(0),
    ] = code
    else {
        return None;
    };
    let (ad, a) = DotRead::from_read(*a)?;
    let (bd, b) = DotRead::from_read(*b)?;
    let written = [0, ad, bd, *product, *result];
    if *lhs != ad
        || *rhs != bd
        || addend != product
        || *result != out
        || !a.invariant_indices(&written)
        || !b.invariant_indices(&written)
    {
        return None;
    }
    Some([a, b])
}

fn reduce_double_dot(
    [a, b]: [DotRead; 2],
    acc: Sv,
    mut index: i64,
    step: i64,
    count: usize,
    slots: &[Sv],
    colls: &[Coll<'_>],
) -> Option<Value> {
    let mut total = acc.f64_of()?;
    for _ in 0..count {
        let x = a.item(index, slots, colls)?;
        let y = b.item(index, slots, colls)?;
        total += x * y;
        index = index.wrapping_add(step);
    }
    Some(Value::Double(total))
}

#[derive(Clone, Copy)]
struct DotRead {
    coll: u16,
    index: Sl,
    column: Option<Sl>,
}

impl DotRead {
    fn from_read(read: Co) -> Option<(Sl, Self)> {
        let (dest, coll, index, column) = match read {
            Co::Nth(dest, coll, index) => (dest, coll, index, None),
            Co::Nth2(dest, coll, index, column) => (dest, coll, index, Some(column)),
            _ => return None,
        };
        Some((
            dest,
            Self {
                coll,
                index,
                column,
            },
        ))
    }

    fn invariant_indices(self, written: &[Sl]) -> bool {
        !written.contains(&self.index) && self.column.is_none_or(|c| !written.contains(&c))
    }

    #[inline]
    fn item(self, index: i64, slots: &[Sv], colls: &[Coll<'_>]) -> Option<f64> {
        let Coll::Vec(vector) = colls[usize::from(self.coll)] else {
            return None;
        };
        let i = dot_index(self.index, index, slots)?;
        let Some(column) = self.column else {
            return vector.as_flat_doubles()?.get(i).copied();
        };
        let Value::Vector(row) = vector.get_ref(i)? else {
            return None;
        };
        row.as_flat_doubles()?
            .get(dot_index(column, index, slots)?)
            .copied()
    }
}

#[inline]
fn dot_index(slot: Sl, index: i64, slots: &[Sv]) -> Option<usize> {
    let n = if slot == 1 {
        index
    } else {
        slots[usize::from(slot)].int_of()?
    };
    i32::try_from(n).and_then(usize::try_from).ok()
}

/// Whether a run may start: the sites validate (one cached verdict
/// per evaluator for the whole group) and the calls the program
/// inlines fit under the call-depth limit.
fn may_enter(ev: &mut Evaluator, sc: &ScalarLoop) -> bool {
    let valid = |ev: &mut Evaluator| {
        sc.sites.iter().all(|s| s.valid(ev)) && sc.roots.iter().all(|r| r.valid(ev))
    };
    ev.calls_fit(sc.depth) && ev.group_valid(sc.gid, valid)
}

/// Count one of the program's first [`JUDGE_AFTER`] runs. After as
/// many entries (the loop's boxed ones first, see [`compile`]), a
/// loop averaging under [`MIN_TRIPS`] iterations per entry stops
/// entering the tier (its setup costs more than the boxed iterations
/// it replaces); so does a program whose first runs all miss early
/// (see [`MISS_TRIPS`]).
fn judge(sc: &ScalarLoop, finished: bool, w: &Watch) {
    let entries = sc.entries.fetch_add(1, Ordering::Relaxed) + 1;
    let iters = sc
        .iters
        .fetch_add(w.trips, Ordering::Relaxed)
        .saturating_add(w.trips);
    let early = u32::from(!finished && w.done < MISS_TRIPS);
    let misses = sc.misses.fetch_add(early, Ordering::Relaxed) + early;
    let runs = sc.runs.fetch_add(1, Ordering::Relaxed) + 1;
    let short = entries == JUDGE_AFTER && iters < MIN_TRIPS * JUDGE_AFTER;
    if short || (runs == JUDGE_AFTER && misses == JUDGE_AFTER) {
        sc.off.store(true, Ordering::Relaxed);
    }
}

/// [`run`] when the loop has a scalar program still in use.
pub(crate) fn try_run(
    ev: &mut Evaluator,
    f: &mut Frame<'_>,
    sc: Option<&ScalarLoop>,
    targets: &[usize],
) -> Option<Value> {
    let sc = sc.filter(|sc| !sc.off.load(Ordering::Relaxed))?;
    run(ev, f, sc, targets)
}

/// Where a lowered leaf jumps back to.
enum Ctx<'a> {
    Outer,
    Inner {
        slots: &'a [usize],
        head: u32,
        /// The loop value's slot (`None`: a statement loop).
        dst: Option<Sl>,
        after: u32,
    },
}

/// Lowers a body tree to straight-line code (see [`Ins`]). An
/// unsupported form lowers to [`Ins::Miss`] where it would run
/// (control never passes a miss, so the code after it is dead).
struct Lower<'b> {
    code: Vec<Ins>,
    nslots: usize,
    consts: Vec<(Sl, Sv)>,
    loads: Vec<(Sl, Loc)>,
    globals: Vec<(Sl, Var)>,
    colls: Vec<Loc>,
    effs: Vec<EffI>,
    exits: Vec<ExitI>,
    labels: Vec<u32>,
    scalar: &'b [bool],
    targets: &'b [usize],
}

impl<'a> Lower<'a> {
    fn new(nslots: usize, scalar: &'a [bool], targets: &'a [usize]) -> Self {
        Self {
            code: Vec::new(),
            nslots,
            consts: Vec::new(),
            loads: Vec::new(),
            globals: Vec::new(),
            colls: Vec::new(),
            effs: Vec::new(),
            exits: Vec::new(),
            labels: vec![0],
            scalar,
            targets,
        }
    }

    /// Slot, effect, exit and collection ids are written as `u16`s.
    fn ids_fit(&self) -> bool {
        let ids = self
            .nslots
            .max(self.effs.len())
            .max(self.exits.len())
            .max(self.colls.len());
        ids < usize::from(Sl::MAX)
    }

    /// A fresh slot (indexes wrap past `Sl::MAX`; [`compile`]
    /// rejects such programs).
    fn sl(&mut self) -> Sl {
        let s = self.nslots;
        self.nslots += 1;
        s as Sl
    }

    fn label(&mut self) -> u32 {
        self.labels.push(u32::MAX);
        (self.labels.len() - 1) as u32
    }

    fn place(&mut self, l: u32) {
        self.labels[l as usize] = self.code.len() as u32;
    }

    fn emit(&mut self, st: Step) {
        self.code.push(Ins::Do(st));
    }

    fn coll(&mut self, l: Loc) -> u16 {
        let i = self
            .colls
            .iter()
            .position(|c| loc_eq(*c, l))
            .unwrap_or_else(|| {
                self.colls.push(l);
                self.colls.len() - 1
            });
        i as u16
    }

    fn load(&mut self, l: Loc) -> Sl {
        if let Some((s, _)) = self.loads.iter().find(|(_, c)| loc_eq(*c, l)) {
            return *s;
        }
        let s = self.sl();
        self.loads.push((s, l));
        s
    }

    fn global(&mut self, var: &Var) -> Sl {
        if let Some((s, _)) = self.globals.iter().find(|(_, v)| v.id == var.id) {
            return *s;
        }
        let s = self.sl();
        self.globals.push((s, var.clone()));
        s
    }

    /// A constant's slot (one per distinct constant).
    fn konst(&mut self, v: Sv) -> Sl {
        if let Some((s, _)) = self.consts.iter().find(|(_, c)| *c == v) {
            return *s;
        }
        let s = self.sl();
        self.consts.push((s, v));
        s
    }

    /// A miss here; the slot it answers is never read.
    fn miss(&mut self) -> Sl {
        self.code.push(Ins::Miss);
        0
    }

    /// The slot holding `e`'s value (its code emitted).
    fn val(&mut self, e: &IExpr) -> Sl {
        match e {
            IExpr::Slot(i) => *i as Sl,
            IExpr::Kst(v) => self.konst(*v),
            IExpr::Loc(l) => self.load(*l),
            IExpr::Global(var) => self.global(var),
            IExpr::Calc(c) => self.calc_val(c),
            IExpr::Ctl(c) => self.ctl_val(c),
            IExpr::Deopt => self.miss(),
        }
    }

    /// A computing instruction: operands first, then its result
    /// slot (the last allocated, which [`Self::val_to`] relies on).
    fn calc_val(&mut self, c: &Calc) -> Sl {
        let ins = match c {
            Calc::Op1(op, a) => {
                let a = self.val(a);
                Ins::Do(Step::Op1(*op, self.sl(), a))
            }
            Calc::Op2(op, a, b) => {
                let (a, b) = (self.val(a), self.val(b));
                Ins::Do(Step::Op2(*op, self.sl(), a, b))
            }
            Calc::Fp(fp) => Ins::Do(Step::Fp(self.fp_calc_val(fp))),
            Calc::Index(l, i, read) => {
                let i = self.val(i);
                let c = self.coll(*l);
                let d = self.sl();
                Ins::Co(match read {
                    IndexRead::Nth => Co::Nth(d, c, i),
                    IndexRead::Aget => Co::Aget(d, c, i),
                })
            }
            Calc::Count(l) => {
                let c = self.coll(*l);
                Ins::Co(Co::Count(self.sl(), c))
            }
            Calc::Nth2(l, i, j) => {
                let (c, i, j) = (self.coll(*l), self.val(i), self.val(j));
                Ins::Co(Co::Nth2(self.sl(), c, i, j))
            }
        };
        self.code.push(ins);
        (self.nslots - 1) as Sl
    }

    fn fp_calc_val(&mut self, fp: &FpCalc) -> FpStep {
        match fp {
            FpCalc::Div(a, b) => {
                let (a, b) = (self.val(a), self.val(b));
                FpStep::Div(self.sl(), a, b)
            }
            FpCalc::Math1(op, a) => {
                let a = self.val(a);
                FpStep::Math1(*op, self.sl(), a)
            }
            FpCalc::Math2(op, a, b) => {
                let (a, b) = (self.val(a), self.val(b));
                FpStep::Math2(*op, self.sl(), a, b)
            }
            FpCalc::Cast(k, a) => {
                let a = self.val(a);
                FpStep::Cast(*k, self.sl(), a)
            }
        }
    }

    fn ctl_val(&mut self, c: &Ctl) -> Sl {
        match c {
            Ctl::If(c, a, b) => self.if_val(c, a, b),
            Ctl::Let(binds, body) => {
                self.binds(binds);
                self.val(body)
            }
            Ctl::Seq(stmts, v) => {
                self.stmts(stmts);
                self.val(v)
            }
            Ctl::Loop(inner) => {
                let d = self.sl();
                self.inner(inner, Some(d));
                d
            }
            Ctl::Test(c) => self.test_val(c),
        }
    }

    fn if_val(&mut self, c: &Cond, a: &IExpr, b: &IExpr) -> Sl {
        let d = self.sl();
        let (els, end) = (self.label(), self.label());
        self.cond(c, els);
        self.val_to(a, d);
        self.code.push(Ins::Jmp(end));
        self.place(els);
        self.val_to(b, d);
        self.place(end);
        d
    }

    fn test_val(&mut self, c: &Cond) -> Sl {
        let d = self.sl();
        let (no, end) = (self.label(), self.label());
        self.cond(c, no);
        self.emit(Step::Set(d, true));
        self.code.push(Ins::Jmp(end));
        self.place(no);
        self.emit(Step::Set(d, false));
        self.place(end);
        d
    }

    /// Lower `e` writing its value into slot `d` (a computing step
    /// targets `d` itself instead of a temp plus a move).
    fn val_to(&mut self, e: &IExpr, d: Sl) {
        let mark = self.code.len();
        let v = self.val(e);
        let fresh = self.code.len() > mark && usize::from(v) + 1 == self.nslots;
        let moved = fresh && self.code.last_mut().is_some_and(|i| i.retarget(v, d));
        if moved {
            self.nslots -= 1;
        } else {
            self.emit(Step::Mov(d, v));
        }
    }

    fn binds(&mut self, binds: &[(usize, IExpr)]) {
        for (slot, e) in binds {
            self.val_to(e, *slot as Sl);
        }
    }

    /// Fall through when `c` holds, else jump to label `no`.
    fn cond(&mut self, c: &Cond, no: u32) {
        match c {
            Cond::Leaf(cmp) => {
                let br = self.cmp(cmp);
                self.code.push(Ins::Br(br, no));
            }
            Cond::Not(c) => {
                let yes = self.label();
                self.cond(c, yes);
                self.code.push(Ins::Jmp(no));
                self.place(yes);
            }
            Cond::And(a, b) => {
                self.cond(a, no);
                self.cond(b, no);
            }
            Cond::Or(a, b) => {
                let (second, yes) = (self.label(), self.label());
                self.cond(a, second);
                self.code.push(Ins::Jmp(yes));
                self.place(second);
                self.cond(b, no);
                self.place(yes);
            }
        }
    }

    fn cmp(&mut self, c: &Cmp) -> Br {
        match c {
            Cmp::Truthy(e) => Br::Truthy(self.val(e)),
            Cmp::T1(op, e) => Br::T1(*op, self.val(e)),
            Cmp::T2(op, a, b) => {
                let a = self.val(a);
                Br::T2(*op, a, self.val(b))
            }
            Cmp::Eq(a, b) => {
                let a = self.val(a);
                Br::Eq(a, self.val(b))
            }
        }
    }

    fn node(&mut self, n: &Node, ctx: &Ctx<'_>) {
        match n {
            Node::Seq(stmts, rest) => {
                // Effects that end a body over a tail reading no
                // collection run at each of its leaves, after the leaf's
                // values: no step that can miss follows the last of them.
                let k = if sinks(rest) {
                    let effect = |st: &&Stmt| matches!(st, Stmt::Effect(_));
                    stmts.iter().rev().take_while(effect).count()
                } else {
                    0
                };
                let (now, last) = stmts.split_at(stmts.len() - k);
                self.stmts(now);
                self.node_then(rest, last, ctx);
            }
            Node::Deopt => {
                self.miss();
            }
            n => self.node_then(n, &[], ctx),
        }
    }

    /// `n` with the `pending` effects run at each of its leaves, after
    /// the leaf's values (see [`sinks`]).
    fn node_then(&mut self, n: &Node, pending: &[Stmt], ctx: &Ctx<'_>) {
        match n {
            Node::If(c, a, b) => {
                let els = self.label();
                self.cond(c, els);
                self.node_then(a, pending, ctx);
                self.place(els);
                self.node_then(b, pending, ctx);
            }
            Node::Let(binds, body) => {
                self.binds(binds);
                self.node_then(body, pending, ctx);
            }
            Node::Leaf(Leaf::Recur(ops)) => self.recur(ops, pending, ctx),
            Node::Leaf(Leaf::Exit(val)) => self.exit(val, pending, ctx),
            Node::Seq(..) | Node::Deopt => {
                self.stmts(pending);
                self.node(n, ctx);
            }
        }
    }

    /// Statements in source order.
    fn stmts(&mut self, stmts: &[Stmt]) {
        for st in stmts {
            match st {
                Stmt::Effect(e) => self.effect(e),
                Stmt::If(c, a, b) => {
                    let (els, end) = (self.label(), self.label());
                    self.cond(c, els);
                    self.stmts(a);
                    self.code.push(Ins::Jmp(end));
                    self.place(els);
                    self.stmts(b);
                    self.place(end);
                }
                Stmt::Let(binds, body) => {
                    self.binds(binds);
                    self.stmts(body);
                }
                Stmt::Loop(inner) => self.inner(inner, None),
                Stmt::Expr(e) => {
                    self.val(e);
                }
            }
        }
    }

    /// An effect: its operands in order, then the effect itself.
    fn effect(&mut self, e: &Effect) {
        let eff = match e {
            Effect::Assoc(t, Path::Flat(k), v) => {
                let c = self.coll(*t);
                let k = self.val(k);
                EffI::Assoc(c, k, self.val(v))
            }
            Effect::Assoc(t, Path::Row(i, k), v) => {
                let c = self.coll(*t);
                let (i, k) = (self.val(i), self.val(k));
                EffI::AssocIn(c, i, k, self.val(v))
            }
            Effect::Conj(t, v) => {
                let c = self.coll(*t);
                EffI::Conj(c, self.val(v))
            }
            Effect::Pop(t) => EffI::Pop(self.coll(*t)),
        };
        self.effs.push(eff);
        self.code.push(Ins::Eff((self.effs.len() - 1) as u16, true));
    }

    /// A `recur`: its operands, then `effects` (the iteration's last
    /// statements, when the operands read no collection), then the
    /// writes to the targets.
    fn recur(&mut self, ops: &[Option<IExpr>], effects: &[Stmt], ctx: &Ctx<'_>) {
        let targets: Vec<usize> = match ctx {
            Ctx::Outer => (0..ops.len()).collect(),
            Ctx::Inner { slots, .. } => slots.to_vec(),
        };
        let mut vals = Vec::with_capacity(ops.len());
        for op in ops {
            vals.push(op.as_ref().map(|e| {
                let v = self.val(e);
                // A target read must survive the earlier writes.
                if targets.contains(&usize::from(v)) {
                    let t = self.sl();
                    self.emit(Step::Mov(t, v));
                    t
                } else {
                    v
                }
            }));
        }
        self.stmts(effects);
        for (t, v) in targets.iter().zip(vals) {
            if let Some(v) = v {
                self.emit(Step::Mov(*t as Sl, v));
            }
        }
        self.code.push(Ins::Jmp(match ctx {
            Ctx::Outer => 0,
            Ctx::Inner { head, .. } => *head,
        }));
    }

    /// An exit: its value, then `effects` (sunk to it, see [`sinks`]).
    fn exit(&mut self, val: &ExitVal, effects: &[Stmt], ctx: &Ctx<'_>) {
        if let Ctx::Inner { dst, after, .. } = ctx {
            match (dst, val) {
                (Some(d), val) => {
                    let e = exit_expr(val).next().unwrap_or(&IExpr::Deopt);
                    self.val_to(e, *d);
                }
                // A statement loop's value is dropped (computed for
                // its misses when it is a scalar expression).
                (None, ExitVal::Expr(e)) => {
                    self.val(e);
                }
                (None, _) => {}
            }
            self.stmts(effects);
            self.code.push(Ins::Jmp(*after));
            return;
        }
        let x = match val {
            ExitVal::Expr(e) => ExitI::Slot(self.val(e)),
            ExitVal::Const(v) => ExitI::Const(v.clone()),
            ExitVal::Box(l) => ExitI::Loc(*l),
            ExitVal::Var(p) if self.scalar[*p] => ExitI::Slot(*p as Sl),
            ExitVal::Var(p) => ExitI::Loc(Loc::Reg(self.targets[*p])),
            // The VM resumes the boxed loop there (its scalar form misses).
            ExitVal::Boxed(_) => ExitI::Slot(self.val(&IExpr::Deopt)),
        };
        self.stmts(effects);
        self.exits.push(x);
        self.code.push(Ins::Exit((self.exits.len() - 1) as u16));
    }

    fn inner(&mut self, inner: &Inner, dst: Option<Sl>) {
        for (slot, e) in inner.slots.iter().zip(inner.inits.iter()) {
            self.val_to(e, *slot as Sl);
        }
        let (head, after) = (self.label(), self.label());
        self.place(head);
        let ctx = Ctx::Inner {
            slots: &inner.slots,
            head,
            dst,
            after,
        };
        self.node(&inner.body, &ctx);
        self.place(after);
    }

    fn finish(
        mut self,
        sites: Vec<Site>,
        roots: Vec<RootSite>,
        depth: usize,
        (entries, trips): (u32, u32),
    ) -> Option<ScalarLoop> {
        self.ids_fit().then_some(())?;
        let mut init = vec![Sv::ZERO; self.nslots];
        for (slot, v) in self.consts {
            init[usize::from(slot)] = v;
        }
        // Resolve label ids to code indexes (label 0 is the head).
        for ins in &mut self.code {
            if let Ins::Br(_, t) | Ins::Jmp(t) = ins {
                *t = self.labels[*t as usize];
            }
        }
        let logs = !self.effs.is_empty() && mark_unlogged(&mut self.code);
        Some(ScalarLoop {
            scalar: self.scalar.into(),
            owned: Box::default(),
            plain: true,
            init: init.into(),
            code: self.code.into(),
            loads: self.loads.into(),
            globals: self.globals.into(),
            colls: self.colls.into(),
            effs: self.effs.into(),
            exits: self.exits.into(),
            sites: sites.into(),
            roots: roots.into(),
            depth,
            logs,
            gid: crate::vm::next_site(),
            log_iters: AtomicUsize::new(0),
            logged: AtomicUsize::new(0),
            entries: AtomicU32::new(entries),
            iters: AtomicU32::new(trips),
            runs: AtomicU32::new(0),
            misses: AtomicU32::new(0),
            off: AtomicBool::new(false),
        })
    }
}

/// Mark the effects after which no step can miss before the
/// iteration ends (the next `Top`, or an `Exit`): nothing could ask
/// for their undo, so they run unlogged. `true`: some effect logs.
fn mark_unlogged(code: &mut [Ins]) -> bool {
    // `may[pc]`: some path from `pc` misses before the iteration ends
    // (the least fixpoint, so a loop that cannot miss stays clear).
    let mut may = vec![false; code.len()];
    let mut changed = true;
    while changed {
        changed = false;
        for pc in (0..code.len()).rev() {
            let at = |i: usize| may.get(i).copied().unwrap_or(true);
            let m = match code[pc] {
                Ins::Top | Ins::Exit(_) => false,
                Ins::Jmp(t) => at(t as usize),
                Ins::Br(Br::Eq(..) | Br::Truthy(_), t) => at(pc + 1) || at(t as usize),
                Ins::Do(Step::Mov(..) | Step::Set(..)) => at(pc + 1),
                _ => true,
            };
            changed |= m != may[pc];
            may[pc] = m;
        }
    }
    let mut logs = false;
    for (pc, ins) in code.iter_mut().enumerate() {
        if let Ins::Eff(_, log) = ins {
            *log = may.get(pc + 1).copied().unwrap_or(true);
            logs |= *log;
        }
    }
    logs
}

/// The transient op a self-updating `recur` operand named `name` runs,
/// and whether it is the persistent form of one (allowed when
/// `owned`, see [`Host::owned_vectors`]).
fn self_effect_op(name: &str, owned: bool) -> Option<(&'static str, bool)> {
    const OPS: [(&str, &str, bool); 7] = [
        ("assoc!", "assoc!", false),
        ("conj!", "conj!", false),
        ("pop!", "pop!", false),
        ("assoc", "assoc!", true),
        ("assoc-in", "assoc-in", true),
        ("conj", "conj!", true),
        ("pop", "pop!", true),
    ];
    OPS.iter()
        .find(|(n, _, persistent)| *n == name && (owned || !persistent))
        .map(|(_, op, persistent)| (*op, *persistent))
}

/// Whether `n` is a tree of tests and temps over leaves reading no
/// collection (effects before it may then run at its leaves instead:
/// nothing in it can observe them).
fn sinks(n: &Node) -> bool {
    match n {
        Node::If(c, a, b) => !cond_reads(c) && sinks(a) && sinks(b),
        Node::Let(binds, body) => !binds.iter().any(|(_, e)| reads_coll(e)) && sinks(body),
        Node::Leaf(Leaf::Recur(ops)) => !ops.iter().flatten().any(reads_coll),
        Node::Leaf(Leaf::Exit(val)) => !exit_expr(val).any(reads_coll),
        Node::Seq(..) | Node::Deopt => false,
    }
}

/// Whether `e` may read a collection or run effects (an operand that
/// must not move across an effect).
fn reads_coll(e: &IExpr) -> bool {
    match e {
        IExpr::Calc(c) => match &**c {
            Calc::Index(..) | Calc::Count(_) | Calc::Nth2(..) => true,
            Calc::Op1(_, a) | Calc::Fp(FpCalc::Math1(_, a) | FpCalc::Cast(_, a)) => reads_coll(a),
            Calc::Op2(_, a, b) | Calc::Fp(FpCalc::Div(a, b) | FpCalc::Math2(_, a, b)) => {
                reads_coll(a) || reads_coll(b)
            }
        },
        IExpr::Ctl(c) => ctl_reads(c),
        _ => false,
    }
}

fn ctl_reads(c: &Ctl) -> bool {
    match c {
        Ctl::If(c, a, b) => cond_reads(c) || reads_coll(a) || reads_coll(b),
        Ctl::Let(binds, body) => binds.iter().any(|(_, e)| reads_coll(e)) || reads_coll(body),
        Ctl::Test(c) => cond_reads(c),
        Ctl::Seq(..) | Ctl::Loop(_) => true,
    }
}

fn cond_reads(c: &Cond) -> bool {
    match c {
        Cond::Leaf(Cmp::Truthy(e) | Cmp::T1(_, e)) => reads_coll(e),
        Cond::Leaf(Cmp::T2(_, a, b) | Cmp::Eq(a, b)) => reads_coll(a) || reads_coll(b),
        Cond::Not(c) => cond_reads(c),
        Cond::And(a, b) | Cond::Or(a, b) => cond_reads(a) || cond_reads(b),
    }
}

/// `Loc` equality (the enum derives no `PartialEq`).
fn loc_eq(a: Loc, b: Loc) -> bool {
    matches!((a, b), (Loc::Reg(x), Loc::Reg(y)) | (Loc::Up(x), Loc::Up(y)) | (Loc::Rec(x), Loc::Rec(y)) if x == y)
}

/// What the compiler shares with the builder: local resolution,
/// the call-site records, and the closures calls may inline.
pub(crate) trait Host {
    fn resolve_local(&mut self, idx: usize) -> Loc;

    /// Whether `expr` may read local `g` (`vm_live::may_read` over
    /// the compiling scope).
    fn reads(&self, expr: &Expr, g: usize) -> bool;
    fn site(&self, call: &DirectCall) -> Site;
    /// The closure `var` holds now, when a call with `argc` args
    /// may inline it.
    fn callee(&self, var: &Var, argc: usize) -> Option<Callee>;
    /// AOT's nested lookup only probes immutable persistent vectors.
    fn can_defer_row_read(&self) -> bool {
        false
    }
    /// Mutable array reads use the VM's locking array accessor.
    fn supports_array_read(&self) -> bool {
        true
    }
    /// Resolve a read-only global collection (`Expr::Global(var)`) to a
    /// host-managed `Loc` (used by AOT for stable top-level vectors/tables).
    fn resolve_global_coll(&mut self, _var: &Var) -> Option<Loc> {
        None
    }
    /// Whether a loop variable recurring as `(assoc v k x)`, `(conj v
    /// x)` or `(pop v)` in its own slot may run as an owned transient.
    /// The VM runner and AOT lowerer convert eligible unique vectors at
    /// entry and restore them on exits (see [`own_vectors`]).
    fn owned_vectors(&self) -> bool {
        false
    }
}

/// A closure whose call a program inlines: the arity a call with
/// the site's arg count runs (fixed, symbol params), over lexical
/// indexes from `base` (lower ones are captured or the fn's own
/// name, which the inlined body may not read).
pub(crate) struct Callee {
    pub(crate) base: usize,
    pub(crate) arities: Arc<[Arity]>,
    pub(crate) index: usize,
    /// The var's root at compilation (the identity witness; `None`
    /// for static single-def AOT callees).
    pub(crate) expect: Option<Arc<dyn ExtensionValue>>,
}

/// Select the fixed symbol-param arity matching `argc` for inlining.
pub(crate) fn callee_for_arities(
    base: usize,
    arities: &Arc<[Arity]>,
    argc: usize,
    expect: Option<Arc<dyn ExtensionValue>>,
) -> Option<Callee> {
    let index = arities
        .iter()
        .position(|a| a.rest.is_none() && a.fixed.len() == argc)?;
    arities[index]
        .fixed
        .iter()
        .all(|p| matches!(p, Pattern::Symbol(_)))
        .then(|| Callee {
            base,
            arities: Arc::clone(arities),
            index,
            expect,
        })
}

/// An inlined call's site: valid while its var has no thread
/// binding and its root is still the inlined closure (the check a
/// direct native site makes).
pub(crate) struct RootSite {
    sid: usize,
    var: Var,
    expect: Arc<dyn ExtensionValue>,
}

impl RootSite {
    fn valid(&self, ev: &mut Evaluator) -> bool {
        ev.site_root_valid(self.sid, &self.var, &self.expect)
    }
}

/// The deepest call nesting a program inlines.
const MAX_INLINE: usize = 4;

/// The calls one loop's program inlines at most (each inlined body
/// is walked whole while the loop compiles).
const MAX_INLINED: usize = 16;

/// A body-bound local: its slot, an outer local passed to an inlined
/// callee, or a deferred 2D row ref `(let [row (nth coll i)] ...)` that
/// lowers `(nth row j)` directly to `Calc::Nth2`.
#[derive(Clone, Copy)]
enum Lex {
    Slot(usize),
    Outer(usize),
    NthRef(Loc, usize),
}

/// The program builder over one `loop`'s body.
struct Builder<'h> {
    host: &'h mut dyn Host,
    /// The first lexical index bound inside the body (inside an
    /// inlined callee, its first param's).
    body_base: usize,
    /// Body-bound lexical indexes (minus `body_base`).
    lex: Vec<Lex>,
    nslots: usize,
    targets: Vec<usize>,
    scalar: Vec<bool>,
    /// Loop variables read as collections or boxed values.
    boxed: Vec<bool>,
    sites: Vec<Site>,
    roots: Vec<RootSite>,
    /// The vars of the calls being inlined here (innermost last),
    /// the deepest nesting reached, and the calls inlined so far.
    stack: Vec<u64>,
    max_depth: usize,
    inlined: usize,
    /// The innermost loop's target slots (`None` for the outer
    /// loop, whose targets are slots `0..n`).
    inner: Option<Vec<usize>>,
    /// Whether any arithmetic operation in the loop body uses a
    /// promoting primed operator (`+'`, `-'`, `*'`, `inc'`, `dec'`).
    primed: bool,
    /// Whether an effect has executed earlier along the current iteration path.
    seen_effect: bool,
    /// Whether any primed operator can execute after an effect in the same iteration.
    primed_after_effect: bool,
    /// Whether a deoptimizing `nth` read can execute after an effect (see
    /// [`Builder::note_deopt_read`]).
    index_after_effect: bool,
    /// Whether a deoptimizing `nth` read occurs in the loop body being built.
    index_read: bool,
    deferred_row_read: bool,
    /// Per loop variable: updated persistently in its own `recur` slot
    /// (see [`Host::owned_vectors`]), or by a transient effect.
    owned: Vec<bool>,
    banged: Vec<bool>,
    /// Whether some `recur` leaf runs without an owned update (the
    /// program is worth entering without converting, see [`run`]).
    plain: bool,
}

/// The analyzed scalar AST of a `loop` body (shared by the VM's
/// flat bytecode lowerer and `clj-aot`'s LLVM SSA lowerer).
pub struct ScalarAst {
    pub node: Node,
    pub nslots: usize,
    pub scalar: Vec<bool>,
    pub boxed: Vec<bool>,
    /// Loop variables that the host may hold as owned transients (see
    /// [`Host::owned_vectors`]), and whether some `recur` leaf runs
    /// without such an update.
    pub owned: Vec<bool>,
    pub plain: bool,
    pub primed: bool,
    pub primed_after_effect: bool,
    /// A deoptimizing `nth` read can execute after an effect of the same
    /// iteration (a restart would replay that effect).
    pub index_after_effect: bool,
    pub deferred_row_read: bool,
    pub global_colls: Vec<Var>,
    sites: Vec<Site>,
    roots: Vec<RootSite>,
    max_depth: usize,
}

fn build_ast(
    host: &mut dyn Host,
    body: &[Expr],
    targets: &[usize],
    body_base: usize,
) -> Option<ScalarAst> {
    let mut b = Builder::new(host, body_base, targets);
    let node = b.body(body);
    let clash = b.scalar.iter().zip(&b.boxed).any(|(s, x)| *s && *x);
    // A variable both updated persistently and banged would let a
    // transient op run on what the source holds as a persistent one.
    let mixed = b.owned.iter().zip(&b.banged).any(|(o, x)| *o && *x);
    if clash || mixed || !productive(&node) {
        return None;
    }
    Some(ScalarAst {
        node,
        nslots: b.nslots,
        scalar: b.scalar,
        boxed: b.boxed,
        owned: b.owned,
        plain: b.plain,
        primed: b.primed,
        primed_after_effect: b.primed_after_effect,
        index_after_effect: b.index_after_effect,
        deferred_row_read: b.deferred_row_read,
        global_colls: Vec::new(),
        sites: b.sites,
        roots: b.roots,
        max_depth: b.max_depth,
    })
}

struct AotHost<'a, F> {
    callees: &'a std::collections::HashMap<(String, String), Arc<[Arity]>>,
    can_read_global_coll: F,
    global_colls: Vec<Var>,
}

impl<F: Fn(&Var) -> bool> Host for AotHost<'_, F> {
    fn resolve_local(&mut self, idx: usize) -> Loc {
        Loc::Reg(idx)
    }

    fn reads(&self, expr: &Expr, g: usize) -> bool {
        crate::vm_live::may_read(expr, g, g + 1, g)
    }

    fn site(&self, call: &DirectCall) -> Site {
        Site::new(Arc::clone(&call.site))
    }

    fn can_defer_row_read(&self) -> bool {
        true
    }

    fn supports_array_read(&self) -> bool {
        true
    }

    fn owned_vectors(&self) -> bool {
        true
    }

    fn callee(&self, var: &Var, argc: usize) -> Option<Callee> {
        let ns = var.sym.namespace().unwrap_or("user").to_owned();
        let arities = self.callees.get(&(ns, var.sym.name().to_owned()))?;
        callee_for_arities(0, arities, argc, None)
    }

    fn resolve_global_coll(&mut self, var: &Var) -> Option<Loc> {
        if !(self.can_read_global_coll)(var) {
            return None;
        }
        let idx = match self.global_colls.iter().position(|v| v.id == var.id) {
            Some(i) => i,
            None => {
                let i = self.global_colls.len();
                self.global_colls.push(var.clone());
                i
            }
        };
        Some(Loc::Up(idx))
    }
}

/// The analyzed scalar AST of a pure 1- or 2-arg HOF body (`mapv`,
/// `reduce`, `sum`, `every?`, `count-filter`), shared with `clj-aot`'s
/// unboxed scalar HOF lowerer.
pub struct ScalarFnAst {
    pub expr: IExpr,
    pub nslots: usize,
    pub primed: bool,
    pub global_colls: Vec<Var>,
}

/// Build the scalar AST for an AOT-compiled HOF body (`None` when the
/// body unconditionally deopts or mutates a collection).
#[must_use]
pub fn compile_aot_expr(
    body: &[Expr],
    n_params: usize,
    body_base: usize,
    callees: &std::collections::HashMap<(String, String), Arc<[Arity]>>,
    can_read_global_coll: impl Fn(&Var) -> bool,
) -> Option<ScalarFnAst> {
    let mut host = AotHost {
        callees,
        can_read_global_coll,
        global_colls: Vec::new(),
    };
    let mut b = Builder::new(&mut host, body_base, &[]);
    b.lex = (0..n_params).map(Lex::Slot).collect();
    b.nslots = n_params;
    let expr = b.seq_expr(body);
    if b.seen_effect || misses(&expr) {
        return None;
    }
    Some(ScalarFnAst {
        expr,
        nslots: b.nslots,
        primed: b.primed,
        global_colls: host.global_colls,
    })
}

/// Build the scalar AST for an AOT-compiled `loop` body (`None` when
/// no iteration can execute on unboxed scalars).
#[must_use]
pub fn compile_aot_loop(
    body: &[Expr],
    targets: &[usize],
    body_base: usize,
    callees: &std::collections::HashMap<(String, String), Arc<[Arity]>>,
    can_read_global_coll: impl Fn(&Var) -> bool,
) -> Option<ScalarAst> {
    let mut host = AotHost {
        callees,
        can_read_global_coll,
        global_colls: Vec::new(),
    };
    let mut ast = build_ast(&mut host, body, targets, body_base)?;
    ast.global_colls = host.global_colls;
    Some(ast)
}

/// Compile `body` (one `loop`'s forms) over `targets`, whose
/// bindings are the lexical indexes just below `body_base`: `None`
/// when no iteration could run on scalars, or when the loop's boxed
/// `history` (entries, trips begun) already fails [`judge`]'s trip
/// rule.
pub(crate) fn compile(
    host: &mut dyn Host,
    body: &[Expr],
    targets: &[usize],
    body_base: usize,
    (entries, trips): (u32, u32),
) -> Option<ScalarLoop> {
    (entries < JUDGE_AFTER || trips >= MIN_TRIPS.saturating_mul(entries)).then_some(())?;
    let ast = build_ast(host, body, targets, body_base)?;
    let mut lw = Lower::new(ast.nslots, &ast.scalar, targets);
    lw.code.push(Ins::Top);
    lw.node(&ast.node, &Ctx::Outer);
    let mut prog = lw.finish(ast.sites, ast.roots, ast.max_depth, (entries, trips))?;
    prog.owned = ast.owned.into();
    prog.plain = ast.plain;
    Some(prog)
}

pub(crate) fn compile_scalar_function(
    host: &mut dyn Host,
    body: &[Expr],
    body_base: usize,
    targets: &[usize],
) -> Option<ScalarFunction> {
    let mut b = Builder::new(host, body_base, targets);
    let expr = b.seq_expr(body);
    let clash = b.scalar.iter().zip(&b.boxed).any(|(s, x)| *s && *x);
    if b.seen_effect || b.inner.is_some() || clash || misses(&expr) {
        return None;
    }
    let mut lw = Lower::new(b.nslots, &b.scalar, targets);
    let result = lw.val(&expr);
    lw.effs.is_empty().then_some(())?;
    lw.exits.push(ExitI::Slot(result));
    lw.code.push(Ins::Exit(0));
    let scalar = lw.finish(b.sites, b.roots, b.max_depth + 1, (0, 0))?;
    let (dot, scale) = if targets.len() == 2 {
        (
            double_dot(&scalar.code, result),
            double_scale_add(&scalar.code, result),
        )
    } else {
        (None, None)
    };
    Some(ScalarFunction { scalar, dot, scale })
}

/// Whether some `recur` leaf can run on scalars (a body that
/// would miss on its first iteration is not worth entering).
fn productive(n: &Node) -> bool {
    match n {
        Node::If(c, a, b) => !cond_misses(c) && (productive(a) || productive(b)),
        Node::Let(binds, body) => !binds.iter().any(|(_, e)| misses(e)) && productive(body),
        Node::Seq(stmts, rest) => !stmts.iter().any(stmt_misses) && productive(rest),
        Node::Leaf(Leaf::Recur(ops)) => !ops.iter().flatten().any(misses),
        Node::Leaf(Leaf::Exit(_)) | Node::Deopt => false,
    }
}

/// Whether running a statement always misses.
fn stmt_misses(s: &Stmt) -> bool {
    match s {
        Stmt::Effect(Effect::Assoc(_, path, v)) => path.exprs().any(misses) || misses(v),
        Stmt::Effect(Effect::Conj(_, v)) | Stmt::Expr(v) => misses(v),
        Stmt::Effect(Effect::Pop(_)) | Stmt::Loop(_) => false,
        // Each branch runs only on its side of the test.
        Stmt::If(c, ..) => cond_misses(c),
        Stmt::Let(binds, body) => {
            binds.iter().any(|(_, e)| misses(e)) || body.iter().any(stmt_misses)
        }
    }
}

/// A computing expression.
fn calc(c: Calc) -> IExpr {
    IExpr::Calc(Box::new(c))
}

/// Whether evaluating `e` always misses.
fn misses(e: &IExpr) -> bool {
    match e {
        IExpr::Deopt => true,
        IExpr::Calc(c) => calc_misses(c),
        IExpr::Ctl(c) => ctl_misses(c),
        _ => false,
    }
}

fn calc_misses(c: &Calc) -> bool {
    match c {
        Calc::Op1(_, a)
        | Calc::Fp(FpCalc::Math1(_, a) | FpCalc::Cast(_, a))
        | Calc::Index(_, a, _) => misses(a),
        Calc::Op2(_, a, b)
        | Calc::Fp(FpCalc::Div(a, b) | FpCalc::Math2(_, a, b))
        | Calc::Nth2(_, a, b) => misses(a) || misses(b),
        Calc::Count(_) => false,
    }
}

fn ctl_misses(c: &Ctl) -> bool {
    match c {
        Ctl::If(c, a, b) => cond_misses(c) || (misses(a) && misses(b)),
        Ctl::Let(binds, body) => binds.iter().any(|(_, e)| misses(e)) || misses(body),
        Ctl::Seq(stmts, v) => stmts.iter().any(stmt_misses) || misses(v),
        Ctl::Test(c) => cond_misses(c),
        Ctl::Loop(_) => false,
    }
}

fn cond_misses(c: &Cond) -> bool {
    match c {
        Cond::Leaf(Cmp::Truthy(e) | Cmp::T1(_, e)) => misses(e),
        Cond::Leaf(Cmp::T2(_, a, b) | Cmp::Eq(a, b)) => misses(a) || misses(b),
        Cond::Not(c) => cond_misses(c),
        Cond::And(a, b) | Cond::Or(a, b) => cond_misses(a) || cond_misses(b),
    }
}

impl<'h> Builder<'h> {
    fn new(host: &'h mut dyn Host, body_base: usize, targets: &[usize]) -> Self {
        let n = targets.len();
        Self {
            host,
            body_base,
            lex: Vec::new(),
            nslots: n,
            targets: targets.to_vec(),
            scalar: vec![false; n],
            boxed: vec![false; n],
            sites: Vec::new(),
            roots: Vec::new(),
            stack: Vec::new(),
            max_depth: 0,
            inlined: 0,
            inner: None,
            primed: false,
            seen_effect: false,
            primed_after_effect: false,
            index_after_effect: false,
            index_read: false,
            deferred_row_read: false,
            owned: vec![false; n],
            banged: vec![false; n],
            plain: false,
        }
    }

    fn slot(&mut self) -> usize {
        let s = self.nslots;
        self.nslots += 1;
        s
    }

    /// The next body-bound lexical index.
    fn next_index(&self) -> usize {
        self.body_base + self.lex.len()
    }

    /// A local's binding (`None`: inside an inlined callee, a
    /// captured local or the fn's own name).
    fn lookup(&self, idx: usize) -> Option<Lex> {
        match idx.checked_sub(self.body_base) {
            Some(i) => self.lex.get(i).copied(),
            None => self.stack.is_empty().then_some(Lex::Outer(idx)),
        }
    }

    /// A local read: a body-bound slot, an outer loop variable (now
    /// scalar), or an invariant in place.
    fn local(&mut self, idx: usize) -> IExpr {
        match self.lookup(idx) {
            Some(Lex::Slot(s)) => IExpr::Slot(s),
            Some(Lex::Outer(i)) => match self.var(i) {
                Ok(p) => {
                    self.scalar[p] = true;
                    IExpr::Slot(p)
                }
                Err(loc) => IExpr::Loc(loc),
            },
            Some(Lex::NthRef(..)) | None => IExpr::Deopt,
        }
    }

    /// An outer loop variable's position, else the local's place.
    fn var(&mut self, idx: usize) -> Result<usize, Loc> {
        let loc = self.host.resolve_local(idx);
        match loc {
            Loc::Reg(r) => self.targets.iter().position(|t| *t == r).ok_or(loc),
            other => Err(other),
        }
    }

    /// An invariant or passthrough local read boxed (a collection or
    /// effect target): `None` for a body-bound local.
    fn boxed_local(&mut self, e: &Expr) -> Option<Loc> {
        let Expr::Local(idx) = e else {
            return None;
        };
        let Some(Lex::Outer(idx)) = self.lookup(*idx) else {
            return None;
        };
        match self.var(idx) {
            Ok(p) => {
                self.boxed[p] = true;
                Some(Loc::Reg(self.targets[p]))
            }
            Err(loc) => Some(loc),
        }
    }

    /// A read-only collection operand: an invariant/passthrough local or a
    /// host-resolved stable global collection (`nth`, `count`, destructure).
    fn read_coll(&mut self, e: &Expr) -> Option<Loc> {
        self.boxed_local(e).or_else(|| match e {
            Expr::Global(var) => self.host.resolve_global_coll(var),
            _ => None,
        })
    }

    /// Whether `e` may read local `g` (inside an inlined callee,
    /// over the callee's frame).
    fn reads(&self, e: &Expr, g: usize) -> bool {
        if self.stack.is_empty() {
            self.host.reads(e, g)
        } else {
            crate::vm_live::may_read(e, self.body_base, g + 1, g)
        }
    }

    fn if_expr(&mut self, test: &Expr, then: &Expr, els: &Expr) -> IExpr {
        if let Some(chosen) = const_branch(test, then, els) {
            return self.expr(chosen);
        }
        let c = self.cond(test);
        let (a, b) = self.branch_effects(|s| s.expr(then), |s| s.expr(els));
        IExpr::Ctl(Box::new(Ctl::If(c, a, b)))
    }

    fn expr(&mut self, e: &Expr) -> IExpr {
        match e {
            Expr::Literal(v) => Sv::of(v).map_or(IExpr::Deopt, IExpr::Kst),
            Expr::Local(idx) => self.local(*idx),
            Expr::Global(var) => IExpr::Global(var.clone()),
            Expr::DirectNative(call) => self.call(call),
            Expr::InlineCall(inlined) => self.inline_call(inlined),
            Expr::Invoke { head, args, .. } => self.invoke_expr(head, args),
            Expr::If { test, then, els } => self.if_expr(test, then, els),
            Expr::Let { bindings, body } => self.let_expr(bindings, body),
            Expr::Loop { bindings, body } => self.inner_loop(bindings, body),
            Expr::Do(forms) => self.seq_expr(forms),
            _ => IExpr::Deopt,
        }
    }

    /// The value of forms run in order (a `do`, a `let` body): the
    /// statements, then the last form's value (none is `nil`).
    fn seq_expr(&mut self, forms: &[Expr]) -> IExpr {
        match forms.split_last() {
            Some((last, [])) => self.expr(last),
            Some((last, init)) => {
                let stmts = self.stmt_seq(init);
                IExpr::Ctl(Box::new(Ctl::Seq(stmts.into(), self.expr(last))))
            }
            None => IExpr::Deopt,
        }
    }

    /// `let` bindings (symbols only) into fresh slots, visible to
    /// the later inits and `then` (the caller truncates `lex`).
    fn bindings(&mut self, bindings: &[(Pattern, Expr)]) -> Option<Vec<(usize, IExpr)>> {
        self.bind_all(bindings, None)
    }

    /// `let` bindings: symbols, deferred 2D row refs (`(let [row (nth coll i)] ...)`),
    /// and vectors of symbols destructuring an `nth` (see [`Self::vec_binding`]).
    /// (A `loop`'s destructured binding re-destructures on every `recur`: [`Self::bindings`].)
    fn let_bindings(
        &mut self,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
    ) -> Option<Vec<(usize, IExpr)>> {
        self.bind_all(bindings, Some(body))
    }

    fn bind_all(
        &mut self,
        bindings: &[(Pattern, Expr)],
        let_body: Option<&[Expr]>,
    ) -> Option<Vec<(usize, IExpr)>> {
        let mut out = Vec::with_capacity(bindings.len());
        for (bi, (pat, init)) in bindings.iter().enumerate() {
            match pat {
                Pattern::Symbol(_) => {
                    if let Some(body) = let_body.filter(|_| self.host.can_defer_row_read()) {
                        if self.try_nth_ref_binding(init, &bindings[bi + 1..], body, &mut out) {
                            continue;
                        }
                    }
                    let e = self.expr(init);
                    let s = self.slot();
                    self.lex.push(Lex::Slot(s));
                    out.push((s, e));
                }
                Pattern::Vec(vp) if let_body.is_some() => self.vec_binding(vp, init, &mut out)?,
                _ => return None,
            }
        }
        Some(out)
    }

    /// Defer `(let [row (nth coll i)] ...)` to `Lex::NthRef(loc, t)` when `row`
    /// is only read via `(nth row j)` and at least one such read is guaranteed
    /// to execute unconditionally (so OOB / non-vector `coll` still deopts).
    fn try_nth_ref_binding(
        &mut self,
        init: &Expr,
        rest: &[(Pattern, Expr)],
        body: &[Expr],
        out: &mut Vec<(usize, IExpr)>,
    ) -> bool {
        let Expr::DirectNative(call) = init else {
            return false;
        };
        let (Some("nth"), [coll, i]) = (crate::vm_ops::core_name(call), call.args.as_slice())
        else {
            return false;
        };
        let target = self.next_index();
        let mut state = (true, false);
        for (_, r_init) in rest {
            scan_nth_ref(r_init, target, true, &mut state);
        }
        for form in body {
            scan_nth_ref(form, target, true, &mut state);
        }
        if !state.0 || !state.1 {
            return false;
        }
        let Some(loc) = self.read_coll(coll) else {
            return false;
        };
        let idx = self.expr(i);
        let t = self.slot();
        out.push((t, idx));
        let site = self.host.site(call);
        self.sites.push(site);
        self.lex.push(Lex::NthRef(loc, t));
        self.deferred_row_read = true;
        true
    }

    /// `[a b …]` (symbols only) bound to `(nth coll i)` over a boxed
    /// local: the index into a temp slot, then each name to item `k`
    /// of the vector at that index (anything else there misses, and
    /// the boxed road answers `nth`'s `nil` defaults).
    fn vec_binding(
        &mut self,
        vp: &VecPattern,
        init: &Expr,
        out: &mut Vec<(usize, IExpr)>,
    ) -> Option<()> {
        let names = vp.rest.is_none()
            && vp.as_sym.is_none()
            && vp.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_)));
        let Expr::DirectNative(call) = init else {
            return None;
        };
        let (true, Some("nth"), [coll, i]) =
            (names, crate::vm_ops::core_name(call), call.args.as_slice())
        else {
            return None;
        };
        let loc = self.read_coll(coll)?;
        let idx = self.expr(i);
        let t = self.slot();
        out.push((t, idx));
        let site = self.host.site(call);
        self.sites.push(site);
        // A short row takes the deoptimizing path of a read, as `nth` does.
        self.note_deopt_read();
        for k in 0..vp.fixed.len() {
            let s = self.slot();
            self.lex.push(Lex::Slot(s));
            out.push((
                s,
                calc(Calc::Nth2(
                    loc,
                    IExpr::Slot(t),
                    IExpr::Kst(Sv::int(k as i64)),
                )),
            ));
        }
        Some(())
    }

    fn let_expr(&mut self, bindings: &[(Pattern, Expr)], body: &[Expr]) -> IExpr {
        let mark = self.lex.len();
        let out = match self.let_bindings(bindings, body) {
            Some(binds) => IExpr::Ctl(Box::new(Ctl::Let(binds.into(), self.seq_expr(body)))),
            None => IExpr::Deopt,
        };
        self.lex.truncate(mark);
        out
    }

    fn inner_loop(&mut self, bindings: &[(Pattern, Expr)], body: &[Expr]) -> IExpr {
        self.loop_inner(bindings, body)
            .map_or(IExpr::Deopt, |inner| IExpr::Ctl(Box::new(Ctl::Loop(inner))))
    }

    fn branch_effects<A, B>(
        &mut self,
        then_f: impl FnOnce(&mut Self) -> A,
        else_f: impl FnOnce(&mut Self) -> B,
    ) -> (A, B) {
        let before = self.seen_effect;
        let a = then_f(self);
        let after_then = self.seen_effect;
        self.seen_effect = before;
        let b = else_f(self);
        self.seen_effect |= after_then;
        (a, b)
    }

    /// A nested loop (symbol bindings only).
    fn loop_inner(&mut self, bindings: &[(Pattern, Expr)], body: &[Expr]) -> Option<Inner> {
        let mark = self.lex.len();
        let out = self.bindings(bindings).map(|binds| {
            let (slots, inits): (Vec<usize>, Vec<IExpr>) = binds.into_iter().unzip();
            let saved = self.inner.replace(slots.clone());
            let before_eff = self.seen_effect;
            let before_primed = self.primed;
            let before_index = std::mem::replace(&mut self.index_read, false);
            self.primed = false;
            let body = self.body(body);
            let inner_eff = self.seen_effect && !before_eff;
            if inner_eff && self.primed {
                // Any effect inside an inner loop repeats before a primed op
                // on the next inner iteration, so outer deopt would replay it.
                self.primed_after_effect = true;
            }
            if inner_eff && self.index_read {
                // The same holds for an `nth` read anywhere in the inner body.
                self.index_after_effect = true;
            }
            self.index_read |= before_index;
            self.primed |= before_primed;
            self.inner = saved;
            Inner {
                slots: slots.into(),
                inits: inits.into(),
                body,
            }
        });
        self.lex.truncate(mark);
        out
    }

    fn invoke_expr(&mut self, head: &Expr, args: &[Expr]) -> IExpr {
        if let Some(e) = self.static_math_expr(head, args) {
            return e;
        }
        self.inline(head, args)
    }

    fn static_math_expr(&mut self, head: &Expr, args: &[Expr]) -> Option<IExpr> {
        let Expr::Global(v) = head else { return None };
        if v.sym.namespace() != Some("clojure.core") || v.sym.name() != "__static*" {
            return None;
        }
        let ([fqn, mem], rest) = args.split_first_chunk::<2>()?;
        let cls = expr_str(fqn)?;
        let name = expr_str(mem)?;
        if let ("java.lang.Long", "remainderUnsigned", [x, y]) = (cls, name, rest) {
            let a = self.expr(x);
            return Some(calc(Calc::Op2(IntOp2::RemUnsigned, a, self.expr(y))));
        }
        if cls != "java.lang.Math" {
            return None;
        }
        match rest {
            [x] => math1_op(name).map(|op| calc(Calc::Fp(FpCalc::Math1(op, self.expr(x))))),
            [x, y] => math2_op(name).map(|op| {
                let a = self.expr(x);
                calc(Calc::Fp(FpCalc::Math2(op, a, self.expr(y))))
            }),
            _ => None,
        }
    }

    /// A call through a var holding a closure, inlined: the params
    /// bound (one of the body's outer locals passes as itself, so a
    /// collection param reads it in place; anything else through a
    /// slot), then the arity's body in the callee's own frame. The
    /// program enters only while the var holds that closure
    /// ([`RootSite`]) and the call depth leaves room for the calls.
    fn inline(&mut self, head: &Expr, args: &[Expr]) -> IExpr {
        match self.inline_with(head, args, Self::seq_expr) {
            Some((binds, value)) => IExpr::Ctl(Box::new(Ctl::Let(binds.into(), value))),
            None => IExpr::Deopt,
        }
    }

    /// A call run for effect, inlined as statements (its value
    /// dropped).
    fn inline_stmt(&mut self, head: &Expr, args: &[Expr]) -> Stmt {
        match self.inline_with(head, args, Self::stmt_seq) {
            Some((binds, body)) => Stmt::Let(binds.into(), body.into()),
            None => Stmt::Expr(IExpr::Deopt),
        }
    }

    /// [`Self::inline`]'s frame: the param bindings, and the body as
    /// `lower` builds it in the callee's frame.
    fn inline_with<R>(
        &mut self,
        head: &Expr,
        args: &[Expr],
        lower: impl FnOnce(&mut Self, &[Expr]) -> R,
    ) -> Option<(Vec<(usize, IExpr)>, R)> {
        let found = match head {
            Expr::Global(var) if self.may_inline(var) => {
                self.host.callee(var, args.len()).map(|c| (var, c))
            }
            _ => None,
        };
        let (var, callee) = found?;
        let body = callee.arities[callee.index].body.as_slice();
        let mut binds = Vec::new();
        let mut lex = Vec::with_capacity(args.len());
        for a in args {
            let bound = match a {
                Expr::Local(idx) => self.lookup(*idx),
                other => {
                    let e = self.expr(other);
                    let s = self.slot();
                    binds.push((s, e));
                    Some(Lex::Slot(s))
                }
            };
            lex.push(bound?);
        }
        let base = std::mem::replace(&mut self.body_base, callee.base);
        let outer = std::mem::replace(&mut self.lex, lex);
        self.inlined += 1;
        self.stack.push(var.id);
        self.max_depth = self.max_depth.max(self.stack.len());
        let value = lower(self, body);
        self.stack.pop();
        self.lex = outer;
        self.body_base = base;
        if let Some(expect) = callee.expect {
            self.roots.push(RootSite {
                sid: crate::vm::next_site(),
                var: var.clone(),
                expect,
            });
        }
        Some((binds, value))
    }

    /// Whether a call through `var` may inline here: not inside its
    /// own inlining (recursion stays a real call), and within the
    /// nesting and per-loop budgets.
    fn may_inline(&self, var: &Var) -> bool {
        self.stack.len() < MAX_INLINE && self.inlined < MAX_INLINED && !self.stack.contains(&var.id)
    }

    /// An analyzer-inlined call: the body already sits in the
    /// caller's frame, so it compiles like the site's own `let`
    /// (within the inlining budget), validated by a root site.
    fn inline_call(&mut self, inlined: &InlineCall) -> IExpr {
        if self.inlined >= MAX_INLINED {
            return IExpr::Deopt;
        }
        self.inlined += 1;
        let mark = self.lex.len();
        let fresh = self.body_base + mark;
        let mut binds = Vec::with_capacity(inlined.args.len());
        for a in &inlined.args {
            let e = self.expr(a);
            let s = self.slot();
            self.lex.push(Lex::Slot(s));
            binds.push((s, e));
        }
        let shifted =
            crate::expr::shift_inline_body(&inlined.body, inlined.base, fresh).expect("validated");
        let out = IExpr::Ctl(Box::new(Ctl::Let(binds.into(), self.seq_expr(&shifted))));
        self.lex.truncate(mark);
        self.roots.push(RootSite {
            sid: crate::vm::next_site(),
            var: inlined.var.clone(),
            expect: Arc::clone(&inlined.expect),
        });
        out
    }

    /// A direct core call in value position.
    fn call(&mut self, call: &DirectCall) -> IExpr {
        let e = self.call_expr(call);
        let is_primed = matches!(
            crate::vm_ops::core_name(call),
            Some("+'") | Some("-'") | Some("*'") | Some("inc'") | Some("dec'")
        );
        self.primed |= is_primed;
        self.primed_after_effect |= is_primed && self.seen_effect;
        if !matches!(e, IExpr::Deopt) {
            let site = self.host.site(call);
            self.sites.push(site);
        }
        e
    }

    fn call_expr(&mut self, call: &DirectCall) -> IExpr {
        let args = &call.args;
        if let Some(op) = crate::vm_ops::int_value_op(call) {
            return match op {
                IntCtor::One(op) => calc(Calc::Op1(op, self.expr(&args[0]))),
                IntCtor::Two(op) => {
                    let a = self.expr(&args[0]);
                    let b = self.expr(&args[1]);
                    self.note_int_division(op);
                    calc(Calc::Op2(op, a, b))
                }
            };
        }
        if let Some(op) = crate::vm_ops::int_fold_op(call) {
            return self.fold(op, args);
        }
        if let Some(name) = crate::vm_ops::core_name(call) {
            if let Some(e) = self.core_calc_expr(name, args) {
                return e;
            }
        }
        match self.test_call(call) {
            Some(c) => IExpr::Ctl(Box::new(Ctl::Test(c))),
            None => IExpr::Deopt,
        }
    }

    fn core_calc_expr(&mut self, name: &str, args: &[Expr]) -> Option<IExpr> {
        Some(match (name, args) {
            ("/", args) if !args.is_empty() => self.div_expr(args),
            ("nth", [coll, i]) => self.nth_expr(coll, i),
            ("get-in", [coll, Expr::VecLit(keys, None)]) => return self.get_in_expr(coll, keys),
            ("aget", [coll, i]) if self.host.supports_array_read() => {
                self.read_coll(coll).map_or(IExpr::Deopt, |l| {
                    calc(Calc::Index(l, self.expr(i), IndexRead::Aget))
                })
            }
            ("count", [coll]) => self
                .read_coll(coll)
                .map_or(IExpr::Deopt, |l| calc(Calc::Count(l))),
            ("int", [x]) => self.integral_cast(Cast::Int, x),
            ("long", [x]) => self.integral_cast(Cast::Long, x),
            ("double", [x]) => calc(Calc::Fp(FpCalc::Cast(Cast::Double, self.expr(x)))),
            ("abs", [x]) => calc(Calc::Fp(FpCalc::Math1(MathOp1::Abs, self.expr(x)))),
            _ => return None,
        })
    }

    fn get_in_expr(&mut self, coll: &Expr, keys: &[Expr]) -> Option<IExpr> {
        let [row, col] = keys else {
            return None;
        };
        let coll = self.read_coll(coll)?;
        let row = self.expr(row);
        let col = self.expr(col);
        self.note_deopt_read();
        Some(calc(Calc::Nth2(coll, row, col)))
    }

    /// Records a read or operation that may deoptimize: an `nth` or two-key
    /// read whose result cannot be unboxed, a destructuring read, an integer
    /// division, or an `int`/`long` cast. The restart replays the whole
    /// iteration, so such a read after an effect of the same iteration needs
    /// that effect undone (see `index_after_effect`).
    fn note_deopt_read(&mut self) {
        self.index_read = true;
        self.index_after_effect |= self.seen_effect;
    }

    /// Integer division deoptimizes on a zero divisor, and on `MIN / -1`.
    fn note_int_division(&mut self, op: IntOp2) {
        if op.is_division() {
            self.note_deopt_read();
        }
    }

    /// `int` and `long` deoptimize when their operand is out of range.
    fn integral_cast(&mut self, cast: Cast, x: &Expr) -> IExpr {
        let x = self.expr(x);
        self.note_deopt_read();
        calc(Calc::Fp(FpCalc::Cast(cast, x)))
    }

    fn div_expr(&mut self, args: &[Expr]) -> IExpr {
        if let [x] = args {
            return calc(Calc::Fp(FpCalc::Div(IExpr::Kst(Sv::int(1)), self.expr(x))));
        }
        let mut acc = self.expr(&args[0]);
        for a in &args[1..] {
            acc = calc(Calc::Fp(FpCalc::Div(acc, self.expr(a))));
        }
        acc
    }

    fn nth_expr(&mut self, coll: &Expr, idx: &Expr) -> IExpr {
        if let Some(loc) = self.read_coll(coll) {
            let index = self.expr(idx);
            self.note_deopt_read();
            return calc(Calc::Index(loc, index, IndexRead::Nth));
        }
        if let Expr::Local(i) = coll {
            if let Some(Lex::NthRef(loc, row_slot)) = self.lookup(*i) {
                let index = self.expr(idx);
                self.note_deopt_read();
                return calc(Calc::Nth2(loc, IExpr::Slot(row_slot), index));
            }
        }
        if let Expr::DirectNative(inner) = coll {
            if let (Some("nth"), [outer, i]) =
                (crate::vm_ops::core_name(inner), inner.args.as_slice())
            {
                if let Some(loc) = self.read_coll(outer) {
                    let site = self.host.site(inner);
                    self.sites.push(site);
                    let outer_i = self.expr(i);
                    let index = self.expr(idx);
                    self.note_deopt_read();
                    return calc(Calc::Nth2(loc, outer_i, index));
                }
            }
        }
        IExpr::Deopt
    }

    /// An n-ary op as its left fold (see `vm_ops::int_fold_op`).
    fn fold(&mut self, op: IntOp2, args: &[Expr]) -> IExpr {
        self.note_int_division(op);
        let mut acc = self.expr(&args[0]);
        for a in &args[1..] {
            acc = calc(Calc::Op2(op, acc, self.expr(a)));
        }
        acc
    }

    /// A test: `and`/`or` shapes, comparison calls, else truthiness.
    fn cond(&mut self, e: &Expr) -> Cond {
        if let Some((a, b, and)) = crate::vm::and_or_shape(e, self.next_index()) {
            if !self.reads(b, self.next_index()) {
                let a = Box::new(self.cond(a));
                // `b` is analyzed with the shape's local bound.
                let mark = self.lex.len();
                let g = self.slot();
                self.lex.push(Lex::Slot(g));
                let b = Box::new(self.cond(b));
                self.lex.truncate(mark);
                return if and { Cond::And(a, b) } else { Cond::Or(a, b) };
            }
        }
        if let Expr::DirectNative(call) = e {
            if let Some(c) = self.test_call(call) {
                let site = self.host.site(call);
                self.sites.push(site);
                return c;
            }
        }
        if let Expr::Literal(v) = e {
            return Cond::Leaf(Cmp::Truthy(IExpr::Kst(Sv::bool(v.is_truthy()))));
        }
        Cond::Leaf(Cmp::Truthy(self.expr(e)))
    }

    /// A comparison or predicate call as a test (its site is the
    /// caller's to record).
    fn test_call(&mut self, call: &DirectCall) -> Option<Cond> {
        let args = &call.args;
        match (crate::vm_ops::core_name(call)?, args.as_slice()) {
            ("=", [a, b]) => return Some(Cond::Leaf(Cmp::Eq(self.expr(a), self.expr(b)))),
            ("not=", [a, b]) => {
                let eq = Cond::Leaf(Cmp::Eq(self.expr(a), self.expr(b)));
                return Some(Cond::Not(Box::new(eq)));
            }
            ("not", [a]) => return Some(Cond::Not(Box::new(self.cond(a)))),
            _ => {}
        }
        Some(match crate::vm_ops::int_test_op(call)? {
            IntTestCtor::One(op) => Cond::Leaf(Cmp::T1(op, self.expr(&args[0]))),
            IntTestCtor::Two(op) => {
                let a = self.expr(&args[0]);
                Cond::Leaf(Cmp::T2(op, a, self.expr(&args[1])))
            }
        })
    }

    /// A body (forms of a `loop`, `let`, or `do`): statements, then
    /// a tail node.
    fn body(&mut self, forms: &[Expr]) -> Node {
        let Some((last, init)) = forms.split_last() else {
            return Node::Deopt;
        };
        let stmts = self.stmt_seq(init);
        let rest = self.node(last);
        if stmts.is_empty() {
            rest
        } else {
            Node::Seq(stmts.into(), Box::new(rest))
        }
    }

    fn node(&mut self, e: &Expr) -> Node {
        match e {
            Expr::If { test, then, els } => {
                if let Some(chosen) = const_branch(test, then, els) {
                    return self.node(chosen);
                }
                let c = self.cond(test);
                let (a, b) =
                    self.branch_effects(|s| Box::new(s.node(then)), |s| Box::new(s.node(els)));
                Node::If(c, a, b)
            }
            Expr::Let { bindings, body } => {
                let mark = self.lex.len();
                let out = match self.let_bindings(bindings, body) {
                    Some(binds) => Node::Let(binds.into(), Box::new(self.body(body))),
                    None => Node::Deopt,
                };
                self.lex.truncate(mark);
                out
            }
            Expr::Do(forms) => self.body(forms),
            other => self.leaf(other),
        }
    }

    /// Forms run for effect, in order.
    fn stmt_seq(&mut self, forms: &[Expr]) -> Vec<Stmt> {
        let mut out = Vec::new();
        for f in forms {
            out.extend(self.stmts_of(f));
        }
        out
    }

    /// The statements a form run for effect lowers to (a literal or a
    /// local does nothing; any other value is computed for its
    /// misses and dropped).
    fn stmts_of(&mut self, e: &Expr) -> Vec<Stmt> {
        let st = match e {
            Expr::Literal(_) | Expr::Local(_) => return Vec::new(),
            Expr::Do(forms) => return self.stmt_seq(forms),
            Expr::If { test, then, els } => return self.if_stmts(test, then, els),
            Expr::Let { bindings, body } => {
                let mark = self.lex.len();
                let out = match self.let_bindings(bindings, body) {
                    Some(binds) => Stmt::Let(binds.into(), self.stmt_seq(body).into()),
                    None => Stmt::Expr(IExpr::Deopt),
                };
                self.lex.truncate(mark);
                out
            }
            Expr::Loop { bindings, body } => match self.loop_inner(bindings, body) {
                Some(inner) => Stmt::Loop(inner),
                None => Stmt::Expr(IExpr::Deopt),
            },
            Expr::DirectNative(call) => match self.effect_call(call) {
                Some((_, eff)) => Stmt::Effect(eff),
                None => Stmt::Expr(self.call(call)),
            },
            Expr::Invoke { head, args, .. } => self.inline_stmt(head, args),
            other => Stmt::Expr(self.expr(other)),
        };
        vec![st]
    }

    fn if_stmts(&mut self, test: &Expr, then: &Expr, els: &Expr) -> Vec<Stmt> {
        if let Some(chosen) = const_branch(test, then, els) {
            return self.stmts_of(chosen);
        }
        let c = self.cond(test);
        let (a, b) = self.branch_effects(|s| s.stmts_of(then), |s| s.stmts_of(els));
        vec![Stmt::If(c, a.into(), b.into())]
    }

    /// `(assoc! t k v)`, `(conj! t v)` or `(pop! t)` over a boxed
    /// local: its target and the effect.
    fn effect_call(&mut self, call: &DirectCall) -> Option<(Loc, Effect)> {
        self.effect_of(call, crate::vm_ops::core_name(call)?, false)
    }

    /// [`Self::effect_call`] as `name` (a transient op), on an `owned`
    /// loop variable for its persistent form (see
    /// [`Host::owned_vectors`]).
    fn effect_of(&mut self, call: &DirectCall, name: &str, owned: bool) -> Option<(Loc, Effect)> {
        let (t, effect) = match (name, call.args.as_slice()) {
            ("assoc!", [t, k, v]) => {
                let t = self.boxed_local(t)?;
                (t, Effect::Assoc(t, Path::Flat(self.expr(k)), self.expr(v)))
            }
            ("assoc-in", [t, Expr::VecLit(path, None), v]) if owned => {
                let [i, k] = path.as_slice() else {
                    return None;
                };
                let t = self.boxed_local(t)?;
                let path = Path::Row(self.expr(i), self.expr(k));
                (t, Effect::Assoc(t, path, self.expr(v)))
            }
            ("conj!", [t, v]) => {
                let t = self.boxed_local(t)?;
                (t, Effect::Conj(t, self.expr(v)))
            }
            ("pop!", [t]) => {
                let t = self.boxed_local(t)?;
                (t, Effect::Pop(t))
            }
            _ => return None,
        };
        if let Loc::Reg(r) = t {
            if let Some(p) = self.targets.iter().position(|x| *x == r) {
                let marks = if owned {
                    &mut self.owned
                } else {
                    &mut self.banged
                };
                marks[p] = true;
            }
        }
        let site = self.host.site(call);
        self.sites.push(site);
        self.seen_effect = true;
        Some((t, effect))
    }

    /// The iteration's end: a `recur`, or an exit value.
    fn leaf(&mut self, e: &Expr) -> Node {
        if let Expr::Recur(args) = e {
            if let Some(node) = self.recur_self_effects(args) {
                return node;
            }
            let ops = self.recur(args);
            self.plain |= ops.is_some();
            return ops.map_or(Node::Deopt, |ops| Node::Leaf(Leaf::Recur(ops.into())));
        }
        // `(assoc! t …)`/`(conj! t …)`/`(pop! t)` answers the transient.
        if let Expr::DirectNative(call) = e {
            if let Some((t, eff)) = self.effect_call(call) {
                let exit = Node::Leaf(Leaf::Exit(ExitVal::Box(t)));
                return Node::Seq(Box::new([Stmt::Effect(eff)]), Box::new(exit));
            }
        }
        Node::Leaf(Leaf::Exit(self.exit(e)))
    }

    /// A `recur` whose operands update their own target's transient
    /// (`(assoc! v k x)`, `(conj! v x)` or `(pop! v)` in `v`'s slot):
    /// each runs as an effect and its slot passes through (an
    /// effect answers its transient). `None` when no operand is one.
    /// The effects run after the other operands' values, in slot
    /// order, so the other operands must read no collection (see
    /// [`sinks`]): otherwise the leaf misses, as the operand would.
    fn recur_self_effects(&mut self, args: &[Expr]) -> Option<Node> {
        let mut rest: Option<Vec<Expr>> = None;
        let mut calls = Vec::new();
        for (p, a) in args.iter().enumerate() {
            let Some((t, call, op)) = self.self_effect_target(p, a) else {
                continue;
            };
            rest.get_or_insert_with(|| args.to_vec())[p] = Expr::Local(t);
            calls.push((call, op));
        }
        let Some(ops) = self.recur(&rest?) else {
            return Some(Node::Deopt);
        };
        if ops.iter().flatten().any(reads_coll) {
            return Some(Node::Deopt);
        }
        let mut effects = Vec::with_capacity(calls.len());
        let mut plain = true;
        for (call, (name, owned)) in calls {
            match self.effect_of(call, name, owned) {
                Some((_, eff)) => effects.push(Stmt::Effect(eff)),
                None => return Some(Node::Deopt),
            }
            plain &= !owned;
        }
        self.plain |= plain;
        let leaf = Node::Leaf(Leaf::Recur(ops.into()));
        Some(Node::Seq(effects.into(), Box::new(leaf)))
    }

    /// The lexical index of outer loop target `p` when `a` is an
    /// `assoc!`, `conj!` or `pop!` on it, with the transient op and
    /// whether `a` is its persistent form (`assoc`, `conj`, `pop`; see
    /// [`Host::owned_vectors`]).
    fn self_effect_target<'e>(
        &mut self,
        p: usize,
        a: &'e Expr,
    ) -> Option<(usize, &'e DirectCall, (&'static str, bool))> {
        let Expr::DirectNative(call) = a else {
            return None;
        };
        let owned = self.host.owned_vectors() && self.stack.is_empty();
        let op = self_effect_op(crate::vm_ops::core_name(call)?, owned)?;
        let Some(Expr::Local(idx)) = call.args.first() else {
            return None;
        };
        let own = self.inner.is_none() && *idx < self.body_base;
        (own && matches!(self.var(*idx), Ok(q) if q == p)).then_some((*idx, call, op))
    }

    /// A `recur`'s operands (`None` for a passthrough variable).
    fn recur(&mut self, args: &[Expr]) -> Option<Vec<Option<IExpr>>> {
        let slots = self.inner.clone();
        let mut ops = Vec::with_capacity(args.len());
        for (p, a) in args.iter().enumerate() {
            ops.push(match (&slots, a) {
                (None, Expr::Local(idx))
                    if *idx < self.body_base && matches!(self.var(*idx), Ok(q) if q == p) =>
                {
                    None
                }
                (None, a) => match self.expr(a) {
                    IExpr::Deopt => return None,
                    e => {
                        self.scalar[p] = true;
                        Some(e)
                    }
                },
                (Some(_), a) => Some(self.expr(a)),
            });
        }
        Some(ops)
    }

    /// An exit value: a literal, an outer loop variable, a boxed
    /// local, or a scalar expression (an inner loop's value must be
    /// one; a statement loop drops it).
    fn exit(&mut self, e: &Expr) -> ExitVal {
        if self.inner.is_some() {
            return match e {
                Expr::Literal(v) if Sv::of(v).is_none() => ExitVal::Const(v.clone()),
                other => ExitVal::Expr(self.expr(other)),
            };
        }
        match e {
            Expr::Literal(v) => ExitVal::Const(v.clone()),
            Expr::Local(idx) if *idx < self.body_base => match self.var(*idx) {
                Ok(p) => ExitVal::Var(p),
                Err(loc) => ExitVal::Box(loc),
            },
            other => {
                let primed = self.primed;
                let ie = self.expr(other);
                if self.boxed_exit(other, &ie) {
                    // Its scalar form never runs, nor its operators.
                    self.primed = primed;
                    ExitVal::Boxed(other.clone())
                } else {
                    ExitVal::Expr(ie)
                }
            }
        }
    }

    /// Whether exit `e`, whose scalar form `ie` always misses, runs boxed
    /// when the loop ends instead (#271): an outer loop's own exit (not an
    /// inlined callee's) reading only locals bound before the loop.
    fn boxed_exit(&self, e: &Expr, ie: &IExpr) -> bool {
        let first = self.targets.iter().min().copied().unwrap_or(0);
        self.stack.is_empty() && misses(ie) && outer_only(e, first)
    }
}

/// Whether `e` reads only locals below `limit` and binds none: literals,
/// var reads, calls, collection literals and `if` over such forms.
fn outer_only(e: &Expr, limit: usize) -> bool {
    match e {
        Expr::Local(i) => *i < limit,
        Expr::Literal(_) | Expr::Quote(_) | Expr::Global(_) | Expr::VarRef(_) => true,
        Expr::DirectNative(call) => all_outer(&call.args, limit),
        Expr::Invoke { head, args, .. } => outer_only(head, limit) && all_outer(args, limit),
        Expr::If { test, then, els } => {
            outer_only(test, limit) && outer_only(then, limit) && outer_only(els, limit)
        }
        other => outer_only_lit(other, limit),
    }
}

/// [`outer_only`] over collection literals (split for the complexity
/// budget): anything else binds or reads in ways the exit cannot.
fn outer_only_lit(e: &Expr, limit: usize) -> bool {
    match e {
        Expr::VecLit(items, _) | Expr::SetLit(items, _) => all_outer(items, limit),
        Expr::MapLit(pairs, _) => pairs
            .iter()
            .all(|(k, v)| outer_only(k, limit) && outer_only(v, limit)),
        _ => false,
    }
}

fn all_outer(xs: &[Expr], limit: usize) -> bool {
    xs.iter().all(|x| outer_only(x, limit))
}

/// An exit value's scalar expression, if any.
fn exit_expr(v: &ExitVal) -> std::option::IntoIter<&IExpr> {
    match v {
        ExitVal::Expr(e) => Some(e),
        _ => None,
    }
    .into_iter()
}

fn const_branch<'a>(test: &Expr, then: &'a Expr, els: &'a Expr) -> Option<&'a Expr> {
    match test {
        Expr::Literal(v) => Some(if v.is_truthy() { then } else { els }),
        _ => None,
    }
}

/// Inspect every occurrence of `Expr::Local(target)` inside `e`:
/// `state.0` stays `true` while every reference is directly the collection arg
/// of a 2-arg `clojure.core/nth`; `state.1` becomes `true` once such a read is
/// reached along an unconditional path.
fn scan_nth_ref(e: &Expr, target: usize, in_uncond: bool, state: &mut (bool, bool)) {
    if !state.0 {
        return;
    }
    if let Expr::DirectNative(call) = e {
        if crate::vm_ops::core_name(call) == Some("nth") {
            if let [Expr::Local(i), idx_e] = call.args.as_slice() {
                if *i == target {
                    state.1 |= in_uncond;
                    scan_nth_ref(idx_e, target, in_uncond, state);
                    return;
                }
            }
        }
    }
    match e {
        Expr::Local(i) if *i == target => state.0 = false,
        Expr::If { test, then, els } => {
            scan_nth_ref(test, target, in_uncond, state);
            scan_nth_ref(then, target, false, state);
            scan_nth_ref(els, target, false, state);
        }
        Expr::Fn(_) | Expr::CaseStar { .. } | Expr::Try { .. } => {
            crate::aot_front::for_each_child(e, &mut |c| scan_nth_ref(c, target, false, state));
        }
        _ => {
            crate::aot_front::for_each_child(e, &mut |c| {
                scan_nth_ref(c, target, in_uncond, state);
            });
        }
    }
}

fn expr_str(e: &Expr) -> Option<&str> {
    match e {
        Expr::Quote(Value::Str(s)) | Expr::Literal(Value::Str(s)) => Some(s.as_ref()),
        _ => None,
    }
}

fn math1_op(name: &str) -> Option<MathOp1> {
    match name {
        "abs" => Some(MathOp1::Abs),
        "sqrt" => Some(MathOp1::Sqrt),
        _ => MATH_UNARY
            .iter()
            .position(|r| r.0 == name)
            .map(|i| MathOp1::Unary(i as u8)),
    }
}

fn math2_op(name: &str) -> Option<MathOp2> {
    MATH_BINARY
        .iter()
        .position(|r| r.0 == name)
        .map(|i| MathOp2(i as u8))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use super::{
        Callee, Cast, Co, ExitVal, FpStep, Host, Ins, IntOp1, IntOp2, IntTest1, IntTest2, Leaf,
        Loc, MathOp1, MathOp2, Node, Path, Site, Step, Sv, Var, compile_aot_loop, expr_str,
        math1_op, math1_sv, math2_op, op1_sv, op2_sv, test1_sv, test2_sv,
    };
    use crate::aot_front::front_end;
    use crate::expr::{DirectCall, Expr};
    use crate::ns::boot;

    struct MinimalHost;

    impl Host for MinimalHost {
        fn resolve_local(&mut self, idx: usize) -> Loc {
            Loc::Reg(idx)
        }

        fn reads(&self, _expr: &Expr, _g: usize) -> bool {
            false
        }

        fn site(&self, call: &DirectCall) -> Site {
            Site::new(Arc::clone(&call.site))
        }

        fn callee(&self, _var: &Var, _argc: usize) -> Option<Callee> {
            None
        }
    }

    #[test]
    fn host_owned_vectors_defaults_to_false() {
        // Drive every required method too, so the minimal host adds no
        // uncovered lines; the default `owned_vectors` answers `false`.
        let mut ev = boot();
        let front = front_end(&mut ev, "(+ 1 2)", "host.clj").expect("plan");
        let expr = &front.units[0].expr;
        assert!(matches!(expr, Expr::DirectNative(_)));
        let mut host = MinimalHost;
        assert!(matches!(host.resolve_local(3), Loc::Reg(3)));
        assert!(!host.reads(expr, 0));
        // A match guard, not `if let`: an `if let` with no `else` leaves its
        // closing brace uncovered once the pattern always matches.
        assert!(matches!(expr, Expr::DirectNative(call) if {
            let _site = host.site(call);
            host.callee(&call.var, 2).is_none()
        }));
        assert!(!host.owned_vectors());
    }

    /// The exit leaves of a scalar loop body.
    fn exits<'n>(n: &'n Node, out: &mut Vec<&'n ExitVal>) {
        match n {
            Node::If(_, a, b) => {
                exits(a, out);
                exits(b, out);
            }
            Node::Let(_, body) | Node::Seq(_, body) => exits(body, out),
            Node::Leaf(Leaf::Exit(v)) => out.push(v),
            Node::Leaf(Leaf::Recur(_)) | Node::Deopt => {}
        }
    }

    /// Whether the exit of `(loop [i 0] (let [j (inc i)] (if (< i 3)
    /// (recur j) EXIT)))` in `(fn [a b] …)` runs boxed (`None`: the loop
    /// is not scalar). The units before `f` take each miss of the search.
    fn boxed_exit_of(exit: &str) -> Option<bool> {
        let src = format!(
            "1 (def g 1) (def h (fn [] 2)) \
             (def f (fn [a b] (loop [i 0] (let [j (inc i)] (if (< i 3) (recur j) {exit})))))"
        );
        let mut ev = boot();
        let front = front_end(&mut ev, &src, "t.clj").expect("plan");
        let callees = HashMap::new();
        let body = front.units.iter().find_map(|u| match &u.expr {
            Expr::Def(d) if d.init.is_some() => match d.init.as_deref().unwrap() {
                Expr::Fn(fun) => match &fun.arities[0].body[0] {
                    Expr::Loop { body, .. } => Some(body.clone()),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        });
        let ast = compile_aot_loop(&body.expect("loop"), &[2], 3, &callees, |_| false)?;
        let mut out = Vec::new();
        exits(&ast.node, &mut out);
        Some(out.iter().any(|v| matches!(v, ExitVal::Boxed(_))))
    }

    #[test]
    fn exits_over_outer_locals_run_boxed_271() {
        for exit in [
            "(persistent! a)",
            "(a b)",
            "[a 'q g #'g 1]",
            "#{a}",
            "{:k a}",
            "[(if (persistent! a) a b)]",
            "(+' (count (persistent! a)) 1)",
        ] {
            assert_eq!(boxed_exit_of(exit), Some(true), "{exit}");
        }
        // A loop variable or a body binding keeps the scalar form.
        for exit in [
            "[i (persistent! a)]",
            "[j (persistent! a)]",
            "[(let [z a] (persistent! z))]",
        ] {
            assert_eq!(boxed_exit_of(exit), Some(false), "{exit}");
        }
        // A scalar exit over outer locals stays scalar.
        assert_eq!(boxed_exit_of("(count a)"), Some(false));
    }

    #[test]
    fn vm_scalar_loops_deopt_at_boxed_exits_271() {
        let mut ev = boot();
        let v = ev
            .eval_source(
                "(defn sq [n] (let [acc (transient [])]
                   (loop [i 0] (if (= i n) (persistent! acc) (do (conj! acc (* i i)) (recur (inc i)))))))
                 (let [v (sq 5000)] (= [(count v) (nth v 4999)] [5000 24990001]))",
            )
            .expect("eval");
        assert_eq!(v.last(), Some(&clj_value::Value::Bool(true)));
    }

    #[test]
    fn scalar_loops_read_only_the_subvector_window() {
        let mut ev = boot();
        ev.set_eager_tier(true);
        let values = ev
            .eval_source(
                "(defn fold-window [v limit]
                   (loop [i 0 acc 0]
                     (if (< i limit)
                       (recur (inc i) (+ acc (nth v i)))
                       (+ acc (count v)))))
                 (let [v (subvec [100 2 3 5 200] 1 4)]
                   (and (= 13 (fold-window v 3))
                        (= 3 (fold-window v 0))
                        (= :bounds (try (fold-window v 4)
                                        (catch IndexOutOfBoundsException _ :bounds)))))",
            )
            .expect("eval");
        assert_eq!(values.last(), Some(&clj_value::Value::Bool(true)));
    }

    #[test]
    fn ins_retarget_updates_matching_dest_only() {
        let mut ins = Ins::Co(Co::Count(1, 0));
        assert!(!ins.retarget(2, 3));
        assert!(ins.retarget(1, 3));
        assert!(!Ins::Miss.retarget(1, 3));
    }

    #[test]
    fn compile_aot_loop_inlines_callee_and_tracks_primed() {
        let src = "(def x 1)
                   (def step (fn [x n] (< x n)))
                   (def f (fn [s]
                     (loop [i 0 acc 0]
                       (if (and (step i (count s)) (< i 10))
                         (if (pos? (inc i))
                           (recur (inc i) (+' acc i))
                           acc)
                         acc))))
                   1";
        let mut ev = boot();
        ev.eval_source(
            "(defn step-vm [x] (+ x 1)) (defn run-vm [] (loop [i 0] (if (< i 5000) (recur (step-vm i)) i))) (run-vm)",
        )
        .expect("vm inline");
        let front = front_end(&mut ev, src, "t.clj").expect("plan");
        let mut callees = HashMap::new();
        let mut ast = None;
        for u in &front.units {
            if let Some((sym, init)) = match &u.expr {
                Expr::Def(d) => d.init.as_ref().map(|init| (&d.sym, init)),
                _ => None,
            } {
                if let Expr::Fn(fun) = init.as_ref() {
                    let ns = sym.namespace().unwrap_or("user").to_owned();
                    callees.insert((ns, sym.name().to_owned()), Arc::clone(&fun.arities));
                    if let Expr::Loop { body, .. } = &fun.arities[0].body[0] {
                        ast = compile_aot_loop(body, &[1, 2], 3, &callees, |_| false);
                    }
                }
            }
        }
        let ast = ast.expect("scalar ast");
        assert!(ast.primed);
        assert_eq!(ast.scalar, vec![true, true]);
        assert!(compile_aot_loop(&[Expr::Local(1)], &[1], 2, &callees, |_| false).is_none());
    }

    #[test]
    fn owned_vector_loops_keep_persistent_semantics() {
        // A vector loop variable recurring as `(assoc v k x)`, `(conj v
        // x)` or `(pop v)` runs in place only while nothing else holds
        // it; every answer, error and untouched shared vector matches
        // the boxed road.
        let mut ev = boot();
        ev.set_eager_tier(true);
        let src = r#"
(defn fill [n] (loop [j 1 v (vec (repeat (inc n) false))]
  (if (> j n) v (recur (inc j) (assoc v j (or (odd? j) (nth v (dec j))))))))
(defn sq [v n] (loop [i 0 v v] (if (< i n) (recur (inc i) (assoc v i (* i i))) v)))
(defn grow [n] (loop [i 0 v []] (if (< i n) (recur (inc i) (conj v i)) v)))
(defn skip [n] (loop [i 0 v []] (if (< i n) (recur (inc i) (assoc v (* 2 i) i)) v)))
(defn shrink [v n] (loop [i 0 v v] (if (< i n) (recur (inc i) (pop v)) v)))
(defn wide [n] (loop [i 0 v (vec (range 3000))] (if (< i n) (recur (inc i) (assoc v i 0)) (reduce + v))))
(defn mixed [n] (loop [i 0 v [0]]
  (cond (>= i n) v (odd? i) (recur (inc i) (assoc v 0 i)) :else (recur (inc i) (assoc! v 0 i)))))
(defn banged [n] (loop [i 0 v (transient [0 0])] (if (< i n) (recur (inc i) (assoc! v (mod i 2) i)) (persistent! v))))
(defn reads [n] (loop [i 1 v [1]] (if (< i n) (recur (inc i) (conj v (+ (nth v (dec i)) i))) v)))
(defn rc [n] (loop [i 0 v [0 0] s 0] (if (< i n) (recur (inc i) (assoc v (mod i 2) i) (+ s (nth v 1))) [v s])))
(defn rn [n] (loop [i 0 v []] (if (< i n) (recur (+ i (count (str i))) (conj v i)) v)))
(defn c1 [n] (loop [i 0 v [1]] (if (< i n) (recur (inc i) (conj v)) v)))
(defn nl [n] (loop [i 0 v [0]] (if (< i n) (recur (inc i) (assoc (vec v) 0 i)) v)))
(defn lw [n] (loop [i 0 v [0]] (if (< i n) (let [w v] (recur (inc i) (assoc w 0 i))) v)))
(defn sw [n] (loop [i 0 a [0] b [1]] (if (< i n) (recur (inc i) (assoc b 0 i) a) [a b])))
(defn gb [n] (loop [i 0 v (transient [])] (if (< i n) (recur (inc i) (conj! v i)) (persistent! v))))
(defn pb [n] (loop [i 0 v (transient [1 2 3])] (if (< i n) (recur (inc i) (pop! v)) (persistent! v))))
(defn cnt [n] (loop [i 0 v []] (if (< i n) (recur (inc i) (conj v i)) (count v))))
(defn ot [n] (let [t (transient [])] (loop [i 0] (if (< i n) (do (conj! t i) (recur (inc i))) (persistent! t)))))
(defn ut [n] (loop [i 0 v (transient [0])] (if (< i n) (recur (inc i) (assoc v 0 i)) v)))
(defn pw [n] (loop [i 0 v [0] s 0]
  (cond (>= i n) [v s] (odd? i) (recur (inc i) v (+ s i)) :else (recur (inc i) (conj v i) s))))
(defn bm [n] (loop [j 0 mp {} t (transient [0 0 0])]
  (if (= j n) [mp (persistent! t)] (if (odd? j) (do (assoc! t 0 j) (recur (inc j) mp t)) (recur (inc j) (assoc mp j j) t)))))
(defn a1 [n] (loop [i 0 v (vec (range 1)) w nil]
  (cond (>= i n) [v w] (= i 1) (recur (inc i) v v) :else (recur (inc i) (conj v i) w))))
(defn a2 [n] (loop [i 0 v (vec (range 1)) w [7]]
  (cond (>= i n) [v w] (= i 2) (recur (inc i) w w) :else (recur (inc i) (conj v i) w))))
(defn a3 [n] (loop [i 0 v (vec (range 1)) w nil] (if (< i n) (recur (inc i) (conj v i) v) [v w])))
(defn a4 [n] (loop [i 0 v (vec (range 1)) w nil]
  (cond (>= i n) [v w] (= i 1) (recur (inc i) v v) :else (recur (inc i) (assoc v 0 i) w))))
(defn two [n] (loop [i 0 a (vec (range 1)) b (vec (range 1))]
  (if (< i n) (recur (inc i) (conj a i) (conj b (- i))) [a b])))
(let [shared (vec (range 6))]
  [(fill 6)
   (sq (vec (range 40)) 40)
   [shared (sq shared 3)]
   (meta (sq (with-meta [1 2] {:m 1}) 2))
   (grow 5)
   (shrink [1 2 3 4] 2)
   (try (shrink [1] 2) (catch IllegalStateException _ :empty))
   (try (skip 3) (catch IndexOutOfBoundsException _ :oob))
   (wide 2)
   (sq {} 2)
   (try (mixed 3) (catch Exception _ :mixed))
   (banged 5)
   (reads 5)
   (with-redefs [assoc (fn [& _] [:r])] (sq [0] 2))
   [(rc 4) (rn 3) (c1 2) (nl 2) (lw 2) (sw 2) (gb 3) (pb 2) (cnt 4) (ot 3) (try (ut 2) (catch Throwable _ :ut)) (bm 4)]
   [(grow 3) (grow 3) (pw 4) (pw 4)]
   [(a1 3) (a2 4) (a3 3) (a4 3) (two 3)]])"#;
        let values = ev.eval_source(src).expect("owned vector loops");
        assert_eq!(
            clj_value::pr_to_string(values.last().unwrap(), &clj_value::PrintOpts::pr()),
            "[[false true true true true true true] \
             [0 1 4 9 16 25 36 49 64 81 100 121 144 169 196 225 256 289 324 361 400 441 484 529 576 625 676 729 784 841 900 961 1024 1089 1156 1225 1296 1369 1444 1521] \
             [[0 1 2 3 4 5] [0 1 4 3 4 5]] {:m 1} [0 1 2 3 4] [1 2] :empty :oob 4498499 {0 0, 1 1} :mixed [4 3] [1 2 4 7 11] [:r] \
             [[[2 3] 2] [0 1 2] [1] [1] [1] [[1] [0]] [0 1 2] [1] 4 [0 1 2] :ut [{0 0, 2 2} [3 0 0]]] \
             [[0 1 2] [0 1 2] [[0 0 2] 4] [[0 0 2] 4]] \
             [[[0 0 2] [0 0]] [[7 3] [7]] [[0 0 1 2] [0 0 1]] [[2] [0]] [[0 0 1 2] [0 0 -1 -2]]]]"
        );
    }

    #[test]
    fn owned_matrix_rows_update_in_place() {
        // `(assoc-in m [i k] x)` on an owned vector-of-vectors loop
        // variable updates the row copy-on-write: a row another value
        // holds never changes, and every miss answers like the boxed
        // road.
        let mut ev = boot();
        ev.set_eager_tier(true);
        let src = r#"
(defn lu [m] (loop [i 1 a m]
  (if (>= i (count a)) a
    (recur (inc i)
      (loop [j 0 r (assoc-in a [i 0] 0.5)]
        (if (>= j (count (nth r i))) r
          (recur (inc j) (assoc-in r [i j] (- (nth (nth r i) j) (* 0.5 (nth (nth r 0) j)))))))))))
(defn sr [m] (loop [j 0 r (vec m)] (if (< j 2) (recur (inc j) (assoc-in r [0 j] 9)) r)))
(defmacro at [m c] `(loop [j# 0 r# (into [] ~m)] (if (< j# 1) (recur (inc j#) (assoc-in r# [0 ~c] 7)) r#)))
(defn one [m] (loop [j 0 r (vec m)] (if (< j 2) (recur (inc j) (assoc-in r [j] [j])) r)))
(defn three [m] (loop [j 0 r (vec m)] (if (< j 2) (recur (inc j) (assoc-in r [0 0 j] j)) r)))
(defn pth [m p] (loop [j 0 r (vec m)] (if (< j 2) (recur (inc j) (assoc-in r p j)) r)))
(defn st [m] (loop [j 0 r (vec m)] (if (< j 2) (do (assoc-in r [0 0] 5) (recur (inc j) r)) r)))
(defn rb [w] (loop [j 0 r (into [] [[0 0] [0 0]]) w w]
  (if (< j 2) (recur (inc j) (assoc-in r [1 0] (inc j)) (conj w j)) [r w])))
(defn s0 [m] (loop [i 0 acc 0] (if (< i (count m)) (recur (inc i) (+ acc (nth (nth m i) 0))) acc)))
(defn c0 [m] (loop [i 0 acc 0] (if (< i (count m)) (recur (inc i) (+ acc (int (nth (nth m i) 0)))) acc)))
(let [m [[1 2] [3 4]]]
  [(lu [[1.0 2.0 3.0] [4.0 5.0 6.0] [7.0 8.0 9.0]])
   [(sr m) m]
   (at m 2)
   (try (at m 3) (catch IndexOutOfBoundsException _ :oob))
   (at [{0 1}] 0)
   (try (at [1 2] 0) (catch Exception _ :row))
   (try (at (vec (range 2)) 0) (catch Exception _ :ints))
   (one m)
   (three [[[0 0]]])
   (pth m [1 1])
   (st m)
   (let [w [9]] [(rb w) w])
   [(s0 [[1 2] [3 4]]) (s0 [[1.5] [2.5]]) (s0 [[1 :a] [2 :b]]) (c0 [[\a] [\b]])
    (try (s0 [(mapv str (range 300))]) (catch ClassCastException _ :str))]])"#;
        let values = ev.eval_source(src).expect("owned matrices");
        assert_eq!(
            clj_value::pr_to_string(values.last().unwrap(), &clj_value::PrintOpts::pr()),
            "[[[1.0 2.0 3.0] [0.0 4.0 4.5] [0.0 7.0 7.5]] \
             [[[9 9] [3 4]] [[1 2] [3 4]]] \
             [[1 2 7] [3 4]] :oob [{0 7}] :row :ints [[0] [1]] [[[0 1]]] [[1 2] [3 1]] [[1 2] [3 4]] \
             [[[[0 0] [2 0]] [9 0 1]] [9]] [4 4.0 3 195 :str]]"
        );
        let k = super::IExpr::Kst(Sv::int(0));
        assert!(Path::Flat(k.clone()).flat().is_some());
        assert!(Path::Row(k.clone(), k).flat().is_none());
    }

    #[test]
    fn scalar_array_reads_preserve_redefinition_and_errors() {
        let mut ev = boot();
        ev.set_eager_tier(true);
        let src = r#"
(defn sum-array [xs n]
  (loop [i 0 sum 0]
    (if (< i n) (recur (inc i) (+ sum (aget xs i))) sum)))
(let [xs (int-array [3 4 5])]
  [(sum-array xs 3)
   (with-redefs [aget (fn [_ _] 7)] (sum-array xs 3))
   (try (sum-array xs 4) (catch ArrayIndexOutOfBoundsException _ :bounds))
   (try (sum-array [3 4 5] 3) (catch Throwable _ :type))])"#;
        let values = ev.eval_source(src).expect("array loops");
        assert_eq!(
            clj_value::pr_to_string(values.last().unwrap(), &clj_value::PrintOpts::pr()),
            "[12 21 :bounds :type]"
        );
    }

    #[test]
    fn array_read_is_collection_access_and_leaves_nth_and_count_boxed() {
        use super::{Calc, IExpr, IndexRead, Loc, calc, coll_of, count, nth, reads_coll};

        let mut ev = boot();
        let array = ev.eval_source("(int-array 1)").unwrap().pop().unwrap();
        let coll = coll_of(&array);
        assert!(nth(&coll, Sv::int(0)).is_none());
        assert!(count(&coll).is_none());
        assert!(reads_coll(&calc(Calc::Index(
            Loc::Reg(0),
            IExpr::Kst(Sv::int(0)),
            IndexRead::Aget,
        ))));
    }

    #[test]
    fn aot_scalar_loop_compiles_array_argument_reads() {
        let src = "(identity 1)
                    (def not-fn 1)
                    (defn not-loop [] 1)
                    (def isum (fn [xs n]
                      (loop [i 0 sum 0]
                        (if (< i n) (recur (inc i) (+ sum (aget xs i))) sum))))";
        let mut ev = boot();
        let front = front_end(&mut ev, src, "array-param-loop.clj").expect("plan");
        let body = front
            .units
            .iter()
            .find_map(|unit| match &unit.expr {
                Expr::Def(d) if d.init.is_some() => match d.init.as_deref().unwrap() {
                    Expr::Fn(fun) => match &fun.arities[0].body[0] {
                        Expr::Loop { body, .. } => Some(body),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            })
            .expect("parameter array loop");
        let ast = compile_aot_loop(body, &[2, 3], 4, &HashMap::new(), |_| true)
            .expect("array argument loop should scalarize");

        assert!(is_scalar_aget(&ast.node), "expected scalar Aget AST");
    }

    fn is_scalar_aget(node: &Node) -> bool {
        matches!(
            node,
            Node::If(
                _,
                then_node,
                _
            ) if matches!(
                then_node.as_ref(),
                Node::Leaf(super::Leaf::Recur(args))
                    if matches!(
                        args.get(1),
                        Some(Some(super::IExpr::Calc(add)))
                            if matches!(
                                add.as_ref(),
                                super::Calc::Op2(
                                    _,
                                    _,
                                    super::IExpr::Calc(read)
                                ) if matches!(
                                    read.as_ref(),
                                    super::Calc::Index(
                                        _,
                                        _,
                                        super::IndexRead::Aget
                                    )
                                )
                            )
                    )
            )
        )
    }

    #[test]
    fn aot_scalar_loop_keeps_non_aget_reads_boxed() {
        let nth_read = super::Calc::Index(
            super::Loc::Reg(0),
            super::IExpr::Kst(super::Sv::int(0)),
            super::IndexRead::Nth,
        );
        let non_aget_ast = Node::If(
            super::Cond::Leaf(super::Cmp::Truthy(super::IExpr::Kst(super::Sv::int(1)))),
            Box::new(Node::Leaf(super::Leaf::Recur(
                vec![
                    None,
                    Some(super::IExpr::Calc(Box::new(super::Calc::Op2(
                        super::IntOp2::Add,
                        super::IExpr::Kst(super::Sv::int(0)),
                        super::IExpr::Calc(Box::new(nth_read)),
                    )))),
                ]
                .into_boxed_slice(),
            ))),
            Box::new(Node::Deopt),
        );
        assert!(!is_scalar_aget(&non_aget_ast));
    }

    #[test]
    fn aot_scalar_loop_compiles_global_array_reads() {
        let src = "(def xs (int-array [3 4 5]))
                   (loop [i 0 sum 0]
                     (if (< i 3) (recur (inc i) (+ sum (aget xs i))) sum))";
        let mut ev = boot();
        let front = front_end(&mut ev, src, "array-loop.clj").expect("plan");
        let body = front
            .units
            .iter()
            .find_map(|unit| match &unit.expr {
                Expr::Loop { body, .. } => Some(body),
                _ => None,
            })
            .expect("array loop");
        assert!(compile_aot_loop(body, &[0, 1], 2, &HashMap::new(), |_| true).is_some());
    }

    #[test]
    fn vm_scalar_two_key_lookup_keeps_general_get_in_semantics() {
        let mut ev = boot();
        let src = r#"
(defn sum-column [m row col]
  (loop [i 0 total 0]
    (if (< i 5000)
      (recur (inc i) (+ total (get-in m [row col])))
      total)))
[(sum-column [[2 3]] 0 1)
 (sum-column [[2 3]] 4294967296 1)
 (sum-column [[2 3]] 0 4294967297)
 (sum-column {0 {:x 3}} 0 :x)
 (with-redefs [get-in (fn [_ _] 2)] (sum-column nil 0 1))
 (loop [i 0 n 0] (if (= i 5000) n (recur (inc i) (+ n (get-in [0] [0])))))
 (loop [i 0 n 0] (if (= i 5000) n (recur (inc i) (+ n (get-in [[0]] [0 0])))))]
"#;
        let forms = ev.eval_source(src).unwrap();
        let expected = ev
            .eval_source("[15000 15000 15000 15000 10000 0 0]")
            .unwrap();
        assert_eq!(forms.last(), expected.last());
    }

    #[test]
    fn vm_scalar_double_math_globals_and_nth2_271() {
        let mut ev = boot();
        // Exercise every K::Double / FpCalc / Math1 / Math2 / Global / Nth2 path
        // in the VM ScalarLoop tier (loop >= 5000 iterations so ScalarLoop compiles & runs).
        let src = r#"
(def G_A 0.5)
(def G_NON [1 2])
(defn fp-ops [xs mat]
  (loop [i 0 acc 0.0]
    (if (< i 5000)
      (let [x (nth xs (bit-and i 3))
            y (nth (nth mat (bit-and i 1)) (bit-and i 1))
            a (+ (- (* x 2.0) 1.0) (+ G_A G_A))
            b (/ (inc (dec (- a))) 2.0)
            c (/ 4.0)
            m1 (max b 0.25)
            m2 (min m1 5.0)
            w (+ (Math/sqrt (Math/abs m2))
                 (abs (- i 10))
                 (Math/exp 0.0)
                 (Math/log 1.0)
                 (Math/pow 2.0 3.0))
            d (+ (double i) (double 1.5))
            l1 (long d)
            l2 (int d)
            l3 (long Double/NaN)
            l4 (int Double/NaN)
            t1 (and (pos? 1.5) (neg? -1.5) (zero? 0.0)
                    (<= 1.0 1) (>= 2 1.5) (> 2.5 2) (== 2 2.0)
                    (= -0.0 0.0) (not= Double/NaN Double/NaN) (not= 1 1.0))]
        (recur (inc i) (if t1 (+ acc y c w l1 l2 l3 l4) acc)))
      acc)))
(defn fp-mut [t xs]
  (loop [i 0 acc 0.0]
    (if (< i 5000)
      (let [v (+ (Math/sqrt (nth xs (bit-and i 1)))
                 (double (nth xs (bit-and i 1)))
                 (/ (nth xs (bit-and i 1)) 2.0)
                 (Math/pow (nth xs (bit-and i 1)) 1.0))]
        (assoc! t (bit-and i 1) v)
        (recur (inc i) (+ acc v)))
      acc)))
(defn fp-deopts [flag xs mat]
  [(loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (inc true) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0.0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (bit-not 1.5) (catch Exception _ 1.0)) (+ r 0.0)))
       r))
   (loop [i 0 r 0.0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (quot 5.0 2.0) (catch Exception _ 1.0)) (+ r 0.0)))
       r))
   (loop [i 0 r 0.0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (+ 1.0 true) (catch Exception _ 1.0)) (+ r 0.0)))
       r))
   (loop [i 0 r 0.0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (+ 0.0 (/ 1 2)) (+ r 0.0)))
       r))
   (loop [i 0 r 0.0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (/ 1.0 true) (catch Exception _ 1.0)) (+ r 0.0)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (zero? true) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (< 1.0 true) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (abs true) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (double true) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (long 1e30) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (int 1e20) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (count G_NON) (inc r)))
       r))
   (loop [i 0 r 0]
     (if (< i 5000)
       (recur (inc i) (if (and (= i 4999) flag) (try (nth (nth mat 0) 99) (catch Exception _ 1)) (inc r)))
       r))
   (loop [i 0 r 0.0]
     (if (< i 5000)
       (recur (inc i) (+ r (if (= i 0) (Math/random) 0.0) (Double/parseDouble "0.0") (nth (vector 0.0) 0) (nth (nth (vector [0.0]) 0) 0)))
       r))])
(let [r1 (fp-ops [1.0 2.0 3.0 4.0] [[1.0 2.0] [3.0 4.0]])
      t (transient [0.0 0.0])
      r2 (fp-mut t [1.0 4.0])
      _ (persistent! t)
      r3 (fp-deopts true [1.0 2.0] [[1.0 2.0]])]
  [(> r1 0.0) (> r2 0.0) (count r3)])
"#;
        let out = ev.eval_source(src).expect("eval");
        assert_eq!(
            out.last(),
            Some(&clj_value::Value::Vector(clj_value::Vector::from_vec(
                vec![
                    clj_value::Value::Bool(true),
                    clj_value::Value::Bool(true),
                    clj_value::Value::Int(15),
                ]
            )))
        );

        // Direct unit checks on helper edge cases (Ins::retarget for FpStep, expr_str, math1/2 miss).
        for mut ins in [
            Ins::Do(Step::Fp(FpStep::Div(1, 0, 0))),
            Ins::Do(Step::Fp(FpStep::Math1(MathOp1::Sqrt, 1, 0))),
            Ins::Do(Step::Fp(FpStep::Math2(MathOp2(0), 1, 0, 0))),
            Ins::Do(Step::Fp(FpStep::Cast(Cast::Double, 1, 0))),
        ] {
            assert!(ins.retarget(1, 2));
            assert!(!ins.retarget(9, 2));
        }
        assert!(expr_str(&Expr::Literal(clj_value::Value::Int(1))).is_none());
        assert!(math1_op("nope").is_none());
        assert!(math2_op("nope").is_none());
        assert!(Sv::bool(true).f64_of().is_none());
        assert!(test1_sv(IntTest1::Zero, Sv::bool(true)).is_none());
        assert_eq!(
            test2_sv(IntTest2::Lt, Sv::double(1.0), Sv::int(2)),
            Some(true)
        );
        assert!(op1_sv(IntOp1::BitNot, Sv::double(1.0)).is_none());
        assert!(op1_sv(IntOp1::Inc, Sv::bool(true)).is_none());
        assert!(op2_sv(IntOp2::Quot, Sv::double(5.0), Sv::double(2.0)).is_none());
        assert!(math1_sv(MathOp1::Abs, Sv::bool(true)).is_none());
    }

    #[test]
    fn vm_scalar_primed_order_unchecked_and_urem_271() {
        let mut ev = boot();
        let compile_fn = |ev: &mut crate::Evaluator, src: &str| {
            let front = front_end(ev, src, "p.clj").expect("front");
            let callees = HashMap::new();
            let body = front.units.iter().find_map(|u| match &u.expr {
                Expr::Def(d) if d.init.is_some() => match d.init.as_deref().unwrap() {
                    Expr::Fn(fun) => match &fun.arities[0].body[0] {
                        Expr::Loop { body, .. } => Some(body.clone()),
                        _ => None,
                    },
                    _ => None,
                },
                _ => None,
            });
            compile_aot_loop(&body.expect("loop"), &[2, 3], 4, &callees, |v| {
                v.sym.name() == "tbl"
            })
        };
        let glb = compile_fn(
            &mut ev,
            "(def tbl [10 20 30]) (def blocked [1 2]) (defn f [t n] (loop [i 0 a 0] (if (< i (count tbl)) (do (if :else nil (assoc! t 0 0)) (if nil (assoc! t 0 0) nil) (let [x (if :else (if nil 0 1) 2)] (if (or false :else) (recur (inc i) (+ a x (nth tbl i) (nth tbl 0) (if (= i 99) (nth blocked 0) 0))) a))) (if nil 0 (if :else a 1))))) 1",
        )
        .expect("glb");
        assert_eq!(glb.global_colls.len(), 1);
        assert_eq!(glb.global_colls[0].sym.name(), "tbl");
        let pre = compile_fn(
            &mut ev,
            "1 (def x 1) (defn g [a] a) (defn f [t n] (loop [i 0 a 0] (if (< i n) (do (assoc! t i (+' a i)) (recur (inc i) a)) a)))",
        )
        .expect("pre");
        assert!(pre.primed);
        assert!(!pre.primed_after_effect);

        let post = compile_fn(
            &mut ev,
            "(defn f [t n] (loop [i 0 a 0] (if (< i n) (do (assoc! t i a) (recur (inc i) (+' a 1))) a))) 1",
        )
        .expect("post");
        assert!(post.primed);
        assert!(post.primed_after_effect);

        let nested = compile_fn(
            &mut ev,
            "(defn f [t n] (loop [i 0 a 0] (if (< i n) (let [b (loop [k 0 s a] (if (< k 2) (do (assoc! t 0 s) (recur (inc k) (+' s 1))) s))] (recur (inc i) b)) a))) 1",
        )
        .expect("nested");
        assert!(nested.primed);
        assert!(nested.primed_after_effect);

        let arg_eff = compile_fn(
            &mut ev,
            "(defn f [t n] (loop [i 0 a 0] (if (< i n) (recur (inc i) (+' (do (assoc! t 0 a) a) 1)) a))) 1",
        )
        .expect("arg_eff");
        assert!(arg_eff.primed);
        assert!(arg_eff.primed_after_effect);

        // An `nth` read is flagged only when some effect of the iteration
        // can run before it, including an earlier iteration of an inner loop.
        let read_first = compile_fn(
            &mut ev,
            "(defn f [t xs n] (loop [i 0] (if (< i n) (do (assoc! t i (nth xs i)) (recur (inc i))) i))) 1",
        )
        .expect("read_first");
        assert!(!read_first.index_after_effect);
        let read_after = compile_fn(
            &mut ev,
            "(defn f [t xs n] (loop [i 0] (if (< i n) (do (conj! t i) (recur (if (nth xs i) 1 2))) i))) 1",
        )
        .expect("read_after");
        assert!(read_after.index_after_effect);
        let read_inner = compile_fn(
            &mut ev,
            "(defn f [t xs n] (loop [i 0] (if (< i n) (let [b (loop [k 0] (if (< k 2) (do (nth xs k) (conj! t k) (recur (inc k))) k))] (recur (inc i))) i))) 1",
        )
        .expect("read_inner");
        assert!(read_inner.index_after_effect);
        let get_in_after = compile_fn(
            &mut ev,
            "(defn f [t rows n] (loop [i 0] (if (< i n) (do (conj! t i) (recur (if (get-in rows [i 0]) 1 2))) i))) 1",
        )
        .expect("get_in_after");
        assert!(get_in_after.index_after_effect);

        // Unchecked ops on Sv (int & double) and Long/remainderUnsigned in VM scalar loop.
        assert_eq!(op1_sv(IntOp1::UInc, Sv::double(1.5)), Some(Sv::double(2.5)));
        assert_eq!(op1_sv(IntOp1::UDec, Sv::double(1.5)), Some(Sv::double(0.5)));
        assert_eq!(
            op1_sv(IntOp1::UNegate, Sv::double(1.5)),
            Some(Sv::double(-1.5))
        );
        assert_eq!(
            op2_sv(IntOp2::UAdd, Sv::double(1.5), Sv::int(2)),
            Some(Sv::double(3.5))
        );
        assert_eq!(
            op2_sv(IntOp2::USub, Sv::double(5.5), Sv::double(2.0)),
            Some(Sv::double(3.5))
        );
        assert_eq!(
            op2_sv(IntOp2::UMul, Sv::double(2.5), Sv::int(2)),
            Some(Sv::double(5.0))
        );
        let out = ev
            .eval_source(
                "(defn urem-loop [n]
                   (loop [i 0 s 12345 acc 0]
                     (if (< i n)
                       (let [ns (unchecked-add (unchecked-multiply s 6364136223846793005) 1442695040888963407)
                             r (Long/remainderUnsigned ns 7)]
                         (recur (unchecked-inc i) ns (unchecked-subtract (unchecked-add acc r) (unchecked-dec (unchecked-negate 1)))))
                       acc)))
                 (int? (urem-loop 5000))",
            )
            .expect("eval");
        assert_eq!(out.last(), Some(&clj_value::Value::Bool(true)));
    }
}
