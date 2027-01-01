// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Native lowering of analyzed programs (issue #259 S1).
//!
//! Input: the build front end's top-level units ([`clj_eval::aot_front`]),
//! i.e. the interpreter's own analyzed [`Expr`] trees. Output: one
//! LLVM function per top-level unit and per fn arity, a constant
//! initializer, and a `main` that hands them to the `clj-rt` native
//! runtime (`rt_n_*`).
//!
//! Value ABI: every value lives by value in a 32-byte slot
//! (`[4 x i64]`), zero-initialized (= nil) at function entry and
//! dropped at both exits. Helpers borrow inputs and replace outputs.
//! A failing helper returns 1; generated code branches to the
//! function's fail block, which drops every slot and returns 1.
//!
//! Locals follow the analyzer's absolute slot numbering: `Local(i)`
//! indexes the frame chain, so a fn created at frame length `base`
//! captures exactly the `Local(i < base)` its arities mention.

use std::collections::{BTreeSet, HashMap, HashSet};

use clj_eval::aot_front::{FrontEnd, TopUnit, for_each_child, names_lib, pattern_children};
use clj_eval::expr::{Arity, CaseTest, Expr, FunExpr, NsClause, Pattern};
use clj_eval::native_abi;
use clj_value::{Map, Symbol, Value, Vector};
use inkwell::AddressSpace;
use inkwell::AtomicOrdering;
use inkwell::IntPredicate;
use inkwell::basic_block::BasicBlock;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::{Linkage, Module};
use inkwell::types::{
    ArrayType, BasicMetadataTypeEnum, BasicType, BasicTypeEnum, FunctionType, IntType, PointerType,
};
use inkwell::values::{BasicMetadataValueEnum, BasicValue, FunctionValue, IntValue, PointerValue};

#[path = "scalar.rs"]
mod scalar;

#[path = "comprehension.rs"]
mod comprehension;

#[path = "fold.rs"]
mod fold;

/// "No index" for optional table indices (matches `clj-rt`).
const NONE: u64 = u64::MAX;

/// `Value` tags the inline paths test (pinned by `value_layout_abi`).
const TAG_INT: u64 = 2;
const TAG_CHAR: u64 = 9;
const TAG_VECTOR: u64 = 13;
const TAG_LIST: u64 = 12;

/// Why a program cannot (yet) be lowered natively.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported(pub String);

/// A constant-pool entry.
#[derive(Clone, Debug, PartialEq)]
enum Const {
    // (`nil`, booleans, ints, doubles, and chars are written inline,
    // never pooled.)
    Str(String),
    Keyword(Option<String>, String),
    Symbol(Option<String>, String),
    Regex(String),
    StaticField(String, String),
    Class(String),
    Read(String),
    /// A symbol whose metadata maps keywords to simple values (`defn-`'s
    /// `^{:private true}` names), built without the reader (#271). Its
    /// metadata is self-contained: the init cannot read other pool
    /// constants before the pool freezes.
    MetaSymbol {
        ns: Option<String>,
        name: String,
        meta: Vec<(MetaVal, MetaVal)>,
    },
    /// A metadata-free collection of simple forms (quoted data, catch
    /// class lists, `:arglists`), built in place by the reader's own
    /// constructors (#271); `rt_n_coll`'s kind code.
    Coll(u64, Vec<ConstForm>),
    /// An empty collection literal without metadata (`[]`, `{}`, `#{}`):
    /// one value per form, as under `run` — built once by its literal
    /// shim, `site` keeping each form's value its own.
    EmptyColl {
        helper: &'static str,
        site: usize,
    },
}

/// A [`Const::MetaSymbol`] metadata key or value, built in place: a
/// scalar written inline, or a keyword, symbol, or string made by name.
#[derive(Clone, Debug, PartialEq)]
enum MetaVal {
    Inline(Value),
    Keyword(Option<String>, String),
    Symbol(Option<String>, String),
    Str(String),
}

/// One item of a [`Const::Coll`], built in place.
#[derive(Clone, Debug, PartialEq)]
enum ConstForm {
    Simple(MetaVal),
    MetaSym(Option<String>, String, Vec<(MetaVal, MetaVal)>),
    Coll(u64, Vec<ConstForm>),
}

/// How many forms a [`Const::Coll`] may hold (larger ones read back:
/// their text is the compact encoding).
const COLL_FORMS_MAX: usize = 256;

/// The [`MetaVal`] for `v` (`None`: not a simple metadata value).
fn meta_val(v: &Value) -> Option<MetaVal> {
    Some(match v {
        Value::Nil | Value::Bool(_) | Value::Int(_) | Value::Double(_) | Value::Char(_) => {
            MetaVal::Inline(v.clone())
        }
        Value::Keyword(k) => {
            MetaVal::Keyword(k.namespace().map(str::to_owned), k.name().to_owned())
        }
        Value::Symbol(s) if s.meta().is_none() => {
            MetaVal::Symbol(s.namespace().map(str::to_owned), s.name().to_owned())
        }
        Value::Str(s) => MetaVal::Str(s.to_string()),
        _ => return None,
    })
}

/// One compiled arity: `(fixed, variadic, code)`.
type ArityCode<'ctx> = (usize, bool, FunctionValue<'ctx>);

/// One compiled fn: display plus its arities.
struct FnInfo<'ctx> {
    display: String,
    arities: Vec<(usize, bool, FunctionValue<'ctx>)>,
}

/// How a local slot index is reached inside the current function.
#[derive(Clone, Copy)]
enum LocalRef<'ctx> {
    /// A slot of this function.
    Slot(PointerValue<'ctx>),
    /// A `letfn` cell held in a slot of this function.
    Cell(PointerValue<'ctx>),
    /// Captured value `i` of this closure.
    Captured(usize),
    /// Captured `letfn` cell `i` of this closure.
    CapturedCell(usize),
}

/// A `recur` target: its loop header, `let_slots` depth, and the
/// patterns rebound from the recur values (each pattern's slots in
/// binding order).
struct RecurTarget<'ctx> {
    header: BasicBlock<'ctx>,
    let_depth: usize,
    patterns: Vec<(Pattern, Vec<PointerValue<'ctx>>)>,
}

/// How a lowered boolean/comparison operation delivers its `i1` result.
enum BoolSink<'ctx> {
    Slot {
        dest: PointerValue<'ctx>,
        done: BasicBlock<'ctx>,
    },
    Jump {
        join: BasicBlock<'ctx>,
        phi: inkwell::values::PhiValue<'ctx>,
    },
}

type SlotArray<'ctx> = (PointerValue<'ctx>, Vec<PointerValue<'ctx>>);

/// Per-function lowering state.
struct FnCtx<'ctx> {
    func: FunctionValue<'ctx>,
    entry: BasicBlock<'ctx>,
    fail: BasicBlock<'ctx>,
    slots: Vec<PointerValue<'ctx>>,
    free_slots: Vec<PointerValue<'ctx>>,
    free_arrays: HashMap<usize, Vec<SlotArray<'ctx>>>,
    let_slots: Vec<PointerValue<'ctx>>,
    env: Vec<Option<LocalRef<'ctx>>>,
    recur: Vec<RecurTarget<'ctx>>,
    captured: PointerValue<'ctx>,
    /// `Expr::Local` occurrences `(node address, local)` in the `recur`
    /// args being lowered that are their local's last use, so may move.
    /// Such a local is never borrowed or aliased at an earlier
    /// occurrence (the move would invalidate the reference).
    moves: Vec<(usize, usize)>,
    /// Current inline nesting depth in this function (caps nested inlining).
    inline_depth: usize,
    /// Total inlined calls in this function (caps code-size growth).
    inlined_count: usize,
    /// Lowest env index eligible for mid-block dead-local drops in the
    /// active tail scope (`captures_end` for non-recurring arities, else
    /// the innermost non-tail `let` depth).
    tail_min: usize,
    /// Whether the expression currently being lowered is in tail position
    /// of the scope starting at `tail_min`.
    in_tail: bool,
    /// Un-taken symbol parameters (`env_idx -> args_idx`) that point into
    /// the caller's argument array and may be dropped early only when the
    /// caller passed ownership (`param_take_flag`).
    borrowed_params: HashMap<usize, usize>,
    /// Env indices of `let`-bound locals known to hold POD values (skip
    /// mid-block early drop checks).
    pod_locals: HashSet<usize>,
}

const INLINE_MAX_DEPTH: usize = 3;
const INLINE_MAX_PER_FN: usize = 24;
const INLINE_GEN_MAX_NODES: usize = 32;
const INLINE_DESTR_MAX_NODES: usize = 80;

enum InlineDest<'a, 'ctx> {
    Single(PointerValue<'ctx>),
    Destructure(&'a [PointerValue<'ctx>]),
}

/// The program-level lowering session.
pub struct Lowerer<'ctx> {
    ctx: &'ctx Context,
    module: Module<'ctx>,
    builder: Builder<'ctx>,
    ptr: PointerType<'ctx>,
    i8t: IntType<'ctx>,
    i32t: IntType<'ctx>,
    i64t: IntType<'ctx>,
    slot_ty: ArrayType<'ctx>,
    code_ty: FunctionType<'ctx>,
    consts: Vec<Const>,
    const_index: HashMap<String, usize>,
    vars: Vec<(String, String)>,
    var_index: HashMap<(String, String), usize>,
    fns: Vec<FnInfo<'ctx>>,
    strings: HashMap<String, PointerValue<'ctx>>,
    fn_seq: usize,
    /// Inline the analyzer's `FastArith` int ops (off when the program
    /// can rebind vars, so core arithmetic always means the native).
    inline_arith: bool,
    /// Whether `def`s keep their whole name metadata: always under the
    /// full boot; in a Lite program only when it references a reader of
    /// var metadata ([`program_reads_var_meta`]) — otherwise the
    /// runtime keeps no `def` metadata it could see (#271).
    var_meta: bool,
    /// Boot the compiled binary via `rt_n_main_lite` / `rt_n_ns_lite` (no
    /// embedded stdlib `core_lazy` evaluation) when the program uses only
    /// Lite-safe core/string natives and user-defined vars.
    lite: bool,
    /// Emit and link LLVM bitcode runtime helpers (`clj-bc`) instead
    /// of going straight to out-of-line `rt_n_*` shims.
    use_bitcode: bool,
    /// Global slot initialized on entry to `cljtop_0` holding `&FastVars`
    /// (`None` when `use_bitcode` is false).
    fast_vars: Option<PointerValue<'ctx>>,
    /// Top-level `defn`s reserved before lowering (by `FunExpr`
    /// address): fn index and pre-declared arity functions.
    reserved: HashMap<usize, (usize, Vec<FunctionValue<'ctx>>)>,
    /// Direct-call targets by var: fn index and `(fixed, variadic,
    /// code)` arities.
    direct: HashMap<(String, String), (usize, Vec<ArityCode<'ctx>>)>,
    /// Single-def top-level fn arities eligible for scalar-loop callee inlining.
    callees: HashMap<(String, String), std::sync::Arc<[Arity]>>,
    /// The front end's eta templates ([`FrontEnd::eta`](clj_eval::aot_front::FrontEnd)).
    eta: HashMap<(String, usize), clj_eval::expr::DirectCall>,
    /// The integer tables earlier `def`s folded at build time (#271 Slice
    /// 6g), by var.
    folded: fold::Known,
    /// Global holding the frozen constant table's base
    /// (`rt_n_consts_base`), stored on entry to `cljtop_0`: call
    /// operands borrow pooled constants in place (#271).
    consts_base: PointerValue<'ctx>,
    /// A Lite program's stable vars ([`stable_vars`]) and their root
    /// caches: call operands borrow the cached root, other reads clone
    /// it, never going through the var (#271).
    stable: HashMap<(String, String), StableRoot<'ctx>>,
    /// Top-level units [`dead_defs`] drops (a Lite program's unread,
    /// pure `def`s).
    dead: HashSet<usize>,
    /// Top-level functions whose only observable binding is the compiled
    /// root cache. Their definitions need no second copy in the registry.
    cached_fns: HashSet<usize>,
    /// The index of the unit being lowered: code in a unit after a
    /// stable var's `def` runs only once that `def` has run, so it reads
    /// the cache without checking it is set.
    unit: usize,
}

/// A stable var's root cache: the unit of its one `def`, a module
/// global the `def` fills with the root right after it runs, and that
/// global's set flag (#271).
#[derive(Clone, Copy)]
struct StableRoot<'ctx> {
    unit: usize,
    root: PointerValue<'ctx>,
    set: PointerValue<'ctx>,
    kind: StableKind,
}

#[derive(Clone, Copy)]
enum StableKind {
    Unknown,
    Scalar(clj_eval::aot_scalar::Sv),
    Lookup,
}

impl<'ctx> Lowerer<'ctx> {
    /// A fresh session selecting bitcode helpers (`true`) vs out-of-line
    /// `rt_n_*` fallback (`false`).
    #[must_use]
    pub fn with_bitcode(ctx: &'ctx Context, use_bitcode: bool) -> Self {
        let ptr = ctx.ptr_type(AddressSpace::default());
        let i64t = ctx.i64_type();
        let i32t = ctx.i32_type();
        let code_ty = i32t.fn_type(&[ptr.into(), ptr.into(), i64t.into(), ptr.into()], false);
        let module = ctx.create_module("clj_native");
        let fast_vars = use_bitcode.then(|| {
            let g = module.add_global(ptr, None, "clj_fast_vars");
            g.set_initializer(&ptr.const_null());
            g.set_linkage(Linkage::Internal);
            g.as_pointer_value()
        });
        let consts_base = module.add_global(ptr, None, "clj_consts");
        consts_base.set_initializer(&ptr.const_null());
        consts_base.set_linkage(Linkage::Internal);
        Self {
            ctx,
            module,
            builder: ctx.create_builder(),
            ptr,
            i8t: ctx.i8_type(),
            i32t,
            i64t,
            slot_ty: i64t.array_type(4),
            code_ty,
            consts: Vec::new(),
            const_index: HashMap::new(),
            vars: Vec::new(),
            var_index: HashMap::new(),
            fns: Vec::new(),
            strings: HashMap::new(),
            fn_seq: 0,
            inline_arith: true,
            var_meta: true,
            lite: false,
            use_bitcode,
            fast_vars,
            reserved: HashMap::new(),
            direct: HashMap::new(),
            callees: HashMap::new(),
            eta: HashMap::new(),
            folded: HashMap::new(),
            consts_base: consts_base.as_pointer_value(),
            stable: HashMap::new(),
            dead: HashSet::new(),
            cached_fns: HashSet::new(),
            unit: 0,
        }
    }

    /// Lower a whole program to a verified module.
    pub fn lower_program(
        mut self,
        front: &FrontEnd,
        path: &str,
    ) -> Result<Module<'ctx>, Unsupported> {
        self.lite = can_lite_program(front);
        // A full boot loads the spliced libraries through the program's
        // own `require` (#271): their compiled units drop.
        let units = if self.lite {
            &front.units[..]
        } else {
            &front.units[front.lib_units..]
        };
        self.inline_arith = !units.iter().any(|u| mentions_rebinding(&u.expr));
        self.eta = front.eta.clone();
        self.var_meta = !self.lite || program_reads_var_meta(units);
        let stable = self.lite.then(|| stable_vars(units));
        if let Some(candidates) = &stable {
            self.dead = dead_defs(units, candidates, self.var_meta);
        }
        self.reserve_defns(units);
        if let Some(candidates) = stable {
            self.reserve_stable(candidates);
            if !self.var_meta {
                self.cached_fns = cache_only_fns(units, &self.stable);
            }
        }
        let mut tops = Vec::with_capacity(units.len());
        for (ui, unit) in units.iter().enumerate() {
            if self.drops(&unit.expr) || self.dead.contains(&ui) {
                continue;
            }
            self.unit = ui;
            let i = tops.len();
            tops.push(self.lower_thunk(&format!("cljtop_{i}"), &unit.expr, i == 0)?);
        }
        let init = self.lower_const_init();
        self.lower_main(path, init, &tops);
        self.lower_frame_registry_wraps();
        crate::lower::verify_module(&self.module).map_err(Unsupported)?;
        Ok(self.module)
    }

    /// A root cache for each of the program's stable vars
    /// ([`stable_vars`]): an internal global holding `nil` until the var's
    /// `def` copies the root in, and its set flag. Globals are numbered in
    /// var order so the module text is reproducible.
    fn reserve_stable(&mut self, vars: HashMap<(String, String), (usize, StableKind)>) {
        let mut found: Vec<_> = vars
            .into_iter()
            .filter(|(_, (unit, _))| !self.dead.contains(unit))
            .collect();
        found.sort_by(|(a, _), (b, _)| a.cmp(b));
        for (i, (key, (unit, kind))) in found.into_iter().enumerate() {
            let root = self
                .module
                .add_global(self.slot_ty, None, &format!("clj_root{i}"));
            root.set_initializer(&self.slot_ty.const_zero());
            root.set_linkage(Linkage::Internal);
            root.set_alignment(8);
            let set = self
                .module
                .add_global(self.i8t, None, &format!("clj_root_set{i}"));
            set.set_initializer(&self.i8t.const_zero());
            set.set_linkage(Linkage::Internal);
            self.stable.insert(
                key,
                StableRoot {
                    unit,
                    root: root.as_pointer_value(),
                    set: set.as_pointer_value(),
                    kind,
                },
            );
        }
    }

    /// Reserve every top-level `(def name (fn …))` whose var is defined
    /// exactly once: calls through such a var may go direct.
    fn reserve_defns(&mut self, units: &[TopUnit]) {
        let key = |sym: &Symbol| {
            (
                sym.namespace().unwrap_or("user").to_owned(),
                sym.name().to_owned(),
            )
        };
        let mut counts: HashMap<(String, String), usize> = HashMap::new();
        for u in units {
            if let Some(sym) = defined_sym(&u.expr) {
                *counts.entry(key(sym)).or_default() += 1;
            }
            if let Expr::Declare { syms, .. } = &u.expr {
                for sym in syms {
                    *counts.entry(key(sym)).or_default() += 0;
                }
            }
        }
        for (ui, u) in units.iter().enumerate() {
            if self.dead.contains(&ui) {
                continue;
            }
            let Some((sym, fun)) = def_fn(&u.expr) else {
                continue;
            };
            if counts.get(&key(sym)) != Some(&1) {
                continue;
            }
            let k = self.fns.len();
            self.fns.push(FnInfo {
                display: fun.display.clone(),
                arities: Vec::new(),
            });
            let mut funcs = Vec::new();
            let mut arities = Vec::new();
            for (i, arity) in fun.arities.iter().enumerate() {
                self.fn_seq += 1;
                let name = format!("cljfn_{}_{i}_{}", self.fn_seq, sanitize(&fun.display));
                let func = self
                    .module
                    .add_function(&name, self.code_ty, Some(Linkage::Private));
                funcs.push(func);
                arities.push((arity.fixed.len(), arity.rest.is_some(), func));
            }
            self.reserved
                .insert(std::ptr::from_ref(fun) as usize, (k, funcs));
            self.direct.insert(key(sym), (k, arities));
            if self.inline_arith {
                self.callees
                    .insert(key(sym), std::sync::Arc::clone(&fun.arities));
            }
        }
    }

    // ---- helpers: declarations, constants, strings ---------------------

    fn helper(
        &self,
        name: &str,
        ret: Option<BasicTypeEnum<'ctx>>,
        params: &[BasicMetadataTypeEnum<'ctx>],
    ) -> FunctionValue<'ctx> {
        if let Some(f) = self.module.get_function(name) {
            return f;
        }
        let ty = match ret {
            Some(r) => r.fn_type(params, false),
            None => self.ctx.void_type().fn_type(params, false),
        };
        let f = self.module.add_function(name, ty, Some(Linkage::External));
        self.annotate_runtime_decl(f, name);
        f
    }

    /// What a runtime ABI declaration may promise LLVM (#271 Slice 6f).
    /// The program links against the runtime archive without cross-module
    /// optimization, so a bare declaration makes every slot whose address
    /// reaches any runtime call escape: LLVM must assume each later call
    /// rewrites it, and keeps every tag reload and drop check. From the
    /// fn's Rust signature in `clj-rt/src/nabi.rs` ([`runtime_abi`]):
    /// `nounwind` (an `extern "C"` fn aborts on a panic instead of
    /// unwinding), `captures(none)` on reference params (safe Rust cannot
    /// keep a non-`'static` reference past the call; the ABI's only
    /// `unsafe` builds slices that live as long as the borrow), and
    /// `readonly` on shared ones (a `Value` keeps every interior-mutable
    /// part behind an `Arc`, so a `&Value` never writes its slot). Raw and
    /// fn pointer params (`Code`, which the runtime keeps) get nothing. The
    /// `f64` math fns are pure: `memory(none) willreturn nounwind`.
    fn annotate_runtime_decl(&self, f: FunctionValue<'ctx>, name: &str) {
        let attr = |kind: &str| {
            self.ctx.create_enum_attribute(
                inkwell::attributes::Attribute::get_named_enum_kind_id(kind),
                0,
            )
        };
        let fun = inkwell::attributes::AttributeLoc::Function;
        if name.starts_with("rt_n_math_") {
            for kind in ["nounwind", "willreturn", "memory"] {
                f.add_attribute(fun, attr(kind));
            }
            return;
        }
        let Some(params) = runtime_abi().get(name) else {
            return;
        };
        f.add_attribute(fun, attr("nounwind"));
        let declared = f.get_type().get_param_types();
        for (i, (p, ty)) in params.iter().zip(declared).enumerate() {
            let loc = inkwell::attributes::AttributeLoc::Param(i as u32);
            if *p != AbiParam::Plain && ty.is_pointer_type() {
                f.add_attribute(loc, attr("captures"));
            }
            if *p == AbiParam::Shared && ty.is_pointer_type() {
                f.add_attribute(loc, attr("readonly"));
            }
        }
    }

    fn call_raw(
        &self,
        name: &str,
        ret: Option<BasicTypeEnum<'ctx>>,
        args: &[BasicMetadataValueEnum<'ctx>],
    ) -> inkwell::values::CallSiteValue<'ctx> {
        let params: Vec<BasicMetadataTypeEnum> = args
            .iter()
            .map(|a| match a {
                BasicMetadataValueEnum::IntValue(v) => v.get_type().into(),
                BasicMetadataValueEnum::FloatValue(v) => v.get_type().into(),
                _ => self.ptr.into(),
            })
            .collect();
        let f = self.helper(name, ret, &params);
        self.builder.build_call(f, args, "").expect("call")
    }

    fn call_f64(
        &self,
        name: &str,
        args: &[BasicMetadataValueEnum<'ctx>],
    ) -> inkwell::values::FloatValue<'ctx> {
        self.call_raw(name, Some(self.ctx.f64_type().into()), args)
            .try_as_basic_value()
            .expect_basic("f64")
            .into_float_value()
    }

    fn call(
        &self,
        name: &str,
        ret: Option<IntType<'ctx>>,
        args: &[BasicMetadataValueEnum<'ctx>],
    ) -> Option<IntValue<'ctx>> {
        let site = self.call_raw(name, ret.map(Into::into), args);
        ret.map(|_| {
            site.try_as_basic_value()
                .expect_basic("status")
                .into_int_value()
        })
    }

    fn call_ptr(&self, name: &str, args: &[BasicMetadataValueEnum<'ctx>]) -> PointerValue<'ctx> {
        let site = self.call_raw(name, Some(self.ptr.into()), args);
        site.try_as_basic_value()
            .expect_basic("ptr")
            .into_pointer_value()
    }

    fn u64c(&self, n: u64) -> BasicMetadataValueEnum<'ctx> {
        self.i64t.const_int(n, false).into()
    }

    /// A private constant global holding `value`.
    fn const_global(&mut self, value: &dyn BasicValue<'ctx>, prefix: &str) -> PointerValue<'ctx> {
        self.fn_seq += 1;
        let v = value.as_basic_value_enum();
        let g = self
            .module
            .add_global(v.get_type(), None, &format!("{prefix}{}", self.fn_seq));
        g.set_initializer(&v);
        g.set_constant(true);
        g.set_linkage(Linkage::Private);
        g.as_pointer_value()
    }

    /// The `{ptr, len}` header type of a `clj_rt::nabi::CSlice`.
    fn slice_ty(&self) -> inkwell::types::StructType<'ctx> {
        self.ctx
            .struct_type(&[self.ptr.into(), self.i64t.into()], false)
    }

    /// A constant `CSlice` header over `len` items at `base`.
    fn const_slice(&mut self, base: PointerValue<'ctx>, len: u64) -> PointerValue<'ctx> {
        let header = self
            .slice_ty()
            .const_named_struct(&[base.into(), self.i64t.const_int(len, false).into()]);
        self.const_global(&header, "cljh")
    }

    /// A `CSlice` header over `n` slots at `base` (a slot array of
    /// `f`), built once in the entry block.
    fn slots_ref(
        &mut self,
        f: &FnCtx<'ctx>,
        base: PointerValue<'ctx>,
        n: usize,
    ) -> PointerValue<'ctx> {
        if n == 0 {
            return self.const_slice(self.ptr.const_null(), 0);
        }
        let here = self.builder.get_insert_block().expect("positioned");
        self.builder.position_at_end(f.entry);
        let ty = self.slice_ty();
        let h = self.builder.build_alloca(ty, "sl").expect("alloca");
        let p0 = self.builder.build_struct_gep(ty, h, 0, "sp").expect("gep");
        self.builder.build_store(p0, base).expect("store");
        let p1 = self.builder.build_struct_gep(ty, h, 1, "sn").expect("gep");
        self.builder
            .build_store(p1, self.i64t.const_int(n as u64, false))
            .expect("store");
        self.builder.position_at_end(here);
        h
    }

    /// A constant `CSlice<u8>` header over `text` (cached).
    fn str_ptr(&mut self, text: &str) -> PointerValue<'ctx> {
        if let Some(p) = self.strings.get(text) {
            return *p;
        }
        let bytes = self.str_bytes(text);
        let p = self.const_slice(bytes, text.len() as u64);
        self.strings.insert(text.to_owned(), p);
        p
    }

    /// A private constant global holding `text`'s bytes (callers
    /// dedupe: [`str_lit`](Self::str_lit) caches its headers).
    fn str_bytes(&mut self, text: &str) -> PointerValue<'ctx> {
        let value = self.ctx.const_string(text.as_bytes(), false);
        self.const_global(&value, "cljs")
    }

    fn constant(&mut self, c: Const) -> u64 {
        let key = format!("{c:?}");
        if let Some(k) = self.const_index.get(&key) {
            return *k as u64;
        }
        let k = self.consts.len();
        self.consts.push(c);
        self.const_index.insert(key, k);
        k as u64
    }

    /// A value as a constant-pool entry (scalars directly, everything
    /// else through the printed-and-read fallback, checked to round
    /// trip at build time).
    fn value_const(&mut self, v: &Value) -> Result<u64, Unsupported> {
        let c = match scalar_const(v)
            .or_else(|| meta_symbol_const(v))
            .or_else(|| coll_const(v))
        {
            Some(c) => c,
            None => Const::Read(readable_text(v)?),
        };
        Ok(self.constant(c))
    }

    fn var(&mut self, ns: &str, name: &str) -> u64 {
        let key = (ns.to_owned(), name.to_owned());
        if let Some(k) = self.var_index.get(&key) {
            return *k as u64;
        }
        let k = self.vars.len();
        self.vars.push(key.clone());
        self.var_index.insert(key, k);
        k as u64
    }

    fn var_of(&mut self, var: &clj_value::Var) -> u64 {
        let ns = var.sym.namespace().unwrap_or("user").to_owned();
        let name = var.sym.name().to_owned();
        self.var(&ns, &name)
    }

    // ---- function scaffolding ------------------------------------------

    fn begin_fn(&mut self, name: &str, env: Vec<Option<LocalRef<'ctx>>>) -> FnCtx<'ctx> {
        let func = self
            .module
            .add_function(name, self.code_ty, Some(Linkage::Private));
        self.begin_fn_into(func, env)
    }

    fn begin_fn_into(
        &mut self,
        func: FunctionValue<'ctx>,
        env: Vec<Option<LocalRef<'ctx>>>,
    ) -> FnCtx<'ctx> {
        let entry = self.ctx.append_basic_block(func, "entry");
        let start = self.ctx.append_basic_block(func, "start");
        let fail = self.ctx.append_basic_block(func, "fail");
        self.builder.position_at_end(start);
        let captured = func
            .get_nth_param(3)
            .expect("captured")
            .into_pointer_value();
        FnCtx {
            func,
            entry,
            fail,
            slots: Vec::new(),
            free_slots: Vec::new(),
            free_arrays: HashMap::new(),
            let_slots: Vec::new(),
            env,
            recur: Vec::new(),
            captured,
            moves: Vec::new(),
            inline_depth: 0,
            inlined_count: 0,
            tail_min: usize::MAX,
            in_tail: false,
            borrowed_params: HashMap::new(),
            pod_locals: HashSet::new(),
        }
    }

    /// Finish a function whose result is in `result`: entry inits every
    /// slot to nil; the exit moves the result out and drops only live slots
    /// (skipping slots already nilled in `free_slots`/`free_arrays`/`result`),
    /// while `fail` calls `rt_n_drop` directly with `cold` to keep exception
    /// cleanup out of hot `.text` pages (#271 Slice 5r).
    fn end_fn(&mut self, f: FnCtx<'ctx>, result: PointerValue<'ctx>) -> FunctionValue<'ctx> {
        let ret = f.func.get_nth_param(0).expect("ret").into_pointer_value();
        self.move_v(f.func, ret, result);
        let mut nilled: HashSet<PointerValue<'ctx>> = f.free_slots.iter().copied().collect();
        nilled.insert(result);
        for pairs in f.free_arrays.values() {
            for (_, elems) in pairs {
                nilled.extend(elems.iter().copied());
            }
        }
        for &slot in &f.slots {
            if !nilled.contains(&slot) {
                self.drop_v(f.func, slot);
            }
        }
        self.builder
            .build_return(Some(&self.i32t.const_zero()))
            .expect("ret");
        self.builder.position_at_end(f.fail);
        let cold_attr = self.ctx.create_enum_attribute(
            inkwell::attributes::Attribute::get_named_enum_kind_id("cold"),
            0,
        );
        for &slot in &f.slots {
            self.call_raw("rt_n_drop", None, &[slot.into()])
                .add_attribute(inkwell::attributes::AttributeLoc::Function, cold_attr);
        }
        self.builder
            .build_return(Some(&self.i32t.const_int(1, false)))
            .expect("ret");
        // Entry: zero-init the slots (nil), then into the body.
        let first = f.func.get_basic_blocks()[1];
        self.builder.position_at_end(f.entry);
        let zero = self.slot_ty.const_zero();
        for slot in &f.slots {
            self.builder.build_store(*slot, zero).expect("init");
        }
        self.builder.build_unconditional_branch(first).expect("br");
        f.func
    }

    fn drop_slots(&self, func: FunctionValue<'ctx>, slots: &[PointerValue<'ctx>]) {
        for slot in slots {
            self.drop_v(func, *slot);
        }
    }

    fn drop_and_nil_slots(&self, func: FunctionValue<'ctx>, slots: &[PointerValue<'ctx>]) {
        for slot in slots {
            self.drop_v(func, *slot);
            self.write_tag(*slot, 0);
        }
    }

    fn free_slots(&self, f: &mut FnCtx<'ctx>, slots: &[PointerValue<'ctx>]) {
        self.drop_and_nil_slots(f.func, slots);
        f.free_slots.extend_from_slice(slots);
    }

    fn free_slot_array(
        &self,
        f: &mut FnCtx<'ctx>,
        arr: PointerValue<'ctx>,
        elems: Vec<PointerValue<'ctx>>,
    ) {
        self.drop_and_nil_slots(f.func, &elems);
        f.free_arrays
            .entry(elems.len())
            .or_default()
            .push((arr, elems));
    }

    // ---- inline value primitives (`Value` is `repr(u8)`: tag byte at 0,
    // `Bool` payload at 1, `Int`/`Double` payload at 8; POD tags are
    // Nil 0, Bool 1, Int 2, Double 3, Char 9) ---------------------------

    fn tag(&self, slot: PointerValue<'ctx>) -> IntValue<'ctx> {
        self.builder
            .build_load(self.i8t, slot, "tag")
            .expect("load")
            .into_int_value()
    }

    /// A pointer to byte `off` (1: the bool payload, 8: the numeric
    /// payload) of a slot, through the slot's field view
    /// `{i8 tag, i8, i16, i32, i64, i64, i64}` (offsets 0, 1, 2, 4, 8,
    /// 16, 24 — the `Value` layout, see `value_layout_abi`).
    fn byte_at(&self, slot: PointerValue<'ctx>, off: u64) -> PointerValue<'ctx> {
        let i16t = self.ctx.i16_type();
        let view = self.ctx.struct_type(
            &[
                self.i8t.into(),
                self.i8t.into(),
                i16t.into(),
                self.i32t.into(),
                self.i64t.into(),
                self.i64t.into(),
                self.i64t.into(),
            ],
            false,
        );
        let field = match off {
            1 => 1,
            4 => 3,
            _ => 4,
        };
        self.builder
            .build_struct_gep(view, slot, field, "b")
            .expect("gep")
    }

    /// The numeric payload of an `Int` (converted) or `Double` slot as
    /// an `f64` (callers checked the tag is 2 or 3).
    fn num_as_f64(&self, slot: PointerValue<'ctx>) -> inkwell::values::FloatValue<'ctx> {
        let f64t = self.ctx.f64_type();
        let is_int = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                self.tag(slot),
                self.i8t.const_int(2, false),
                "isi",
            )
            .expect("cmp");
        let as_int = self
            .builder
            .build_signed_int_to_float(self.int_payload(slot), f64t, "itof")
            .expect("itof");
        let as_dbl = self.double_payload(slot);
        self.builder
            .build_select(is_int, as_int, as_dbl, "num")
            .expect("sel")
            .into_float_value()
    }

    fn double_payload(&self, slot: PointerValue<'ctx>) -> inkwell::values::FloatValue<'ctx> {
        self.builder
            .build_load(self.ctx.f64_type(), self.byte_at(slot, 8), "d")
            .expect("load")
            .into_float_value()
    }

    fn write_double(
        &self,
        func: FunctionValue<'ctx>,
        dest: PointerValue<'ctx>,
        v: inkwell::values::FloatValue<'ctx>,
    ) {
        self.drop_v(func, dest);
        self.write_tag(dest, 3);
        self.builder
            .build_store(self.byte_at(dest, 8), v)
            .expect("store");
    }

    fn write_char(&self, func: FunctionValue<'ctx>, dest: PointerValue<'ctx>, cp: IntValue<'ctx>) {
        self.drop_v(func, dest);
        self.write_tag(dest, TAG_CHAR);
        self.builder
            .build_store(self.byte_at(dest, 4), cp)
            .expect("store");
    }

    fn is_numeric(&self, slot: PointerValue<'ctx>) -> IntValue<'ctx> {
        let t = self.tag(slot);
        let shifted = self
            .builder
            .build_int_sub(t, self.i8t.const_int(2, false), "t2")
            .expect("sub");
        self.builder
            .build_int_compare(
                IntPredicate::ULE,
                shifted,
                self.i8t.const_int(1, false),
                "num",
            )
            .expect("cmp")
    }

    /// Continue in a fresh block when every slot is `Int` (`2`) or `Double` (`3`),
    /// else branch to `slow`.
    fn when_numeric(&self, f: &FnCtx<'ctx>, elems: &[PointerValue<'ctx>], slow: BasicBlock<'ctx>) {
        let mut numeric = self.ctx.bool_type().const_int(1, false);
        for e in elems {
            let ok = self.is_numeric(*e);
            numeric = self.builder.build_and(numeric, ok, "nums").expect("and");
        }
        let go = self.ctx.append_basic_block(f.func, "num_fast");
        self.builder
            .build_conditional_branch(numeric, go, slow)
            .expect("br");
        self.builder.position_at_end(go);
    }

    /// `true` iff `a` (and `b` when present) hold `TAG_INT`.
    fn both_ints(&self, a: PointerValue<'ctx>, b: Option<PointerValue<'ctx>>) -> IntValue<'ctx> {
        let two = self.i8t.const_int(2, false);
        let a_int = self
            .builder
            .build_int_compare(IntPredicate::EQ, self.tag(a), two, "a_int")
            .expect("cmp");
        match b {
            Some(rhs) => {
                let b_int = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, self.tag(rhs), two, "b_int")
                    .expect("cmp");
                self.builder.build_and(a_int, b_int, "ints").expect("and")
            }
            None => a_int,
        }
    }

    /// `FastArith` over numeric (int/double) args when not all ints:
    /// computes in `f64` (at least one arg is a double), else `slow`.
    fn lower_float_operands(
        &self,
        f: &FnCtx<'ctx>,
        lhs: PointerValue<'ctx>,
        rhs: Option<PointerValue<'ctx>>,
        slow: BasicBlock<'ctx>,
    ) -> (
        inkwell::values::FloatValue<'ctx>,
        inkwell::values::FloatValue<'ctx>,
    ) {
        if let Some(r) = rhs {
            self.when_numeric(f, &[lhs, r], slow);
        } else {
            self.when_numeric(f, &[lhs], slow);
        }
        let x = self.num_as_f64(lhs);
        let one = self.ctx.f64_type().const_float(1.0);
        let y = match rhs {
            Some(r) => self.num_as_f64(r),
            None => one,
        };
        (x, y)
    }

    fn lower_double_cmp(
        &self,
        f: &FnCtx<'ctx>,
        op: clj_eval::ext::FastArith,
        lhs: PointerValue<'ctx>,
        rhs: PointerValue<'ctx>,
        sink: &BoolSink<'ctx>,
        slow: BasicBlock<'ctx>,
    ) {
        use clj_eval::ext::FastArith;
        use inkwell::FloatPredicate;
        let (x, y) = self.lower_float_operands(f, lhs, Some(rhs), slow);
        let pred = match op {
            FastArith::Lt => FloatPredicate::OLT,
            FastArith::Lte => FloatPredicate::OLE,
            FastArith::Gt => FloatPredicate::OGT,
            _ => FloatPredicate::OGE,
        };
        let r = self
            .builder
            .build_float_compare(pred, x, y, "fc")
            .expect("fcmp");
        self.finish_bool(f.func, sink, r);
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_double_arith(
        &self,
        f: &FnCtx<'ctx>,
        op: clj_eval::ext::FastArith,
        lhs: PointerValue<'ctx>,
        rhs: Option<PointerValue<'ctx>>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        use clj_eval::ext::FastArith;
        let (x, y) = self.lower_float_operands(f, lhs, rhs, slow);
        let b = &self.builder;
        let r = match op {
            FastArith::Add | FastArith::Inc => b.build_float_add(x, y, "fa"),
            FastArith::Sub | FastArith::Dec => b.build_float_sub(x, y, "fs"),
            FastArith::Mul => b.build_float_mul(x, y, "fm"),
            _ => b.build_float_div(x, y, "fd"),
        }
        .expect("fop");
        self.write_double(f.func, dest, r);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    /// A `Char` slot's code point (`u32` at offset 4), as an `i32`.
    fn char_payload(&self, slot: PointerValue<'ctx>) -> IntValue<'ctx> {
        let p = self.byte_at(slot, 4);
        self.builder
            .build_load(self.i32t, p, "c")
            .expect("load")
            .into_int_value()
    }

    fn int_payload(&self, slot: PointerValue<'ctx>) -> IntValue<'ctx> {
        let p = self.byte_at(slot, 8);
        self.builder
            .build_load(self.i64t, p, "i")
            .expect("load")
            .into_int_value()
    }

    fn is_pod(&self, tag: IntValue<'ctx>) -> IntValue<'ctx> {
        let small = self
            .builder
            .build_int_compare(
                IntPredicate::ULE,
                tag,
                self.i8t.const_int(3, false),
                "small",
            )
            .expect("cmp");
        let chr = self
            .builder
            .build_int_compare(IntPredicate::EQ, tag, self.i8t.const_int(9, false), "chr")
            .expect("cmp");
        self.builder.build_or(small, chr, "pod").expect("or")
    }

    /// `if !pod(slot) { rt_n_drop(slot) }` (leaves a POD in place).
    fn drop_v(&self, func: FunctionValue<'ctx>, slot: PointerValue<'ctx>) {
        let pod = self.is_pod(self.tag(slot));
        let heap = self.ctx.append_basic_block(func, "drop_heap");
        let done = self.ctx.append_basic_block(func, "drop_done");
        self.builder
            .build_conditional_branch(pod, done, heap)
            .expect("br");
        self.builder.position_at_end(heap);
        self.call("rt_n_drop", None, &[slot.into()]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    /// `dest = clone(src)`: POD values copy inline, others try the
    /// bitcode helper (`rt_bc_clone`) when enabled, else call out.
    fn clone_v(
        &self,
        func: FunctionValue<'ctx>,
        dest: PointerValue<'ctx>,
        src: PointerValue<'ctx>,
    ) {
        let pod = self.is_pod(self.tag(src));
        let podb = self.ctx.append_basic_block(func, "clone_pod");
        let heap = self.ctx.append_basic_block(func, "clone_heap");
        let done = self.ctx.append_basic_block(func, "clone_done");
        self.builder
            .build_conditional_branch(pod, podb, heap)
            .expect("br");
        self.builder.position_at_end(podb);
        self.drop_v(func, dest);
        let v = self
            .builder
            .build_load(self.slot_ty, src, "v")
            .expect("load");
        self.builder.build_store(dest, v).expect("store");
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(heap);
        if self.use_bitcode {
            self.drop_v(func, dest);
            let ok = self
                .call("rt_bc_clone", Some(self.i8t), &[dest.into(), src.into()])
                .expect("ok");
            let slow = self.ctx.append_basic_block(func, "clone_slow");
            let hit = self
                .builder
                .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "ok")
                .expect("cmp");
            self.builder
                .build_conditional_branch(hit, done, slow)
                .expect("br");
            self.builder.position_at_end(slow);
        }
        self.call("rt_n_clone", None, &[dest.into(), src.into()]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    fn emit_deref(&self, func: FunctionValue<'ctx>, dest: PointerValue<'ctx>, k: u64) {
        let Some(gv) = self.fast_vars else {
            self.call("rt_n_deref", None, &[dest.into(), self.u64c(k)]);
            return;
        };
        let fv = self
            .builder
            .build_load(self.ptr, gv, "fv")
            .expect("load")
            .into_pointer_value();
        let non_null = self.builder.build_is_not_null(fv, "has_fv").expect("nn");
        let fast = self.ctx.append_basic_block(func, "deref_fast");
        let slow = self.ctx.append_basic_block(func, "deref_slow");
        let done = self.ctx.append_basic_block(func, "deref_done");
        self.builder
            .build_conditional_branch(non_null, fast, slow)
            .expect("br");
        self.builder.position_at_end(fast);
        self.drop_v(func, dest);
        let ok = self
            .call(
                "rt_bc_deref",
                Some(self.i8t),
                &[dest.into(), fv.into(), self.u64c(k)],
            )
            .expect("ok");
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "ok")
            .expect("cmp");
        self.builder
            .build_conditional_branch(hit, done, slow)
            .expect("br");
        self.builder.position_at_end(slow);
        self.call("rt_n_deref", None, &[dest.into(), self.u64c(k)]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    fn write_tag(&self, dest: PointerValue<'ctx>, tag: u64) {
        self.builder
            .build_store(dest, self.i8t.const_int(tag, false))
            .expect("store");
    }

    /// Move `src`'s value into `dest` (dropping `dest`'s), leaving `src`
    /// nil without dropping it: ownership transfers.
    fn move_v(&self, func: FunctionValue<'ctx>, dest: PointerValue<'ctx>, src: PointerValue<'ctx>) {
        self.drop_v(func, dest);
        let v = self
            .builder
            .build_load(self.slot_ty, src, "mv")
            .expect("load");
        self.builder.build_store(dest, v).expect("store");
        self.write_tag(src, 0);
    }

    fn write_nil(&self, func: FunctionValue<'ctx>, dest: PointerValue<'ctx>) {
        self.drop_v(func, dest);
        self.write_tag(dest, 0);
    }

    fn write_int(&self, func: FunctionValue<'ctx>, dest: PointerValue<'ctx>, v: IntValue<'ctx>) {
        self.drop_v(func, dest);
        self.write_tag(dest, 2);
        self.builder
            .build_store(self.byte_at(dest, 8), v)
            .expect("store");
    }

    fn write_bool(&self, func: FunctionValue<'ctx>, dest: PointerValue<'ctx>, b: IntValue<'ctx>) {
        self.drop_v(func, dest);
        self.write_tag(dest, 1);
        let byte = self
            .builder
            .build_int_z_extend(b, self.i8t, "b")
            .expect("zext");
        self.builder
            .build_store(self.byte_at(dest, 1), byte)
            .expect("store");
    }

    /// A fresh nil slot of the current function.
    fn slot(&self, f: &mut FnCtx<'ctx>) -> PointerValue<'ctx> {
        if let Some(p) = f.free_slots.pop() {
            return p;
        }
        let here = self.builder.get_insert_block().expect("positioned");
        self.builder.position_at_end(f.entry);
        let p = self
            .builder
            .build_alloca(self.slot_ty, "v")
            .expect("alloca");
        p.as_instruction_value()
            .expect("alloca instr")
            .set_alignment(8)
            .expect("align");
        self.builder.position_at_end(here);
        f.slots.push(p);
        p
    }

    /// `n` contiguous fresh slots: returns the base pointer and each
    /// element pointer.
    fn slot_array(
        &self,
        f: &mut FnCtx<'ctx>,
        n: usize,
    ) -> (PointerValue<'ctx>, Vec<PointerValue<'ctx>>) {
        if n == 0 {
            return (self.ptr.const_null(), Vec::new());
        }
        if let Some(pair) = f.free_arrays.get_mut(&n).and_then(Vec::pop) {
            return pair;
        }
        let here = self.builder.get_insert_block().expect("positioned");
        self.builder.position_at_end(f.entry);
        let arr_ty = self.slot_ty.array_type(n as u32);
        let base = self.builder.build_alloca(arr_ty, "arr").expect("alloca");
        base.as_instruction_value()
            .expect("alloca instr")
            .set_alignment(8)
            .expect("align");
        let elems: Vec<PointerValue> = (0..n).map(|i| self.elem(base, i)).collect();
        self.builder.position_at_end(here);
        f.slots.extend(elems.iter().copied());
        (base, elems)
    }

    /// Pointer to slot `i` of a slot array (viewed as a struct of
    /// `i + 1` slots: same layout, and the GEP stays in bounds by
    /// construction).
    fn elem(&self, base: PointerValue<'ctx>, i: usize) -> PointerValue<'ctx> {
        let fields: Vec<BasicTypeEnum<'ctx>> = vec![self.slot_ty.into(); i + 1];
        let view = self.ctx.struct_type(&fields, false);
        self.builder
            .build_struct_gep(view, base, i as u32, "e")
            .expect("gep")
    }

    /// Branch to the fail block when `status != 0`.
    fn check(&self, f: &FnCtx<'ctx>, status: IntValue<'ctx>) {
        let bad = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                status,
                status.get_type().const_zero(),
                "bad",
            )
            .expect("cmp");
        let ok = self.ctx.append_basic_block(f.func, "ok");
        self.builder
            .build_conditional_branch(bad, f.fail, ok)
            .expect("br");
        self.builder.position_at_end(ok);
    }

    /// Continue in a fresh unreachable block after a terminator.
    fn dead_end(&self, f: &FnCtx<'ctx>) {
        let dead = self.ctx.append_basic_block(f.func, "dead");
        self.builder.position_at_end(dead);
    }

    // ---- units and fns ---------------------------------------------------

    fn lower_thunk(
        &mut self,
        name: &str,
        expr: &Expr,
        init_fast_vars: bool,
    ) -> Result<FunctionValue<'ctx>, Unsupported> {
        let mut f = self.begin_fn(name, Vec::new());
        if init_fast_vars {
            if let Some(gv) = self.fast_vars {
                let fv = self.call_ptr("rt_n_fast_vars", &[]);
                self.builder.build_store(gv, fv).expect("store");
            }
            let base = self.call_ptr("rt_n_consts_base", &[]);
            self.builder
                .build_store(self.consts_base, base)
                .expect("store");
        }
        f.moves = collect_body_moves(std::slice::from_ref(expr), 0, &f.env, &[]);
        let result = self.slot(&mut f);
        if self.cached_fns.contains(&self.unit) {
            let (sym, fun) = def_fn(expr).expect("top-level fn");
            let sr = self.stable[&var_key(sym)];
            self.make_closure(&mut f, fun, 0, sr.root)?;
            self.publish_root(sr);
        } else {
            self.lower(&mut f, expr, result)?;
        }
        Ok(self.end_fn(f, result))
    }

    /// Compile `fun` as a closure created at frame length `base` in
    /// the current function `outer`: returns the fn table index and
    /// the captured local indices (in capture order).
    fn lower_fun(
        &mut self,
        fun: &FunExpr,
        base: usize,
        outer: &FnCtx<'ctx>,
    ) -> Result<(u64, Vec<usize>), Unsupported> {
        let mut free = BTreeSet::new();
        for arity in fun.arities.iter() {
            arity_free(arity, base, &mut free);
        }
        let captured: Vec<usize> = free.into_iter().collect();
        // Locals not captured stay `None` (never referenced here).
        let mut env = vec![None; base];
        for (pos, idx) in captured.iter().enumerate() {
            env[*idx] = Some(match outer.env.get(*idx) {
                Some(Some(LocalRef::Cell(_) | LocalRef::CapturedCell(_))) => {
                    LocalRef::CapturedCell(pos)
                }
                _ => LocalRef::Captured(pos),
            });
        }
        let reserved = self
            .reserved
            .get(&(std::ptr::from_ref(fun) as usize))
            .cloned();
        let k = match &reserved {
            Some((k, _)) => *k,
            None => {
                self.fns.push(FnInfo {
                    display: fun.display.clone(),
                    arities: Vec::new(),
                });
                self.fns.len() - 1
            }
        };
        let here = self.builder.get_insert_block().expect("positioned");
        let mut arities = Vec::new();
        for (i, arity) in fun.arities.iter().enumerate() {
            let func = match &reserved {
                Some((_, funcs)) => funcs[i],
                None => {
                    self.fn_seq += 1;
                    let name = format!("cljfn_{}_{i}_{}", self.fn_seq, sanitize(&fun.display));
                    self.module
                        .add_function(&name, self.code_ty, Some(Linkage::Private))
                }
            };
            let code = self.lower_arity(func, arity, env.clone())?;
            arities.push((arity.fixed.len(), arity.rest.is_some(), code));
        }
        self.fns[k].arities = arities;
        self.builder.position_at_end(here);
        Ok((k as u64, captured))
    }

    fn lower_arity(
        &mut self,
        func: FunctionValue<'ctx>,
        arity: &Arity,
        env: Vec<Option<LocalRef<'ctx>>>,
    ) -> Result<FunctionValue<'ctx>, Unsupported> {
        let mut f = self.begin_fn_into(func, env);
        let args = f.func.get_nth_param(1).expect("args").into_pointer_value();
        let pats: Vec<&Pattern> = arity.fixed.iter().chain(arity.rest.iter()).collect();
        // Params read the caller's argument array in place (the caller
        // owns it for the call; compiled code never drops or moves a
        // param). An arity that `recur`s rebinds its params, so it takes
        // owned copies first.
        let captures_end = f.env.len();
        let owned = self_recurs(&arity.body);
        let n_param = f.func.get_nth_param(2).expect("n").into_int_value();
        let mut targets = Vec::with_capacity(pats.len());
        let mut sym_params = Vec::new();
        let mut destructured = Vec::new();
        for (i, pat) in pats.iter().enumerate() {
            let arg = self.elem(args, i);
            let env_idx = f.env.len();
            let slots = self.bind_param(&mut f, pat, arg, n_param, i, owned)?;
            if matches!(pat, Pattern::Symbol(_)) {
                sym_params.extend((!owned).then_some((env_idx, i)));
            } else {
                destructured.extend(env_idx..f.env.len());
            }
            targets.push(((*pat).clone(), slots));
        }
        let min_slot = if owned { captures_end } else { f.env.len() };
        // A destructured param's locals are the fn's own slots (bound out
        // of the argument, which then drops when handed over), so their
        // last uses move like a `let`'s: a `[acc xs]` reduce step's
        // `(conj xs x)` then updates in place.
        let taken = if owned {
            (captures_end..f.env.len()).collect()
        } else {
            let mut taken = self.own_consumed_params(
                &mut f,
                &arity.body,
                captures_end,
                &sym_params,
                &mut targets,
            );
            taken.extend(destructured);
            taken
        };
        let min_slot = if taken.is_empty() {
            min_slot
        } else {
            captures_end
        };
        f.moves = collect_body_moves(&arity.body, min_slot, &f.env, &taken);
        if !owned {
            for (env_idx, param_i) in sym_params {
                if !taken.contains(&env_idx) {
                    f.borrowed_params.insert(env_idx, param_i);
                }
            }
            f.tail_min = captures_end;
            f.in_tail = true;
        }
        let header = self.ctx.append_basic_block(f.func, "body");
        self.builder.build_unconditional_branch(header).expect("br");
        self.builder.position_at_end(header);
        f.recur.push(RecurTarget {
            header,
            let_depth: f.let_slots.len(),
            patterns: targets,
        });
        let result = self.slot(&mut f);
        self.lower_body(&mut f, &arity.body, result)?;
        Ok(self.end_fn(f, result))
    }

    /// Give each symbol param the body consumes (a last use it would move)
    /// an owned slot: taken from the caller's array when the call handed
    /// it over (`native_abi::TAKE_ARGS` or per-arg take bit in the count),
    /// cloned otherwise. Params the body never consumes keep reading the
    /// caller's array in place. Returns the owned params' env indices.
    fn own_consumed_params(
        &mut self,
        f: &mut FnCtx<'ctx>,
        body: &[Expr],
        captures_end: usize,
        sym_params: &[(usize, usize)],
        targets: &mut [(Pattern, Vec<PointerValue<'ctx>>)],
    ) -> Vec<usize> {
        let symbols: Vec<usize> = sym_params.iter().map(|&(local, _)| local).collect();
        let probe = collect_body_moves(body, captures_end, &f.env, &symbols);
        let n = f.func.get_nth_param(2).expect("n").into_int_value();
        let mut taken = Vec::new();
        for &(local, param) in sym_params {
            if !probe.iter().any(|m| m.1 == local) || borrow_only(body, local) {
                continue;
            }
            let take = self.param_take_flag(n, param);
            let arg = self.local_slot(f, local).expect("param slot");
            let s = self.slot(f);
            self.take_or_clone(f, s, arg, take);
            f.env[local] = Some(LocalRef::Slot(s));
            targets[param].1 = vec![s];
            taken.push(local);
        }
        taken
    }

    fn param_take_flag(&self, n: IntValue<'ctx>, param_idx: usize) -> IntValue<'ctx> {
        let mask = clj_eval::native_abi::take_arg_mask(param_idx);
        let bit = self
            .builder
            .build_and(n, self.i64t.const_int(mask, false), "take_bit")
            .expect("and");
        self.builder
            .build_int_compare(IntPredicate::NE, bit, self.i64t.const_zero(), "take")
            .expect("cmp")
    }

    /// `dest = take ? move(src) : clone(src)`.
    fn take_or_clone(
        &self,
        f: &FnCtx<'ctx>,
        dest: PointerValue<'ctx>,
        src: PointerValue<'ctx>,
        take: IntValue<'ctx>,
    ) {
        let take_bb = self.ctx.append_basic_block(f.func, "param_take");
        let clone_bb = self.ctx.append_basic_block(f.func, "param_clone");
        let join = self.ctx.append_basic_block(f.func, "param_ready");
        self.builder
            .build_conditional_branch(take, take_bb, clone_bb)
            .expect("br");
        self.builder.position_at_end(take_bb);
        self.move_v(f.func, dest, src);
        self.builder.build_unconditional_branch(join).expect("br");
        self.builder.position_at_end(clone_bb);
        self.clone_v(f.func, dest, src);
        self.builder.build_unconditional_branch(join).expect("br");
        self.builder.position_at_end(join);
    }

    // ---- patterns ----------------------------------------------------------

    /// Bind an arity parameter `pat` from `arg` (taking/cloning owned symbol
    /// params for `recur` arities). Destructured values have their own
    /// slots, so a caller-owned input can be released after binding.
    fn bind_param(
        &mut self,
        f: &mut FnCtx<'ctx>,
        pat: &Pattern,
        arg: PointerValue<'ctx>,
        n_param: IntValue<'ctx>,
        i: usize,
        owned: bool,
    ) -> Result<Vec<PointerValue<'ctx>>, Unsupported> {
        let slots = match pat {
            Pattern::Symbol(_) => {
                let src = if owned {
                    let s = self.slot(f);
                    let take = self.param_take_flag(n_param, i);
                    self.take_or_clone(f, s, arg, take);
                    s
                } else {
                    arg
                };
                f.env.push(Some(LocalRef::Slot(src)));
                return Ok(vec![src]);
            }
            Pattern::Vec(v) => self.bind_vec(f, v, arg),
            Pattern::Map(m) => self.bind_map(f, m, pat, arg),
        };
        slots.inspect(|_| self.drop_taken_arg(f, arg, n_param, i))
    }

    /// Bind `pat` taking ownership of `slot`: a symbol adopts `slot`
    /// directly; a destructuring pattern binds out of `slot` and drops it.
    fn bind_owned_slot(
        &mut self,
        f: &mut FnCtx<'ctx>,
        pat: &Pattern,
        slot: PointerValue<'ctx>,
        out: &mut Vec<PointerValue<'ctx>>,
    ) -> Result<(), Unsupported> {
        let bound = match pat {
            Pattern::Symbol(_) => {
                f.env.push(Some(LocalRef::Slot(slot)));
                out.push(slot);
                return Ok(());
            }
            Pattern::Vec(v) => self.bind_vec(f, v, slot)?,
            Pattern::Map(m) => self.bind_map(f, m, pat, slot)?,
        };
        out.extend(bound);
        self.free_slots(f, &[slot]);
        Ok(())
    }

    /// Bind a vector destructuring pattern `v` to `src`.
    fn bind_vec(
        &mut self,
        f: &mut FnCtx<'ctx>,
        v: &clj_eval::expr::VecPattern,
        src: PointerValue<'ctx>,
    ) -> Result<Vec<PointerValue<'ctx>>, Unsupported> {
        let mut out = Vec::new();
        if let Some(rest) = &v.rest {
            let cur = self.slot(f);
            let st = self
                .call("rt_n_gseq", Some(self.i32t), &[cur.into(), src.into()])
                .expect("st");
            self.check(f, st);
            for fixed in &v.fixed {
                let item = self.slot(f);
                let st = self
                    .call("rt_n_first", Some(self.i32t), &[item.into(), cur.into()])
                    .expect("st");
                self.check(f, st);
                self.bind_owned_slot(f, fixed, item, &mut out)?;
                let st = self
                    .call("rt_n_next_mut", Some(self.i32t), &[cur.into()])
                    .expect("st");
                self.check(f, st);
            }
            self.bind_owned_slot(f, rest, cur, &mut out)?;
        } else {
            for (i, fixed) in v.fixed.iter().enumerate() {
                let item = self.slot(f);
                self.emit_nth_nil(f, item, src, i);
                self.bind_owned_slot(f, fixed, item, &mut out)?;
            }
        }
        if v.as_sym.is_some() {
            let s = self.slot(f);
            self.clone_v(f.func, s, src);
            f.env.push(Some(LocalRef::Slot(s)));
            out.push(s);
        }
        Ok(out)
    }

    /// A map pattern: a [`plain_map`] binds by direct lookups, any other
    /// through the interpreter's own destructure.
    fn bind_map(
        &mut self,
        f: &mut FnCtx<'ctx>,
        m: &clj_eval::expr::MapPattern,
        pat: &Pattern,
        src: PointerValue<'ctx>,
    ) -> Result<Vec<PointerValue<'ctx>>, Unsupported> {
        if plain_map(m) {
            return self.bind_map_plain(f, m, src);
        }
        // The interpreter's own destructure over the encoded pattern,
        // `:or` defaults evaluated here first (eager, in the enclosing
        // frame, like the interpreter).
        let (enc, defaults) = native_abi::encode_pattern(pat);
        let k = self.value_const(&enc)?;
        let dexprs: Vec<Expr> = defaults.into_iter().cloned().collect();
        let darr = self.lower_args(f, &dexprs)?;
        let n = native_abi::pattern_local_count(pat);
        let (oarr, outs) = self.slot_array(f, n);
        let oref = self.slots_ref(f, oarr, n);
        let dref = self.slots_ref(f, darr, dexprs.len());
        let st = self
            .call(
                "rt_n_destructure",
                Some(self.i32t),
                &[oref.into(), src.into(), self.u64c(k), dref.into()],
            )
            .expect("st");
        self.check(f, st);
        for s in &outs {
            f.env.push(Some(LocalRef::Slot(*s)));
        }
        Ok(outs)
    }

    /// A [`plain_map`] pattern bound by direct lookups (#271), as the
    /// interpreter binds it: the source converted (a list becomes its
    /// map), every `:or` default evaluated once in the enclosing frame,
    /// then each entry and `:keys`/`:strs`/`:syms` local read from the
    /// converted source (present keys only), else its default, else nil;
    /// `:as` binds the converted source. Locals follow `pattern_names`
    /// order. The generic path decoded the pattern and ran the whole
    /// interpreter destructure on every bind (~7.8K macOS instructions
    /// for two keys).
    fn bind_map_plain(
        &mut self,
        f: &mut FnCtx<'ctx>,
        m: &clj_eval::expr::MapPattern,
        src: PointerValue<'ctx>,
    ) -> Result<Vec<PointerValue<'ctx>>, Unsupported> {
        let conv = self.slot(f);
        let source = if m.as_sym.is_some() {
            let st = self
                .call(
                    "rt_n_destr_map",
                    Some(self.i32t),
                    &[conv.into(), src.into()],
                )
                .expect("st");
            self.check(f, st);
            conv
        } else {
            self.destr_source(f, src, conv)
        };
        let mut defaults = Vec::with_capacity(m.or.len());
        for (_, default) in &m.or {
            let d = self.slot(f);
            self.lower(f, default, d)?;
            defaults.push(d);
        }
        let mut out = Vec::new();
        for (local, key, or_key, _) in &m.entries {
            let name = match local {
                Pattern::Symbol(name) => Some(Value::Symbol(Symbol::new(None, name))),
                _ => None,
            };
            let default = or_default(m, name.as_ref(), or_key).map(|i| defaults[i]);
            let item = self.slot(f);
            self.emit_destr_get(item, source, key, default)?;
            self.bind_owned_slot(f, local, item, &mut out)?;
        }
        for binding in &m.keys {
            let name = Value::Symbol(Symbol::new(None, &binding.local));
            let default = or_default(m, Some(&name), &binding.key).map(|i| defaults[i]);
            let item = self.slot(f);
            self.emit_destr_get(item, source, &binding.key, default)?;
            f.env.push(Some(LocalRef::Slot(item)));
            out.push(item);
        }
        self.free_slots(f, &defaults);
        if m.as_sym.is_some() {
            f.env.push(Some(LocalRef::Slot(conv)));
            out.push(conv);
        } else {
            self.free_slots(f, &[conv]);
        }
        Ok(out)
    }

    /// The source a map pattern without `:as` reads its keys from (#271
    /// Slice 6j): a list converted into `conv` (its map), anything else
    /// read in place, as the conversion would only have copied it.
    fn destr_source(
        &mut self,
        f: &FnCtx<'ctx>,
        src: PointerValue<'ctx>,
        conv: PointerValue<'ctx>,
    ) -> PointerValue<'ctx> {
        let is_list = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                self.tag(src),
                self.i8t.const_int(TAG_LIST, false),
                "is_list",
            )
            .expect("cmp");
        let convert = self.ctx.append_basic_block(f.func, "destr_list");
        let join = self.ctx.append_basic_block(f.func, "destr_src");
        self.builder
            .build_conditional_branch(is_list, convert, join)
            .expect("br");
        self.builder.position_at_end(convert);
        let st = self
            .call(
                "rt_n_destr_map",
                Some(self.i32t),
                &[conv.into(), src.into()],
            )
            .expect("st");
        self.check(f, st);
        self.builder.build_unconditional_branch(join).expect("br");
        self.builder.position_at_end(join);
        self.builder
            .build_select(is_list, conv, src, "destr_from")
            .expect("select")
            .into_pointer_value()
    }

    /// `item =` the binding of `key` in the converted source `conv`
    /// (`rt_n_destr_get`; `default` is the evaluated `:or` slot, if any).
    fn emit_destr_get(
        &mut self,
        item: PointerValue<'ctx>,
        conv: PointerValue<'ctx>,
        key: &Value,
        default: Option<PointerValue<'ctx>>,
    ) -> Result<(), Unsupported> {
        let k = self.value_const(key)?;
        let key_ref = self.const_ref(k);
        let default = default.unwrap_or_else(|| self.ptr.const_null());
        self.call(
            "rt_n_destr_get",
            None,
            &[item.into(), conv.into(), key_ref.into(), default.into()],
        );
        Ok(())
    }

    /// `item = (nth src i nil)` for sequential destructuring (#271): the
    /// inlined bitcode `nth` (vectors, strings, nil), falling back to
    /// `rt_n_nth_nil` for every shape it leaves to the runtime.
    fn emit_nth_nil(
        &mut self,
        f: &mut FnCtx<'ctx>,
        item: PointerValue<'ctx>,
        src: PointerValue<'ctx>,
        i: usize,
    ) {
        let done = self.ctx.append_basic_block(f.func, "nth_done");
        if self.use_bitcode {
            let idx = self.slot(f);
            self.write_int(f.func, idx, self.i64t.const_int(i as u64, false));
            let not_found = self.slot(f);
            let bc = self.ctx.append_basic_block(f.func, "nth_bc");
            let slow = self.ctx.append_basic_block(f.func, "nth_slow");
            self.builder.build_unconditional_branch(bc).expect("br");
            self.emit_bc_op(
                f.func,
                bc,
                "rt_bc_3_nth",
                &[src, idx, not_found],
                item,
                slow,
                done,
            );
            self.builder.position_at_end(slow);
        }
        let st = self
            .call(
                "rt_n_nth_nil",
                Some(self.i32t),
                &[item.into(), src.into(), self.u64c(i as u64)],
            )
            .expect("st");
        self.check(f, st);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    /// Rebind `pat`'s existing slots from `src` (for `recur`).
    fn rebind_pattern(
        &mut self,
        f: &mut FnCtx<'ctx>,
        pat: &Pattern,
        src: PointerValue<'ctx>,
        slots: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        let depth = f.env.len();
        let fresh = match pat {
            Pattern::Symbol(_) => {
                self.move_v(f.func, slots[0], src);
                return Ok(());
            }
            Pattern::Vec(v) => self.bind_vec(f, v, src)?,
            Pattern::Map(m) => self.bind_map(f, m, pat, src)?,
        };
        f.env.truncate(depth);
        for (dst, s) in slots.iter().zip(fresh) {
            self.move_v(f.func, *dst, s);
        }
        Ok(())
    }

    // ---- expressions -------------------------------------------------------

    fn lower_body(
        &mut self,
        f: &mut FnCtx<'ctx>,
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let in_tail = std::mem::replace(&mut f.in_tail, false);
        let Some((last, init)) = body.split_last() else {
            self.write_nil(f.func, dest);
            return Ok(());
        };
        for (i, e) in init.iter().enumerate() {
            if self.drops(e) {
                continue;
            }
            self.lower_discard(f, e)?;
            if in_tail {
                self.drop_dead_after_stmt(f, e, &body[i + 1..]);
            }
        }
        f.in_tail = in_tail;
        self.lower(f, last, dest)
    }

    fn drop_dead_local(&self, f: &FnCtx<'ctx>, idx: usize) {
        if f.pod_locals.contains(&idx) {
            return;
        }
        let slot = self.local_slot(f, idx).expect("tail-scope local slot");
        if let Some(&param_i) = f.borrowed_params.get(&idx) {
            let n_param = f.func.get_nth_param(2).expect("n").into_int_value();
            self.drop_taken_arg(f, slot, n_param, param_i);
        } else {
            self.drop_and_nil_slots(f.func, &[slot]);
        }
    }

    fn drop_taken_arg(
        &self,
        f: &FnCtx<'ctx>,
        slot: PointerValue<'ctx>,
        n_param: IntValue<'ctx>,
        param: usize,
    ) {
        let take = self.param_take_flag(n_param, param);
        let drop_b = self.ctx.append_basic_block(f.func, "param_drop");
        let cont_b = self.ctx.append_basic_block(f.func, "param_cont");
        self.builder
            .build_conditional_branch(take, drop_b, cont_b)
            .expect("br");
        self.builder.position_at_end(drop_b);
        self.drop_and_nil_slots(f.func, &[slot]);
        self.builder.build_unconditional_branch(cont_b).expect("br");
        self.builder.position_at_end(cont_b);
    }

    fn drop_dead_after_stmt(&self, f: &FnCtx<'ctx>, stmt: &Expr, rest: &[Expr]) {
        if !expr_has_loop(stmt) {
            return;
        }
        for idx in f.tail_min..f.env.len() {
            if expr_reads_local(stmt, idx)
                && !expr_moves_local(stmt, idx, &f.moves)
                && !rest.iter().any(|r| expr_reads_local(r, idx))
            {
                self.drop_dead_local(f, idx);
            }
        }
    }

    fn drop_dead_after_binding(
        &self,
        f: &FnCtx<'ctx>,
        env_before: usize,
        pat: &Pattern,
        init: &Expr,
        rest_bindings: &[(Pattern, Expr)],
        body: &[Expr],
    ) {
        if !expr_has_loop(init) {
            return;
        }
        for idx in f.tail_min..env_before {
            let read_here = expr_reads_local(init, idx) || pat_reads_local(pat, idx);
            if read_here
                && !expr_moves_local(init, idx, &f.moves)
                && !rest_bindings
                    .iter()
                    .any(|(p, e)| expr_reads_local(e, idx) || pat_reads_local(p, idx))
                && !body.iter().any(|e| expr_reads_local(e, idx))
            {
                self.drop_dead_local(f, idx);
            }
        }
    }

    /// Whether a discarded statement can go unlowered: a value with no
    /// effect (`defn`'s trailing `(var name)`, a literal, a quote), or an
    /// inert metadata write ([`is_inert_meta_statement`]) in a program
    /// that never reads var metadata.
    fn drops(&self, e: &Expr) -> bool {
        drops_unit(e, self.var_meta)
    }

    fn bc_fx_call<'a>(
        &self,
        expr: &'a Expr,
    ) -> Option<(&'a clj_eval::expr::DirectCall, &'static str)> {
        let Expr::DirectNative(call) = expr else {
            return None;
        };
        (self.inline_arith && self.use_bitcode && call.var.sym.namespace() == Some("clojure.core"))
            .then(|| clj_bc::bc_fx_symbol(call.var.sym.name(), call.args.len()).map(|s| (call, s)))
            .flatten()
    }

    fn lower_discard(&mut self, f: &mut FnCtx<'ctx>, expr: &Expr) -> Result<(), Unsupported> {
        if let Expr::DirectNative(call) = expr {
            if self.try_lower_assoc_conj(f, call, None)? {
                return Ok(());
            }
            if self.try_lower_conj_bang_fx(f, call)? {
                return Ok(());
            }
            if self.try_lower_swap_fx(f, call)? {
                return Ok(());
            }
        }
        let t = self.slot(f);
        if let Some((call, sym)) = self.bc_fx_call(expr) {
            self.lower_direct_with(f, call, Some(sym), t)?;
        } else {
            self.lower(f, expr, t)?;
        }
        self.free_slots(f, &[t]);
        Ok(())
    }

    /// Lower each expression into its own slot of a fresh array.
    fn lower_args(
        &mut self,
        f: &mut FnCtx<'ctx>,
        args: &[Expr],
    ) -> Result<PointerValue<'ctx>, Unsupported> {
        let (base, elems) = self.slot_array(f, args.len());
        for (a, e) in args.iter().zip(elems) {
            self.lower(f, a, e)?;
        }
        Ok(base)
    }

    fn lower_local(
        &mut self,
        f: &FnCtx<'ctx>,
        expr: &Expr,
        idx: usize,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        // The analyzer resolves every local it emits (captures included).
        let local = f.env[idx].expect("analyzed local is visible");
        let p = self.local_slot(f, idx).expect("analyzed local is visible");
        if matches!(local, LocalRef::Cell(_) | LocalRef::CapturedCell(_)) {
            self.call("rt_n_cell_get", None, &[dest.into(), p.into()]);
        } else if is_move(f, expr) && matches!(local, LocalRef::Slot(_)) {
            self.move_v(f.func, dest, p);
        } else {
            self.clone_v(f.func, dest, p);
        }
        Ok(())
    }

    fn moved_local_slot(&self, f: &FnCtx<'ctx>, expr: &Expr) -> Option<PointerValue<'ctx>> {
        match expr {
            Expr::Local(i) if is_move(f, expr) => self.slot_of(f, *i),
            _ => None,
        }
    }

    /// The raw slot holding local `idx` (a cell local yields the cell).
    fn local_slot(&self, f: &FnCtx<'ctx>, idx: usize) -> Option<PointerValue<'ctx>> {
        match f.env.get(idx).copied().flatten()? {
            LocalRef::Slot(p) | LocalRef::Cell(p) => Some(p),
            LocalRef::Captured(i) | LocalRef::CapturedCell(i) => Some(self.elem(f.captured, i)),
        }
    }

    fn lower(
        &mut self,
        f: &mut FnCtx<'ctx>,
        expr: &Expr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let in_tail = std::mem::replace(&mut f.in_tail, false);
        match expr {
            Expr::Literal(v) | Expr::Quote(v) => self.lower_const(f.func, v, dest),
            Expr::Local(i) => self.lower_local(f, expr, *i, dest),
            Expr::Global(var) => {
                let k = self.var_of(var);
                match self.stable_of(var) {
                    Some(sr) => self.clone_stable(f, sr, k, dest),
                    None => self.emit_deref(f.func, dest, k),
                }
                Ok(())
            }
            Expr::VarRef(var) => {
                let k = self.var_of(var);
                self.call("rt_n_varref", None, &[dest.into(), self.u64c(k)]);
                Ok(())
            }
            Expr::If { test, then, els } => self.lower_if(f, test, then, els, in_tail, dest),
            Expr::Do(body) => {
                f.in_tail = in_tail;
                self.lower_body(f, body, dest)
            }
            Expr::Let { bindings, body } => self.lower_let(f, bindings, body, in_tail, dest),
            Expr::Loop { bindings, body } => self.lower_loop(f, bindings, body, dest),
            Expr::Recur(args) => self.lower_recur(f, args),
            Expr::Invoke { head, args, .. } => self.lower_invoke(f, head, args, dest),
            Expr::DirectNative(call) => self.lower_direct(f, call, dest),
            other => self.lower_form(f, other, dest),
        }
    }

    /// Lower literals/collections, fns, defs, and control-flow forms
    /// off the hot scalar/call path.
    fn lower_form(
        &mut self,
        f: &mut FnCtx<'ctx>,
        expr: &Expr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        match expr {
            Expr::VecLit(items, meta) => {
                self.lower_coll(f, "rt_n_vec_lit", items, meta.as_ref(), dest, false)
            }
            Expr::SetLit(items, meta) => {
                self.lower_coll(f, "rt_n_set_lit", items, meta.as_ref(), dest, true)
            }
            Expr::MapLit(pairs, meta) => self.lower_map_lit(f, pairs, meta.as_ref(), dest),
            Expr::Fn(fun) => {
                let base = f.env.len();
                self.make_closure(f, fun, base, dest)
            }
            Expr::LetFn { fns, body } => self.lower_letfn(f, fns, body, dest),
            Expr::Def(d) => self.lower_def(
                f,
                &d.sym,
                d.doc.as_deref(),
                d.init.as_deref(),
                d.meta.as_deref(),
                d.span,
                dest,
            ),
            Expr::Throw(e) => self.lower_throw(f, e, dest),
            Expr::NewThrowable { class, message } => {
                let c = self.constant(Const::Str(class.jvm_name().to_owned()));
                let m = self.constant(Const::Str(message.clone()));
                self.call(
                    "rt_n_new_throwable",
                    None,
                    &[dest.into(), self.u64c(c), self.u64c(m)],
                );
                Ok(())
            }
            Expr::Try(t) => self.lower_try(f, &t.body, &t.catches, &t.finally_body, dest),
            Expr::Set { var, val } => self.lower_set(f, var, val, dest),
            Expr::CaseStar(c) => self.lower_case(
                f, &c.expr, c.shift, c.mask, &c.default, &c.cases, &c.skip, c.test, dest,
            ),
            other => self.lower_scope_form(f, other, dest),
        }
    }

    fn lower_throw(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &Expr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let _ = dest;
        let t = self.slot(f);
        self.lower(f, e, t)?;
        self.call("rt_n_throw", Some(self.i32t), &[t.into()]);
        self.builder.build_unconditional_branch(f.fail).expect("br");
        self.dead_end(f);
        Ok(())
    }

    fn lower_set(
        &mut self,
        f: &mut FnCtx<'ctx>,
        var: &clj_value::Var,
        val: &Expr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let k = self.var_of(var);
        let t = self.slot(f);
        self.lower(f, val, t)?;
        let st = self
            .call(
                "rt_n_set_var",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), t.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    /// Lower dynamic-binding, namespace, and runtime-wrapper forms.
    fn lower_scope_form(
        &mut self,
        f: &mut FnCtx<'ctx>,
        expr: &Expr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        match expr {
            Expr::Binding { pairs, body } => self.lower_binding(f, pairs, body, dest),
            Expr::Declare { syms, span } => self.lower_declare(syms, *span, dest),
            Expr::Ns(n) => self.lower_ns(
                f,
                &n.name,
                n.doc.as_deref(),
                n.attr.as_ref(),
                &n.clauses,
                dest,
            ),
            Expr::WithRedefs { pairs, body } => self.lower_with_redefs(f, pairs, body, dest),
            Expr::WithBindings { map, body } => self.lower_with_bindings(f, map, body, dest),
            Expr::Time { expr } => {
                let b = self.slot(f);
                self.body_closure(f, 0, std::slice::from_ref(expr.as_ref()), b)?;
                let st = self
                    .call("rt_n_time", Some(self.i32t), &[dest.into(), b.into()])
                    .expect("st");
                self.check(f, st);
                Ok(())
            }
            Expr::WithOutStr { out, body } => self.lower_with_out_str(f, out, body, dest),
            Expr::WithInStr { input, s, body } => self.lower_with_in_str(f, input, s, body, dest),
            Expr::Locking { lockee, body } => self.lower_locking(f, lockee, body, dest),
            Expr::Sync { body } | Expr::Io { body } => {
                let io = u64::from(matches!(expr, Expr::Io { .. }));
                let b = self.slot(f);
                self.body_closure(f, 0, body, b)?;
                let st = self
                    .call(
                        "rt_n_sync",
                        Some(self.i32t),
                        &[dest.into(), self.i8t.const_int(io, false).into(), b.into()],
                    )
                    .expect("st");
                self.check(f, st);
                Ok(())
            }
            other => self.lower_tail_form(f, other, dest),
        }
    }

    fn lower_declare(
        &mut self,
        syms: &[Symbol],
        span: clj_reader::Span,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let v = Value::Vector(Vector::from_vec(
            syms.iter().cloned().map(Value::Symbol).collect(),
        ));
        let k = self.value_const(&v)?;
        self.call(
            "rt_n_declare",
            None,
            &[
                dest.into(),
                self.u64c(k),
                self.i32t.const_int(u64::from(span.line), false).into(),
                self.i32t.const_int(u64::from(span.col), false).into(),
            ],
        );
        Ok(())
    }

    fn lower_ns(
        &mut self,
        f: &mut FnCtx<'ctx>,
        name: &str,
        doc: Option<&str>,
        attr: Option<&Map>,
        clauses: &[NsClause],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if self.lite {
            let np = self.str_ptr(name);
            self.call("rt_n_ns_lite", None, &[dest.into(), np.into()]);
            return Ok(());
        }
        let v = ns_desc(name, doc, attr, clauses);
        let k = self.value_const(&v)?;
        let st = self
            .call("rt_n_ns", Some(self.i32t), &[dest.into(), self.u64c(k)])
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    fn lower_with_redefs(
        &mut self,
        f: &mut FnCtx<'ctx>,
        pairs: &[(clj_value::Var, Expr)],
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let exprs: Vec<Expr> = pairs.iter().map(|(_, e)| e.clone()).collect();
        let vals = self.lower_args(f, &exprs)?;
        let ks: Vec<u64> = pairs.iter().map(|(v, _)| self.var_of(v)).collect();
        let karr = self.u64_array(&ks);
        let b = self.slot(f);
        self.body_closure(f, 0, body, b)?;
        let vref = self.slots_ref(f, vals, pairs.len());
        let st = self
            .call(
                "rt_n_with_redefs",
                Some(self.i32t),
                &[dest.into(), karr.into(), vref.into(), b.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    fn lower_with_bindings(
        &mut self,
        f: &mut FnCtx<'ctx>,
        map: &Expr,
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let m = self.slot(f);
        self.lower(f, map, m)?;
        let b = self.slot(f);
        self.body_closure(f, 0, body, b)?;
        let st = self
            .call(
                "rt_n_with_bindings",
                Some(self.i32t),
                &[dest.into(), m.into(), b.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    fn lower_with_out_str(
        &mut self,
        f: &mut FnCtx<'ctx>,
        out: &Symbol,
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        // The Lite boot installs the stream var a program declares.
        self.var("clojure.core", "*out*");
        let k = self.value_const(&Value::Symbol(out.clone()))?;
        let b = self.slot(f);
        self.body_closure(f, 0, body, b)?;
        let st = self
            .call(
                "rt_n_with_out_str",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), b.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    fn lower_with_in_str(
        &mut self,
        f: &mut FnCtx<'ctx>,
        input: &Symbol,
        s: &Expr,
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        self.var("clojure.core", "*in*");
        let k = self.value_const(&Value::Symbol(input.clone()))?;
        let sv = self.slot(f);
        self.lower(f, s, sv)?;
        let b = self.slot(f);
        self.body_closure(f, 0, body, b)?;
        let st = self
            .call(
                "rt_n_with_in_str",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), sv.into(), b.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    fn lower_locking(
        &mut self,
        f: &mut FnCtx<'ctx>,
        lockee: &Expr,
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let t = self.slot(f);
        self.lower(f, lockee, t)?;
        let b = self.slot(f);
        self.body_closure(f, 0, body, b)?;
        let st = self
            .call(
                "rt_n_locking",
                Some(self.i32t),
                &[dest.into(), t.into(), b.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    /// Lower lazy-seq, delay, bound-fn, defmacro, and assert forms.
    fn lower_tail_form(
        &mut self,
        f: &mut FnCtx<'ctx>,
        expr: &Expr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        match expr {
            Expr::LazySeqStar { body } => self.wrap_body(f, 0, "clojure.core/fn", body, dest),
            Expr::DelayStar { display, body } => self.wrap_body(f, 1, display, body, dest),
            Expr::BoundFn(b) => self.lower_bound_fn(f, b.name.as_deref(), &b.fun, dest),
            Expr::DefMacro(d) => self.lower_defmacro(
                f,
                &d.sym,
                d.doc.as_deref(),
                d.attr.as_ref(),
                &d.arglists,
                &d.fun,
                d.span,
                dest,
            ),
            Expr::Assert {
                test,
                message,
                form,
            } => self.lower_assert(f, test, message.as_deref(), form, dest),
            _ => unreachable!("lower_tail_form partition"),
        }
    }

    fn lower_bound_fn(
        &mut self,
        f: &mut FnCtx<'ctx>,
        name: Option<&str>,
        fun: &FunExpr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let depth = f.env.len();
        let cell = name.map(|_| {
            let c = self.slot(f);
            self.call("rt_n_cell_new", None, &[c.into()]);
            f.env.push(Some(LocalRef::Cell(c)));
            c
        });
        let t = self.slot(f);
        let base = f.env.len();
        self.make_closure(f, fun, base, t)?;
        self.call(
            "rt_n_wrap_fn",
            None,
            &[dest.into(), self.i8t.const_int(2, false).into(), t.into()],
        );
        if let Some(c) = cell {
            self.call("rt_n_cell_set", None, &[c.into(), dest.into()]);
        }
        f.env.truncate(depth);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_defmacro(
        &mut self,
        f: &mut FnCtx<'ctx>,
        sym: &Symbol,
        doc: Option<&str>,
        attr: Option<&Map>,
        arglists: &[Value],
        fun: &FunExpr,
        span: clj_reader::Span,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let desc = Value::Vector(Vector::from_vec(vec![
            Value::Symbol(sym.clone()),
            doc.map_or(Value::Nil, |d| Value::Str(std::sync::Arc::from(d))),
            attr.cloned().map_or(Value::Nil, Value::Map),
            Value::Vector(Vector::from_vec(arglists.to_vec())),
            Value::Int(i64::from(span.line)),
            Value::Int(i64::from(span.col)),
        ]));
        let k = self.value_const(&desc)?;
        let t = self.slot(f);
        let base = f.env.len();
        self.make_closure(f, fun, base, t)?;
        let st = self
            .call(
                "rt_n_defmacro",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), t.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    fn lower_assert(
        &mut self,
        f: &mut FnCtx<'ctx>,
        test: &Expr,
        message: Option<&Expr>,
        form: &str,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let t = self.slot(f);
        self.lower(f, test, t)?;
        let ok = self.truthy(t);
        let fail_b = self.ctx.append_basic_block(f.func, "assert_fail");
        let pass_b = self.ctx.append_basic_block(f.func, "assert_pass");
        self.builder
            .build_conditional_branch(ok, pass_b, fail_b)
            .expect("br");
        self.builder.position_at_end(fail_b);
        let msg = match message {
            Some(m) => {
                let ms = self.slot(f);
                self.lower(f, m, ms)?;
                ms
            }
            None => self.ptr.const_null(),
        };
        let fk = self.constant(Const::Str(form.to_owned()));
        self.call(
            "rt_n_assert_fail",
            Some(self.i32t),
            &[msg.into(), self.u64c(fk)],
        );
        self.builder.build_unconditional_branch(f.fail).expect("br");
        self.builder.position_at_end(pass_b);
        self.write_nil(f.func, dest);
        Ok(())
    }

    /// A `let`: each init lowered into its slot; a symbol binding
    /// takes over the init's slot (no copy), while a destructuring
    /// pattern binds out of it. Bound values release at scope end.
    fn lower_let(
        &mut self,
        f: &mut FnCtx<'ctx>,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
        in_tail: bool,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let depth = f.env.len();
        let let_depth = f.let_slots.len();
        let saved_tail_min = f.tail_min;
        if !in_tail {
            f.tail_min = depth;
        }
        let mut bound = Vec::new();
        self.lower_let_bindings(f, bindings, body, &mut bound)?;
        f.let_slots.extend_from_slice(&bound);
        f.in_tail = true;
        self.lower_body(f, body, dest)?;
        f.tail_min = saved_tail_min;
        f.let_slots.truncate(let_depth);
        f.env.truncate(depth);
        f.pod_locals.retain(|&i| i < depth);
        // Release let-bound values at scope end (RSS parity).
        self.free_slots(f, &bound);
        Ok(())
    }

    fn lower_let_bindings(
        &mut self,
        f: &mut FnCtx<'ctx>,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
        bound: &mut Vec<PointerValue<'ctx>>,
    ) -> Result<(), Unsupported> {
        let mut i = 0;
        while i < bindings.len() {
            let group = &bindings[i..];
            let consumed = match self.lower_fused_let_group(f, group, body, bound)? {
                Some(consumed) => consumed,
                None => {
                    self.lower_let_binding(f, group, body, bound)?;
                    1
                }
            };
            i += consumed;
        }
        Ok(())
    }

    /// Lower the bindings at the head of `group` as one fused unit: three
    /// dot-product reductions, or a `get-in` pair. Returns how many bindings
    /// it consumed, or `None` when neither applies.
    fn lower_fused_let_group(
        &mut self,
        f: &mut FnCtx<'ctx>,
        group: &[(Pattern, Expr)],
        body: &[Expr],
        bound: &mut Vec<PointerValue<'ctx>>,
    ) -> Result<Option<usize>, Unsupported> {
        // Both fusions call bitcode helpers and bypass the core var roots.
        // MCJIT links no helpers; rebinding needs the original calls in order.
        if !self.use_bitcode || !self.inline_arith {
            return Ok(None);
        }
        if let Some(consumed) = self.lower_dot3_let_group(f, group, body, bound)? {
            return Ok(Some(consumed));
        }
        self.lower_get_in2_let_pair(f, group, body, bound)
    }

    /// Three adjacent symbol bindings whose inits are dot-product reductions,
    /// lowered as one group. Returns 3 when fused; otherwise frees the slots
    /// it reserved and returns `None`.
    fn lower_dot3_let_group(
        &mut self,
        f: &mut FnCtx<'ctx>,
        group: &[(Pattern, Expr)],
        body: &[Expr],
        bound: &mut Vec<PointerValue<'ctx>>,
    ) -> Result<Option<usize>, Unsupported> {
        let [
            (first, first_init),
            (second, second_init),
            (third, third_init),
            ..,
        ] = group
        else {
            return Ok(None);
        };
        if !matches!(first, Pattern::Symbol(_))
            || !matches!(second, Pattern::Symbol(_))
            || !matches!(third, Pattern::Symbol(_))
        {
            return Ok(None);
        }
        let dests = [self.slot(f), self.slot(f), self.slot(f)];
        let fused =
            self.try_lower_dot3_reduce_group(f, [first_init, second_init, third_init], dests)?;
        if !fused {
            self.free_slots(f, &dests);
            return Ok(None);
        }
        for (offset, dest) in dests.into_iter().enumerate() {
            let env_before = f.env.len();
            let (pat, init) = &group[offset];
            self.bind_owned_slot(f, pat, dest, bound)?;
            self.drop_dead_after_binding(f, env_before, pat, init, &group[offset + 1..], body);
        }
        Ok(Some(3))
    }

    /// `(a (get-in m [r c1]))` and `(b (get-in m [r c2]))` lowered as one
    /// paired read, when both bindings are symbols and the inits fuse.
    /// Returns 2 when it consumed both bindings, `None` otherwise.
    fn lower_get_in2_let_pair(
        &mut self,
        f: &mut FnCtx<'ctx>,
        group: &[(Pattern, Expr)],
        body: &[Expr],
        bound: &mut Vec<PointerValue<'ctx>>,
    ) -> Result<Option<usize>, Unsupported> {
        let [(first, init), (second, second_init), ..] = group else {
            return Ok(None);
        };
        if !matches!(first, Pattern::Symbol(_)) || !matches!(second, Pattern::Symbol(_)) {
            return Ok(None);
        }
        let Some(parts) = get_in2_pair_args(f, init, second_init) else {
            return Ok(None);
        };
        let env_before = f.env.len();
        let first_slot = self.slot(f);
        let second_slot = self.slot(f);
        self.lower_get_in2_pair(f, parts, init, second_init, first_slot, second_slot)?;
        self.bind_owned_slot(f, first, first_slot, bound)?;
        self.drop_dead_after_binding(f, env_before, first, init, &group[1..], body);

        let env_before = f.env.len();
        self.bind_owned_slot(f, second, second_slot, bound)?;
        self.drop_dead_after_binding(f, env_before, second, second_init, &group[2..], body);
        Ok(Some(2))
    }

    /// Lower the single binding at the head of `group`: a destructuring vector
    /// pattern, or one value.
    fn lower_let_binding(
        &mut self,
        f: &mut FnCtx<'ctx>,
        group: &[(Pattern, Expr)],
        body: &[Expr],
        bound: &mut Vec<PointerValue<'ctx>>,
    ) -> Result<(), Unsupported> {
        let (pat, init) = &group[0];
        let env_before = f.env.len();
        if let Pattern::Vec(vp) = pat
            && vp.rest.is_none()
            && vp.as_sym.is_none()
            && !vp.fixed.is_empty()
            && self.has_destr_vec(f, init, vp.fixed.len(), 0)
        {
            let dests: Vec<PointerValue<'ctx>> =
                (0..vp.fixed.len()).map(|_| self.slot(f)).collect();
            self.lower_vec_destructure(f, init, &dests)?;
            for (sub, d) in vp.fixed.iter().zip(dests) {
                self.bind_owned_slot(f, sub, d, bound)?;
            }
        } else {
            let t = self.slot(f);
            self.lower(f, init, t)?;
            self.bind_owned_slot(f, pat, t, bound)?;
            if matches!(pat, Pattern::Symbol(_)) && is_pod_expr(init) {
                f.pod_locals.insert(env_before);
            }
        }
        self.drop_dead_after_binding(f, env_before, pat, init, &group[1..], body);
        Ok(())
    }

    fn has_destr_vec(&self, f: &FnCtx<'ctx>, e: &Expr, n: usize, depth: usize) -> bool {
        match e {
            Expr::VecLit(elems, None) => elems.len() == n,
            Expr::If { then, els, .. } => {
                self.has_destr_vec(f, then, n, depth) || self.has_destr_vec(f, els, n, depth)
            }
            Expr::Let { body, .. } | Expr::Do(body) => body
                .last()
                .is_some_and(|last| self.has_destr_vec(f, last, n, depth)),
            Expr::Loop { body, .. } => body
                .last()
                .is_some_and(|last| self.has_destr_vec(f, last, n, depth)),
            Expr::Invoke { head, args, .. } if f.inline_depth + depth < INLINE_MAX_DEPTH => self
                .inline_callee(f, head, args.len(), INLINE_DESTR_MAX_NODES)
                .is_some_and(|arity| {
                    arity
                        .body
                        .last()
                        .is_some_and(|last| self.has_destr_vec(f, last, n, depth + 1))
                }),
            _ => false,
        }
    }

    fn lower_and_unpack(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &Expr,
        dests: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        let t = self.slot(f);
        self.lower(f, e, t)?;
        for (i, &d) in dests.iter().enumerate() {
            self.emit_nth_nil(f, d, t, i);
        }
        self.free_slots(f, &[t]);
        Ok(())
    }

    fn lower_body_destructure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        body: &[Expr],
        dests: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        let in_tail = std::mem::replace(&mut f.in_tail, false);
        let (last, rest) = body.split_last().expect("non-empty body");
        for (i, e) in rest.iter().enumerate() {
            let t = self.slot(f);
            self.lower(f, e, t)?;
            self.free_slots(f, &[t]);
            if in_tail {
                self.drop_dead_after_stmt(f, e, &body[i + 1..]);
            }
        }
        f.in_tail = in_tail;
        self.lower_vec_destructure(f, last, dests)
    }

    fn lower_vec_destructure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &Expr,
        dests: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        let in_tail = std::mem::replace(&mut f.in_tail, false);
        match e {
            Expr::VecLit(elems, None) if elems.len() == dests.len() => {
                for (elem, &d) in elems.iter().zip(dests) {
                    self.lower(f, elem, d)?;
                }
                Ok(())
            }
            Expr::If { test, then, els } => {
                self.lower_if_destructure(f, test, then, els, in_tail, dests)
            }
            Expr::Let { bindings, body } if !body.is_empty() => {
                self.lower_let_destructure(f, bindings, body, in_tail, dests)
            }
            Expr::Do(forms) if !forms.is_empty() => {
                f.in_tail = in_tail;
                self.lower_body_destructure(f, forms, dests)
            }
            Expr::Loop { bindings, body } if !body.is_empty() => {
                self.lower_loop_destructure(f, bindings, body, dests)
            }
            Expr::Recur(args) => self.lower_recur(f, args),
            Expr::Invoke { head, args, .. } => {
                self.lower_invoke_destructure(f, e, head, args, dests)
            }
            _ => self.lower_and_unpack(f, e, dests),
        }
    }

    fn lower_invoke_destructure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &Expr,
        head: &Expr,
        args: &[Expr],
        dests: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        if let Some(arity) = self.inline_callee(f, head, args.len(), INLINE_DESTR_MAX_NODES)
            && arity
                .body
                .last()
                .is_some_and(|last| self.has_destr_vec(f, last, dests.len(), 1))
        {
            return self.inline_callee_into(f, &arity, args, InlineDest::Destructure(dests));
        }
        self.lower_and_unpack(f, e, dests)
    }

    fn lower_if_destructure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        test: &Expr,
        then: &Expr,
        els: &Expr,
        in_tail: bool,
        dests: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        let then_b = self.ctx.append_basic_block(f.func, "then");
        let else_b = self.ctx.append_basic_block(f.func, "else");
        let merge = self.ctx.append_basic_block(f.func, "merge");
        self.lower_cond(f, test, then_b, else_b)?;
        self.builder.position_at_end(then_b);
        f.in_tail = in_tail;
        self.lower_vec_destructure(f, then, dests)?;
        self.builder.build_unconditional_branch(merge).expect("br");
        self.builder.position_at_end(else_b);
        f.in_tail = in_tail;
        self.lower_vec_destructure(f, els, dests)?;
        self.builder.build_unconditional_branch(merge).expect("br");
        self.builder.position_at_end(merge);
        Ok(())
    }

    fn lower_let_destructure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
        in_tail: bool,
        dests: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        let depth = f.env.len();
        let let_depth = f.let_slots.len();
        let saved_tail_min = f.tail_min;
        if !in_tail {
            f.tail_min = depth;
        }
        let mut bound = Vec::new();
        self.lower_let_bindings(f, bindings, body, &mut bound)?;
        f.let_slots.extend_from_slice(&bound);
        f.in_tail = true;
        self.lower_body_destructure(f, body, dests)?;
        f.tail_min = saved_tail_min;
        f.let_slots.truncate(let_depth);
        f.env.truncate(depth);
        f.pod_locals.retain(|&i| i < depth);
        self.free_slots(f, &bound);
        Ok(())
    }

    fn lower_loop_destructure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
        dests: &[PointerValue<'ctx>],
    ) -> Result<(), Unsupported> {
        let t = self.slot(f);
        if self.try_lower_scalar_loop(f, bindings, body, t)? {
            for (i, &d) in dests.iter().enumerate() {
                self.emit_nth_nil(f, d, t, i);
            }
            self.free_slots(f, &[t]);
            return Ok(());
        }
        self.free_slots(f, &[t]);
        let depth = f.env.len();
        let mut bound = Vec::new();
        let mut targets = Vec::new();
        for (pat, init) in bindings {
            let s = self.slot(f);
            self.lower(f, init, s)?;
            let before = bound.len();
            self.bind_owned_slot(f, pat, s, &mut bound)?;
            targets.push((pat.clone(), bound[before..].to_vec()));
        }
        let header = self.ctx.append_basic_block(f.func, "loop");
        self.builder.build_unconditional_branch(header).expect("br");
        self.builder.position_at_end(header);
        f.recur.push(RecurTarget {
            header,
            let_depth: f.let_slots.len(),
            patterns: targets,
        });
        let result = self.lower_body_destructure(f, body, dests);
        f.recur.pop();
        f.env.truncate(depth);
        result?;
        self.free_slots(f, &bound);
        Ok(())
    }

    /// Look up a small, non-recursive stable `defn` arity eligible to inline
    /// into the current function (#271 Slice 5p).
    fn inline_callee(
        &self,
        f: &FnCtx<'ctx>,
        head: &Expr,
        argc: usize,
        max_nodes: usize,
    ) -> Option<Arity> {
        if !self.inline_arith
            || f.inline_depth >= INLINE_MAX_DEPTH
            || f.inlined_count >= INLINE_MAX_PER_FN
        {
            return None;
        }
        let Expr::Global(var) = head else { return None };
        let sr = self.stable_of(var)?;
        if self.unit < sr.unit {
            return None;
        }
        let key = (
            var.sym.namespace().unwrap_or("user").to_owned(),
            var.sym.name().to_owned(),
        );
        let arities = self.callees.get(&key)?;
        let arity = arities
            .iter()
            .find(|a| a.rest.is_none() && a.fixed.len() == argc)?;
        if self_recurs(&arity.body) || !self.inline_pats_ok(&arity.fixed) {
            return None;
        }
        let mut budget = max_nodes;
        if !self.inline_exprs_ok(&arity.body, sr.unit, &mut budget) {
            return None;
        }
        Some(arity.clone())
    }

    fn inline_pats_ok(&self, pats: &[Pattern]) -> bool {
        pats.iter().all(|p| match p {
            Pattern::Symbol(_) => true,
            Pattern::Vec(vp) => self.inline_pats_ok(&vp.fixed),
            Pattern::Map(mp) => mp.or.is_empty(),
        })
    }

    fn inline_exprs_ok(&self, exprs: &[Expr], callee_unit: usize, budget: &mut usize) -> bool {
        exprs
            .iter()
            .all(|e| self.inline_expr_ok(e, callee_unit, budget))
    }

    fn inline_binds_ok(
        &self,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
        callee_unit: usize,
        budget: &mut usize,
    ) -> bool {
        bindings.iter().all(|(pat, init)| {
            self.inline_pats_ok(std::slice::from_ref(pat))
                && self.inline_expr_ok(init, callee_unit, budget)
        }) && self.inline_exprs_ok(body, callee_unit, budget)
    }

    fn inline_expr_ok(&self, e: &Expr, callee_unit: usize, budget: &mut usize) -> bool {
        if *budget == 0 {
            return false;
        }
        *budget -= 1;
        match e {
            Expr::Literal(_) | Expr::Local(_) | Expr::Quote(_) => true,
            Expr::Global(var) => {
                let key = (
                    var.sym.namespace().unwrap_or("user").to_owned(),
                    var.sym.name().to_owned(),
                );
                !self.direct.contains_key(&key)
                    || self.stable_of(var).is_some_and(|sr| sr.unit < callee_unit)
            }
            Expr::Do(xs) | Expr::Recur(xs) => self.inline_exprs_ok(xs, callee_unit, budget),
            Expr::DirectNative(call) => self.inline_exprs_ok(&call.args, callee_unit, budget),
            Expr::Invoke { head, args, .. } => {
                self.inline_expr_ok(head, callee_unit, budget)
                    && self.inline_exprs_ok(args, callee_unit, budget)
            }
            _ => self.inline_compound_ok(e, callee_unit, budget),
        }
    }

    fn inline_compound_ok(&self, e: &Expr, callee_unit: usize, budget: &mut usize) -> bool {
        match e {
            Expr::VecLit(xs, m) | Expr::SetLit(xs, m) => {
                !xs.is_empty() && m.is_none() && self.inline_exprs_ok(xs, callee_unit, budget)
            }
            Expr::MapLit(ps, m) => {
                !ps.is_empty()
                    && m.is_none()
                    && ps.iter().all(|(k, v)| {
                        self.inline_expr_ok(k, callee_unit, budget)
                            && self.inline_expr_ok(v, callee_unit, budget)
                    })
            }
            Expr::If { test, then, els } => {
                self.inline_expr_ok(test, callee_unit, budget)
                    && self.inline_expr_ok(then, callee_unit, budget)
                    && self.inline_expr_ok(els, callee_unit, budget)
            }
            Expr::Let { bindings, body } => {
                self.inline_binds_ok(bindings, body, callee_unit, budget)
            }
            Expr::Loop { bindings, body } => {
                self.inline_binds_ok(bindings, body, callee_unit, budget)
            }
            _ => false,
        }
    }

    fn inline_callee_into(
        &mut self,
        f: &mut FnCtx<'ctx>,
        arity: &Arity,
        args: &[Expr],
        target: InlineDest<'_, 'ctx>,
    ) -> Result<(), Unsupported> {
        let mut eval_args: Vec<(bool, PointerValue<'ctx>)> = Vec::with_capacity(args.len());
        for (i, (pat, a)) in arity.fixed.iter().zip(args).enumerate() {
            let borrowed = match (pat, a) {
                (Pattern::Symbol(_), Expr::Local(idx)) if !is_move(f, a) => {
                    self.borrowable_before(f, *idx, &args[i + 1..])
                }
                _ => None,
            };
            if let Some(p) = borrowed {
                eval_args.push((false, p));
            } else {
                let s = self.slot(f);
                self.lower(f, a, s)?;
                eval_args.push((true, s));
            }
        }
        let saved_env = std::mem::take(&mut f.env);
        let saved_recur = std::mem::take(&mut f.recur);
        let saved_moves = std::mem::take(&mut f.moves);
        let saved_borrowed = std::mem::take(&mut f.borrowed_params);
        let saved_pods = std::mem::take(&mut f.pod_locals);
        let saved_tail_min = std::mem::replace(&mut f.tail_min, usize::MAX);
        let saved_in_tail = std::mem::replace(&mut f.in_tail, false);
        let saved_captured = f.captured;
        let let_depth = f.let_slots.len();
        f.captured = self.ptr.const_null();
        f.inline_depth += 1;
        f.inlined_count += 1;

        let mut owned_slots = Vec::new();
        let res = self.inline_callee_body(f, arity, eval_args, target, &mut owned_slots);

        f.inline_depth -= 1;
        f.let_slots.truncate(let_depth);
        f.env = saved_env;
        f.recur = saved_recur;
        f.moves = saved_moves;
        f.borrowed_params = saved_borrowed;
        f.pod_locals = saved_pods;
        f.tail_min = saved_tail_min;
        f.in_tail = saved_in_tail;
        f.captured = saved_captured;
        res?;
        self.free_slots(f, &owned_slots);
        Ok(())
    }

    fn inline_callee_body(
        &mut self,
        f: &mut FnCtx<'ctx>,
        arity: &Arity,
        eval_args: Vec<(bool, PointerValue<'ctx>)>,
        target: InlineDest<'_, 'ctx>,
        owned_slots: &mut Vec<PointerValue<'ctx>>,
    ) -> Result<(), Unsupported> {
        let mut owned_indices = Vec::new();
        for (pat, (owned, slot)) in arity.fixed.iter().zip(eval_args) {
            if owned {
                let start = f.env.len();
                self.bind_owned_slot(f, pat, slot, owned_slots)?;
                owned_indices.extend(start..f.env.len());
            } else {
                f.env.push(Some(LocalRef::Slot(slot)));
            }
        }
        f.let_slots.extend_from_slice(owned_slots);
        f.moves = collect_body_moves(&arity.body, 0, &f.env, &owned_indices);
        match target {
            InlineDest::Single(dest) => self.lower_body(f, &arity.body, dest),
            InlineDest::Destructure(dests) => self.lower_body_destructure(f, &arity.body, dests),
        }
    }

    /// A body compiled as a zero-arg fn named `display`, wrapped by
    /// the runtime (`kind`: 0 `lazy-seq`, 1 `delay`).
    fn wrap_body(
        &mut self,
        f: &mut FnCtx<'ctx>,
        kind: u64,
        display: &str,
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let fun = FunExpr {
            display: display.to_owned(),
            arities: std::sync::Arc::from([Arity {
                fixed: Vec::new(),
                rest: None,
                body: body.to_vec(),
            }]),
        };
        let t = self.slot(f);
        let base = f.env.len();
        self.make_closure(f, &fun, base, t)?;
        self.call(
            "rt_n_wrap_fn",
            None,
            &[
                dest.into(),
                self.i8t.const_int(kind, false).into(),
                t.into(),
            ],
        );
        Ok(())
    }

    /// The direct-call target of `(head args…)` with `n` args: var
    /// index, fn index, and the fixed arity's code.
    fn direct_target(
        &self,
        head: &Expr,
        n: usize,
    ) -> Option<(clj_value::Var, usize, FunctionValue<'ctx>)> {
        let Expr::Global(var) = head else { return None };
        let key = (
            var.sym.namespace().unwrap_or("user").to_owned(),
            var.sym.name().to_owned(),
        );
        let (k, arities) = self.direct.get(&key)?;
        let code = arities
            .iter()
            .find(|(fixed, variadic, _)| !variadic && *fixed == n)?
            .2;
        Some((var.clone(), *k, code))
    }

    /// Invoke lowering: handles pure `clojure.string` `require` forms in
    /// `BootMode::Lite`, guarded direct calls of compiled `defn`s, and general
    /// dynamic invocations.
    fn lower_invoke(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if self.direct_target(head, args.len()).is_some() {
            return self.lower_direct_invoke(f, head, args, dest);
        }
        if self.try_lower_static(f, head, args, dest)?
            || self.try_lower_kw_invoke(f, head, args, dest)?
            || self.try_lower_stable_lookup(f, head, args, dest)?
            || self.try_lower_deque_member(f, head, args, dest)?
        {
            return Ok(());
        }
        self.lower_value_invoke(f, head, args, dest)
    }

    /// A literal deque member over local operands, in a Lite program
    /// where the core method dispatcher cannot be rebound.
    fn try_lower_deque_member(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if !self.lite {
            return Ok(false);
        }
        let Some((member, operands)) = deque_member_call(head, args) else {
            return Ok(false);
        };
        let refs: Option<Vec<_>> = operands
            .iter()
            .map(|(local, _)| self.slot_of(f, *local).filter(|p| *p != dest))
            .collect();
        let Some(refs) = refs else {
            return Ok(false);
        };
        let target = refs[0];
        let arg = refs.get(1).copied().unwrap_or(target);
        let hit = self
            .call(
                "rt_n_try_deque",
                Some(self.i8t),
                &[
                    dest.into(),
                    self.i8t.const_int(u64::from(member), false).into(),
                    target.into(),
                    arg.into(),
                ],
            )
            .expect("deque hit");
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "deque_hit")
            .expect("cmp");
        let fast = self.ctx.append_basic_block(f.func, "deque_fast");
        let fallback = self.ctx.append_basic_block(f.func, "deque_fallback");
        let done = self.ctx.append_basic_block(f.func, "deque_done");
        self.builder
            .build_conditional_branch(ok, fast, fallback)
            .expect("br");
        self.builder.position_at_end(fast);
        let moved: Vec<_> = refs
            .into_iter()
            .zip(operands)
            .filter_map(|(p, (_, expr))| is_move(f, expr).then_some(p))
            .collect();
        self.drop_and_nil_slots(f.func, &moved);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(fallback);
        self.lower_value_invoke(f, head, args, dest)?;
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        Ok(true)
    }

    /// `dest = (head args…)` through [`emit_value_call`](Self::emit_value_call).
    /// As a `defn`'s direct call does, plain locals ride in place: a local
    /// head is called where it lives, and local args are bitwise aliases in
    /// the argument array (the callee only reads its args), cleared after
    /// the call; a local an arg's last use moves drops after it (#271).
    fn lower_value_invoke(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let mut temps = Vec::new();
        let mut moved = Vec::new();
        let local_head = match head {
            Expr::Local(idx) => self.borrowable_before(f, *idx, args),
            _ => None,
        };
        let h = match local_head {
            Some(p) => {
                if is_move(f, head) {
                    moved.push(p);
                }
                p
            }
            None => {
                let h = self.slot(f);
                self.lower(f, head, h)?;
                temps.push(h);
                h
            }
        };
        let (arr, elems) = self.slot_array(f, args.len());
        let mut aliases = Vec::new();
        let mut take_bits = 0u64;
        for (i, (a, e)) in args.iter().zip(&elems).enumerate() {
            let local = match a {
                Expr::Local(idx) if !is_move(f, a) => {
                    self.borrowable_before(f, *idx, &args[i + 1..])
                }
                _ => None,
            };
            if let Some(p) = local {
                self.copy_bits(*e, p);
                aliases.push(*e);
            } else {
                self.lower(f, a, *e)?;
                temps.push(*e);
                take_bits |= clj_eval::native_abi::single_take_arg_bit(i);
            }
        }
        let st = self.emit_value_call(f, h, arr, args.len(), take_bits, dest);
        self.clear_aliases(&aliases);
        self.check(f, st);
        self.drop_and_nil_slots(f.func, &temps);
        self.drop_and_nil_slots(f.func, &moved);
        if !elems.is_empty() {
            f.free_arrays
                .entry(elems.len())
                .or_default()
                .push((arr, elems));
        }
        Ok(())
    }

    /// `dest = (h args…)` for a callee known only at run time (#271): a
    /// compiled closure of exactly this arity runs its code directly, as
    /// a `defn`'s direct call does (`rt_n_enter_closure` checks the callee
    /// and the call depth; `rt_n_leave` closes the call), and any other
    /// callee goes through `rt_n_invoke`. Answers the call's status.
    fn emit_value_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        h: PointerValue<'ctx>,
        arr: PointerValue<'ctx>,
        argc: usize,
        take_bits: u64,
        dest: PointerValue<'ctx>,
    ) -> IntValue<'ctx> {
        let (code_p, cap_p) = {
            let here = self.builder.get_insert_block().expect("positioned");
            self.builder.position_at_end(f.entry);
            let code_p = self
                .builder
                .build_alloca(self.i64t, "ccode")
                .expect("alloca");
            let cap_p = self.builder.build_alloca(self.ptr, "ccap").expect("alloca");
            self.builder.position_at_end(here);
            (code_p, cap_p)
        };
        let n = self.u64c(argc as u64);
        let n_take = self.u64c((argc as u64) | take_bits);
        let entered = self
            .call(
                "rt_n_enter_closure",
                Some(self.i8t),
                &[h.into(), n, code_p.into(), cap_p.into()],
            )
            .expect("entered");
        let go = self
            .builder
            .build_int_compare(IntPredicate::NE, entered, self.i8t.const_zero(), "go")
            .expect("cmp");
        let direct_b = self.ctx.append_basic_block(f.func, "closure_direct");
        let slow_b = self.ctx.append_basic_block(f.func, "closure_slow");
        let done = self.ctx.append_basic_block(f.func, "closure_done");
        self.builder
            .build_conditional_branch(go, direct_b, slow_b)
            .expect("br");
        self.builder.position_at_end(direct_b);
        let code = self
            .builder
            .build_load(self.i64t, code_p, "code")
            .expect("load")
            .into_int_value();
        let code = self
            .builder
            .build_int_to_ptr(code, self.ptr, "codefn")
            .expect("i2p");
        let cap = self
            .builder
            .build_load(self.ptr, cap_p, "cap")
            .expect("load");
        let st_direct = self
            .builder
            .build_indirect_call(
                self.code_ty,
                code,
                &[dest.into(), arr.into(), n_take, cap.into()],
                "st",
            )
            .expect("call")
            .try_as_basic_value()
            .expect_basic("st")
            .into_int_value();
        self.call("rt_n_leave", None, &[]);
        let direct_end = self.builder.get_insert_block().expect("positioned");
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(slow_b);
        let looked = self.emit_lookup_call(f, h, arr, argc, dest, done);
        let aref = self.slots_ref(f, arr, argc);
        let st_slow = self
            .call(
                "rt_n_invoke",
                Some(self.i32t),
                &[dest.into(), h.into(), aref.into()],
            )
            .expect("st");
        let slow_end = self.builder.get_insert_block().expect("positioned");
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.i32t, "st").expect("phi");
        phi.add_incoming(&[(&st_direct, direct_end), (&st_slow, slow_end)]);
        if let Some(b) = looked {
            phi.add_incoming(&[(&self.i32t.const_zero(), b)]);
        }
        phi.as_basic_value().into_int_value()
    }

    /// A one- or two-arg value call that missed the compiled-closure
    /// entry (#271): a map, set, keyword or symbol callee answers through
    /// `rt_n_lookup_call` straight to `done` (the block returned, status
    /// 0); anything else continues in a fresh block, positioned for
    /// `rt_n_invoke`. Other arities emit nothing.
    fn emit_lookup_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        h: PointerValue<'ctx>,
        arr: PointerValue<'ctx>,
        argc: usize,
        dest: PointerValue<'ctx>,
        done: BasicBlock<'ctx>,
    ) -> Option<BasicBlock<'ctx>> {
        if !(1..=2).contains(&argc) {
            return None;
        }
        let a = self.elem(arr, 0);
        let nf = if argc == 2 {
            self.elem(arr, 1)
        } else {
            self.ptr.const_null()
        };
        let hit = self
            .call(
                "rt_n_lookup_call",
                Some(self.i8t),
                &[dest.into(), h.into(), a.into(), nf.into()],
            )
            .expect("hit");
        let is_hit = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "looked")
            .expect("cmp");
        let looked = self.builder.get_insert_block().expect("positioned");
        let invoke_b = self.ctx.append_basic_block(f.func, "value_invoke");
        self.builder
            .build_conditional_branch(is_hit, done, invoke_b)
            .expect("br");
        self.builder.position_at_end(invoke_b);
        Some(looked)
    }

    /// `(:k coll)` / `(:k coll not-found)` with a literal keyword head
    /// (#271): the bitcode `get` over borrowed operands (the keyword in
    /// place in the constant pool), falling back for any shape the
    /// helper leaves to the runtime to `rt_n_destr_get`: the keyword's
    /// own invoke is the interpreter's `lookup` with its default
    /// (`invoke_keyed_name`), so it reads through that directly, with no
    /// general call (hash maps, records, sets, strings …).
    fn try_lower_kw_invoke(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let (Expr::Literal(kw @ Value::Keyword(_)) | Expr::Quote(kw @ Value::Keyword(_))) = head
        else {
            return Ok(false);
        };
        let shim = match (args.len(), self.use_bitcode) {
            (1, true) => "rt_bc_2_get",
            (2, true) => "rt_bc_3_get",
            _ => return Ok(false),
        };
        let kref = {
            let k = self.value_const(kw)?;
            self.const_ref(k)
        };
        let (args_refs, temps, moved) = self.arg_refs(f, args.iter(), dest)?;
        let mut refs = vec![args_refs[0], kref];
        refs.extend(args_refs.iter().skip(1));
        let bc = self.ctx.append_basic_block(f.func, "kw_get");
        let slow = self.ctx.append_basic_block(f.func, "kw_slow");
        let done = self.ctx.append_basic_block(f.func, "kw_done");
        self.builder.build_unconditional_branch(bc).expect("br");
        self.emit_bc_op(f.func, bc, shim, &refs, dest, slow, done);
        self.builder.position_at_end(slow);
        let nf = args_refs
            .get(1)
            .copied()
            .unwrap_or_else(|| self.ptr.const_null());
        self.call(
            "rt_n_destr_get",
            None,
            &[dest.into(), args_refs[0].into(), kref.into(), nf.into()],
        );
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &temps);
        self.drop_and_nil_slots(f.func, &moved);
        Ok(true)
    }

    /// Invoke a stable map, set, symbol, or keyword through its borrowed
    /// root. The defining top-level unit established both the value and
    /// its lookup semantics before this code can run.
    fn try_lower_stable_lookup(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let Expr::Global(var) = head else {
            return Ok(false);
        };
        let Some(root) = self.stable_of(var) else {
            return Ok(false);
        };
        if !self.stable_unchecked(root)
            || !matches!(root.kind, StableKind::Lookup)
            || !(1..=2).contains(&args.len())
        {
            return Ok(false);
        }
        let (refs, temps, moved) = self.arg_refs(f, args.iter(), dest)?;
        let default = refs
            .get(1)
            .copied()
            .unwrap_or_else(|| self.ptr.const_null());
        self.call(
            "rt_n_lookup_call",
            Some(self.i8t),
            &[
                dest.into(),
                root.root.into(),
                refs[0].into(),
                default.into(),
            ],
        );
        self.free_slots(f, &temps);
        self.drop_and_nil_slots(f.func, &moved);
        Ok(true)
    }

    fn try_lower_static(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith {
            return Ok(false);
        }
        let Expr::Global(v) = head else {
            return Ok(false);
        };
        if v.sym.namespace() != Some("clojure.core") || v.sym.name() != "__static*" {
            return Ok(false);
        }
        let Some((op, rest)) = static_call_op(args) else {
            return Ok(false);
        };
        let (refs, temps, moved) = self.arg_refs(f, rest.iter(), dest)?;
        let slow = self.ctx.append_basic_block(f.func, "static_slow");
        let done = self.ctx.append_basic_block(f.func, "static_done");
        self.emit_static_fast(f, op, &refs, dest, slow, done);
        self.emit_static_invoke_slow(f, head, args, &refs, dest, slow, done)?;
        self.builder.position_at_end(done);
        self.free_slots(f, &temps);
        self.drop_and_nil_slots(f.func, &moved);
        Ok(true)
    }

    fn emit_static_fast(
        &self,
        f: &FnCtx<'ctx>,
        op: StaticOp,
        refs: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        match op {
            StaticOp::Parse(shim) => self.lower_static_parse(shim, refs[0], dest, slow, done),
            StaticOp::RemUnsigned => self.lower_static_urem(f, refs[0], refs[1], dest, slow, done),
            StaticOp::CharDigit => {
                self.lower_static_char_digit(f, refs[0], refs[1], dest, slow, done);
            }
            StaticOp::MathAbs => self.lower_static_math_abs(f, refs[0], dest, slow, done),
            StaticOp::MathSqrt => self.lower_static_math_sqrt(f, refs[0], dest, slow, done),
            StaticOp::MathUnary(shim) => {
                self.when_numeric(f, &[refs[0]], slow);
                let x = self.num_as_f64(refs[0]);
                let r = self.call_f64(shim, &[x.into()]);
                self.write_double(f.func, dest, r);
                self.builder.build_unconditional_branch(done).expect("br");
            }
            StaticOp::MathBinary(shim) => {
                self.when_numeric(f, &[refs[0], refs[1]], slow);
                let (x, y) = (self.num_as_f64(refs[0]), self.num_as_f64(refs[1]));
                let r = self.call_f64(shim, &[x.into(), y.into()]);
                self.write_double(f.func, dest, r);
                self.builder.build_unconditional_branch(done).expect("br");
            }
        }
    }

    fn lower_static_parse(
        &self,
        shim: &str,
        arg: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let hit = self
            .call(shim, Some(self.i8t), &[dest.into(), arg.into()])
            .expect("hit");
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "parse_ok")
            .expect("cmp");
        self.builder
            .build_conditional_branch(ok, done, slow)
            .expect("br");
    }

    fn lower_static_urem(
        &self,
        f: &FnCtx<'ctx>,
        lhs: PointerValue<'ctx>,
        rhs: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let ints = self.both_ints(lhs, Some(rhs));
        let int_bb = self.ctx.append_basic_block(f.func, "urem_int");
        self.builder
            .build_conditional_branch(ints, int_bb, slow)
            .expect("br");
        self.builder.position_at_end(int_bb);
        let (x, y) = (self.int_payload(lhs), self.int_payload(rhs));
        let nz = self
            .builder
            .build_int_compare(IntPredicate::NE, y, self.i64t.const_zero(), "nz")
            .expect("cmp");
        let go_bb = self.ctx.append_basic_block(f.func, "urem_go");
        self.builder
            .build_conditional_branch(nz, go_bb, slow)
            .expect("br");
        self.builder.position_at_end(go_bb);
        let r = self
            .builder
            .build_int_unsigned_rem(x, y, "urem")
            .expect("urem");
        self.write_int(f.func, dest, r);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn lower_static_char_digit(
        &self,
        f: &FnCtx<'ctx>,
        ch: PointerValue<'ctx>,
        rad: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let bb = &self.builder;
        let is_ch = bb
            .build_int_compare(
                IntPredicate::EQ,
                self.tag(ch),
                self.i8t.const_int(TAG_CHAR, false),
                "is_ch",
            )
            .expect("cmp");
        let is_rad = bb
            .build_int_compare(
                IntPredicate::EQ,
                self.tag(rad),
                self.i8t.const_int(TAG_INT, false),
                "is_rad",
            )
            .expect("cmp");
        let both = bb.build_and(is_ch, is_rad, "ch_rad").expect("and");
        let chk_bb = self.ctx.append_basic_block(f.func, "cdig_chk");
        bb.build_conditional_branch(both, chk_bb, slow).expect("br");
        self.builder.position_at_end(chk_bb);
        let bb = &self.builder;
        let r = self.int_payload(rad);
        let r_off = bb
            .build_int_sub(r, self.i64t.const_int(2, false), "roff")
            .expect("sub");
        let r_ok = bb
            .build_int_compare(
                IntPredicate::ULE,
                r_off,
                self.i64t.const_int(34, false),
                "rok",
            )
            .expect("cmp");
        let go_bb = self.ctx.append_basic_block(f.func, "cdig_go");
        bb.build_conditional_branch(r_ok, go_bb, slow).expect("br");
        self.builder.position_at_end(go_bb);
        let bb = &self.builder;
        let cu = bb
            .build_int_z_extend(self.char_payload(ch), self.i64t, "cu")
            .expect("zext");
        let d_dig = bb
            .build_int_sub(cu, self.i64t.const_int(u64::from(b'0'), false), "dd")
            .expect("sub");
        let is_dig = bb
            .build_int_compare(
                IntPredicate::ULE,
                d_dig,
                self.i64t.const_int(9, false),
                "id",
            )
            .expect("cmp");
        let clo = bb
            .build_or(cu, self.i64t.const_int(32, false), "clo")
            .expect("or");
        let a_off = bb
            .build_int_sub(clo, self.i64t.const_int(u64::from(b'a'), false), "ao")
            .expect("sub");
        let is_alpha = bb
            .build_int_compare(
                IntPredicate::ULE,
                a_off,
                self.i64t.const_int(25, false),
                "ia",
            )
            .expect("cmp");
        let d_alpha = bb
            .build_int_add(a_off, self.i64t.const_int(10, false), "da")
            .expect("add");
        let neg1 = self.i64t.const_int((-1i64) as u64, true);
        let alpha_or = bb
            .build_select(is_alpha, d_alpha, neg1, "ao1")
            .expect("sel")
            .into_int_value();
        let raw = bb
            .build_select(is_dig, d_dig, alpha_or, "raw")
            .expect("sel")
            .into_int_value();
        let in_rad = bb
            .build_int_compare(IntPredicate::ULT, raw, r, "inrad")
            .expect("cmp");
        let out = bb
            .build_select(in_rad, raw, neg1, "dig")
            .expect("sel")
            .into_int_value();
        self.write_int(f.func, dest, out);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn lower_static_math_abs(
        &self,
        f: &FnCtx<'ctx>,
        arg: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let tag = self.tag(arg);
        let is_int = self
            .builder
            .build_int_compare(IntPredicate::EQ, tag, self.i8t.const_int(2, false), "abs_i")
            .expect("cmp");
        let int_bb = self.ctx.append_basic_block(f.func, "abs_int");
        let chk_dbl = self.ctx.append_basic_block(f.func, "abs_chk_dbl");
        self.builder
            .build_conditional_branch(is_int, int_bb, chk_dbl)
            .expect("br");

        self.builder.position_at_end(int_bb);
        let x = self.int_payload(arg);
        let intr = inkwell::intrinsics::Intrinsic::find("llvm.abs").expect("llvm.abs");
        let decl = intr
            .get_declaration(&self.module, &[self.i64t.into()])
            .expect("decl");
        let false_bit = self.ctx.bool_type().const_zero();
        let abs_i = self
            .builder
            .build_call(decl, &[x.into(), false_bit.into()], "iabs")
            .expect("call")
            .try_as_basic_value()
            .expect_basic("iabs")
            .into_int_value();
        self.write_int(f.func, dest, abs_i);
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(chk_dbl);
        let is_dbl = self
            .builder
            .build_int_compare(IntPredicate::EQ, tag, self.i8t.const_int(3, false), "abs_d")
            .expect("cmp");
        let dbl_bb = self.ctx.append_basic_block(f.func, "abs_dbl");
        self.builder
            .build_conditional_branch(is_dbl, dbl_bb, slow)
            .expect("br");

        self.builder.position_at_end(dbl_bb);
        let f64t = self.ctx.f64_type();
        let d = self
            .builder
            .build_load(f64t, self.byte_at(arg, 8), "d")
            .expect("load")
            .into_float_value();
        let fintr = inkwell::intrinsics::Intrinsic::find("llvm.fabs").expect("llvm.fabs");
        let fdecl = fintr
            .get_declaration(&self.module, &[f64t.into()])
            .expect("decl");
        let abs_d = self
            .builder
            .build_call(fdecl, &[d.into()], "fabs")
            .expect("call")
            .try_as_basic_value()
            .expect_basic("fabs")
            .into_float_value();
        self.write_double(f.func, dest, abs_d);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn lower_static_math_sqrt(
        &self,
        f: &FnCtx<'ctx>,
        arg: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        self.when_numeric(f, &[arg], slow);
        let x = self.num_as_f64(arg);
        let f64t = self.ctx.f64_type();
        let intr = inkwell::intrinsics::Intrinsic::find("llvm.sqrt").expect("llvm.sqrt");
        let decl = intr
            .get_declaration(&self.module, &[f64t.into()])
            .expect("decl");
        let r = self
            .builder
            .build_call(decl, &[x.into()], "sqrt")
            .expect("call")
            .try_as_basic_value()
            .expect_basic("sqrt")
            .into_float_value();
        self.write_double(f.func, dest, r);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_static_invoke_slow(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        refs: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) -> Result<(), Unsupported> {
        self.builder.position_at_end(slow);
        let h = self.slot(f);
        self.lower(f, head, h)?;
        let (arr, elems) = self.slot_array(f, args.len());
        self.lower(f, &args[0], elems[0])?;
        self.lower(f, &args[1], elems[1])?;
        for (i, r) in refs.iter().enumerate() {
            self.copy_bits(elems[2 + i], *r);
        }
        let aref = self.slots_ref(f, arr, args.len());
        let st = self
            .call(
                "rt_n_invoke",
                Some(self.i32t),
                &[dest.into(), h.into(), aref.into()],
            )
            .expect("st");
        self.clear_aliases(&elems[2..]);
        self.check(f, st);
        self.drop_v(f.func, h);
        self.write_tag(h, 0);
        self.drop_and_nil_slots(f.func, &elems[..2]);
        self.builder.build_unconditional_branch(done).expect("br");
        Ok(())
    }

    /// A call of a compiled top-level `defn`: guarded direct call of
    /// its arity code (the var still holds that fn; depth/stack under
    /// the interpreter's limits), else the general invoke.
    fn lower_direct_invoke(
        &mut self,
        f: &mut FnCtx<'ctx>,
        head: &Expr,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if let Some(arity) = self.inline_callee(f, head, args.len(), INLINE_GEN_MAX_NODES) {
            return self.inline_callee_into(f, &arity, args, InlineDest::Single(dest));
        }
        let (var, k, code) = self.direct_target(head, args.len()).expect("checked");
        let cached = self.stable_of(&var).filter(|sr| self.unit >= sr.unit);
        // Plain locals ride in the argument array as bitwise aliases (the
        // callee only reads its args); they are cleared, never dropped,
        // right after the call. Computed args are owned there.
        let (arr, elems) = self.slot_array(f, args.len());
        let mut aliases = Vec::new();
        let mut temps = Vec::new();
        let mut take_bits = 0u64;
        for (i, (a, e)) in args.iter().zip(&elems).enumerate() {
            let local = match a {
                Expr::Local(idx) if !is_move(f, a) => {
                    self.borrowable_before(f, *idx, &args[i + 1..])
                }
                _ => None,
            };
            if let Some(p) = local {
                self.copy_bits(*e, p);
                aliases.push(*e);
            } else if let Some((p, fallback)) = self.borrowed(f, a)? {
                self.copy_bits(*e, p);
                aliases.push(*e);
                temps.extend(fallback);
            } else {
                self.lower(f, a, *e)?;
                temps.push(*e);
                take_bits |= clj_eval::native_abi::single_take_arg_bit(i);
            }
        }
        // A stable `defn`'s root is its compiled fn once the `def` has
        // run, and a direct call can run no earlier from its own unit (the
        // init is the `fn` itself) or any later one: only the call depth
        // needs checking there (#271).
        let entered = if cached.is_some() {
            self.call("rt_n_enter", Some(self.i8t), &[])
        } else {
            let vk = self.var_of(&var);
            self.call(
                "rt_n_enter_fn",
                Some(self.i8t),
                &[self.u64c(vk), self.u64c(k as u64)],
            )
        };
        let ok = entered.expect("ok");
        let go = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "go")
            .expect("cmp");
        let direct_b = self.ctx.append_basic_block(f.func, "call_direct");
        let slow_b = self.ctx.append_basic_block(f.func, "call_slow");
        let done = self.ctx.append_basic_block(f.func, "call_done");
        self.builder
            .build_conditional_branch(go, direct_b, slow_b)
            .expect("br");
        self.builder.position_at_end(direct_b);
        let st = self
            .builder
            .build_call(
                code,
                &[
                    dest.into(),
                    arr.into(),
                    self.u64c((args.len() as u64) | take_bits),
                    self.ptr.const_null().into(),
                ],
                "st",
            )
            .expect("call")
            .try_as_basic_value()
            .expect_basic("st")
            .into_int_value();
        self.call("rt_n_leave", None, &[]);
        self.clear_aliases(&aliases);
        self.check(f, st);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(slow_b);
        // A depth/stack fallback still invokes the very same closure.
        // Only a forward or rebindable call has to consult the registry.
        let h = match cached {
            Some(sr) => sr.root,
            None => {
                let h = self.slot(f);
                let vk = self.var_of(&var);
                self.emit_deref(f.func, h, vk);
                h
            }
        };
        let aref = self.slots_ref(f, arr, args.len());
        let st = self
            .call(
                "rt_n_invoke",
                Some(self.i32t),
                &[dest.into(), h.into(), aref.into()],
            )
            .expect("st");
        self.clear_aliases(&aliases);
        self.check(f, st);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.drop_and_nil_slots(f.func, &temps);
        if !elems.is_empty() {
            f.free_arrays
                .entry(elems.len())
                .or_default()
                .push((arr, elems));
        }
        Ok(())
    }

    /// `dest = src`'s bits without a refcount change (an alias the
    /// caller clears with [`clear_aliases`](Self::clear_aliases)).
    fn copy_bits(&self, dest: PointerValue<'ctx>, src: PointerValue<'ctx>) {
        let v = self
            .builder
            .build_load(self.slot_ty, src, "alias")
            .expect("load");
        self.builder.build_store(dest, v).expect("store");
    }

    /// Reset alias slots to nil without dropping (they never owned).
    fn clear_aliases(&self, aliases: &[PointerValue<'ctx>]) {
        for a in aliases {
            self.write_tag(*a, 0);
        }
    }

    /// A direct-native call: inline `FastArith` int ops (falling back
    /// to the native on non-int args or overflow), else a direct call
    /// of the var's native.
    fn lower_direct(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if self.lite
            && let Some(aliases) = lite_direct_require_aliases(call)
        {
            for alias in aliases {
                let ap = self.str_ptr(alias.as_deref().unwrap_or(""));
                self.call("rt_n_require_string_lite", None, &[dest.into(), ap.into()]);
            }
            return Ok(());
        }
        if self.try_lower_assoc_conj(f, call, Some(dest))?
            || self.try_lower_scaled_long(f, call, dest)?
            || self.try_lower_char_selection(f, call, dest)?
            || self.try_lower_mapped_str_join(f, call, dest)?
            || (self.inline_arith && self.try_lower_collection_call(f, call, dest)?)
        {
            return Ok(());
        }
        self.lower_direct_with(f, call, None, dest)
    }

    fn try_lower_reverse_scale_add(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if !self.lite {
            return Ok(false);
        }
        let Some((initial, factor, source)) = reverse_scale_add_call(&call.args, f.env.len())
        else {
            return Ok(false);
        };
        let Expr::Local(index) = source else {
            return Ok(false);
        };
        let factor = self.slot_of(f, factor).filter(|slot| *slot != dest);
        let coll = self.slot_of(f, *index).filter(|slot| *slot != dest);
        let (Some(factor), Some(coll)) = (factor, coll) else {
            return Ok(false);
        };
        let hit = self
            .call(
                "rt_n_reverse_scale_add",
                Some(self.i8t),
                &[
                    dest.into(),
                    self.ctx.f64_type().const_float(initial).into(),
                    factor.into(),
                    coll.into(),
                ],
            )
            .expect("fold hit");
        let ok = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                hit,
                self.i8t.const_zero(),
                "reverse_scale_add_hit",
            )
            .expect("cmp");
        let fast = self
            .ctx
            .append_basic_block(f.func, "reverse_scale_add_fast");
        let slow = self
            .ctx
            .append_basic_block(f.func, "reverse_scale_add_slow");
        let done = self
            .ctx
            .append_basic_block(f.func, "reverse_scale_add_done");
        self.builder
            .build_conditional_branch(ok, fast, slow)
            .expect("br");
        self.builder.position_at_end(fast);
        if is_move(f, source) {
            self.drop_and_nil_slots(f.func, &[coll]);
        }
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(slow);
        self.lower_direct_with(f, call, None, dest)?;
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        Ok(true)
    }

    /// A specialized `assoc` or `conj`: their variadic chains, and the
    /// indexed vector step.
    fn try_lower_update_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if call.var.sym.name() == "conj" {
            return self.try_lower_conj_chain(f, call, dest);
        }
        self.try_lower_assoc_call(f, call, dest)
    }

    /// A specialized `assoc`: an indexed vector step, else a multi-pair chain.
    fn try_lower_assoc_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if self.try_lower_assoc_nth_step(f, call, dest)? {
            return Ok(true);
        }
        self.try_lower_assoc_chain(f, call, dest)
    }

    /// `(assoc m k1 v1 k2 v2 …)` as the chain `assoc` is defined as (#271
    /// Slice 6c): every arg evaluated first, in order (a local at its last
    /// use moved, as owned calls take it), then one owned three-arg
    /// `assoc` per pair, so a version the first pair copies from a shared
    /// map or vector is updated in place by the rest. (The variadic call
    /// went through the generic core call: ~1300 instructions for the
    /// second pair against ~500 chained.) An odd arg count keeps the
    /// general call and its error.
    fn try_lower_assoc_chain(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let n = call.args.len();
        if n < 5 || n.is_multiple_of(2) {
            return Ok(false);
        }
        let k = self.var_of(&call.var);
        let mut vals = Vec::with_capacity(n);
        for a in &call.args {
            let s = self.slot(f);
            match a {
                Expr::Local(i) if is_move(f, a) && self.slot_of(f, *i).is_some() => {
                    let src = self.slot_of(f, *i).expect("checked");
                    self.move_v(f.func, s, src);
                }
                _ => self.lower(f, a, s)?,
            }
            vals.push(s);
        }
        let acc = vals[0];
        for pair in vals[1..].chunks(2) {
            let (arr, elems) = self.slot_array(f, 3);
            for (e, src) in elems.iter().zip([acc, pair[0], pair[1]]) {
                self.move_v(f.func, *e, src);
            }
            let lean_done = self.try_lean_own(f, Some("assoc"), 3, acc, arr, &elems);
            let st = self
                .call(
                    "rt_n_assoc_own3",
                    Some(self.i32t),
                    &[acc.into(), self.u64c(k), arr.into()],
                )
                .expect("assoc status");
            self.check(f, st);
            if let Some(done) = lean_done {
                self.builder.build_unconditional_branch(done).expect("br");
                self.builder.position_at_end(done);
            }
            self.free_slot_array(f, arr, elems);
        }
        self.move_v(f.func, dest, acc);
        self.free_slots(f, &vals);
        Ok(true)
    }

    /// `(conj coll x1 x2 …)` as the chain `conj` is defined as (#271 Slice
    /// 6k): every arg evaluated first, in order (a local at its last use
    /// moved), then one owned two-arg `conj` per item, so the collection
    /// the first item copies (or a moved accumulator) grows in place. The
    /// variadic call went through the generic core call per use.
    fn try_lower_conj_chain(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if call.args.len() < 3 {
            return Ok(false);
        }
        let mut vals = Vec::with_capacity(call.args.len());
        for a in &call.args {
            let s = self.slot(f);
            match a {
                Expr::Local(i) if is_move(f, a) && self.slot_of(f, *i).is_some() => {
                    let src = self.slot_of(f, *i).expect("checked");
                    self.move_v(f.func, s, src);
                }
                _ => self.lower(f, a, s)?,
            }
            vals.push(s);
        }
        let (k, op) = self.own_target(call, 2);
        let acc = vals[0];
        for &item in &vals[1..] {
            let (arr, elems) = self.slot_array(f, 2);
            for (e, src) in elems.iter().zip([acc, item]) {
                self.move_v(f.func, *e, src);
            }
            let lean_done = self.try_lean_own(f, Some("conj"), 2, acc, arr, &elems);
            let aref = self.slots_ref(f, arr, 2);
            let st = self
                .call(
                    "rt_n_core_own",
                    Some(self.i32t),
                    &[
                        acc.into(),
                        self.i32t.const_int(u64::from(op), false).into(),
                        self.u64c(k),
                        aref.into(),
                    ],
                )
                .expect("conj status");
            self.check(f, st);
            if let Some(done) = lean_done {
                self.builder.build_unconditional_branch(done).expect("br");
                self.builder.position_at_end(done);
            }
            self.free_slot_array(f, arr, elems);
        }
        self.move_v(f.func, dest, acc);
        self.free_slots(f, &vals);
        Ok(true)
    }

    fn try_lower_assoc_nth_step(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let Some((coll, idx, step)) = assoc_nth_step_args(call, f).and_then(|(coll, idx, step)| {
            let coll = self.slot_of(f, coll)?;
            let idx = self.local_slot(f, idx)?;
            (coll != idx && coll != dest && idx != dest).then_some((coll, idx, step))
        }) else {
            return Ok(false);
        };
        let hit = self
            .call(
                "rt_n_assoc_nth_step",
                Some(self.i8t),
                &[dest.into(), coll.into(), idx.into(), self.u64c(step as u64)],
            )
            .expect("assoc status");
        let missed = self.ctx.append_basic_block(f.func, "assoc_nth_miss");
        let done = self.ctx.append_basic_block(f.func, "assoc_nth_done");
        let hit = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                hit,
                self.i8t.const_zero(),
                "assoc_nth_hit",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(hit, done, missed)
            .expect("br");
        self.builder.position_at_end(missed);
        self.lower_direct_with(f, call, None, dest)?;
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        Ok(true)
    }

    fn try_lower_char_selection(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith {
            return Ok(false);
        }
        let Some((inner, predicate, input, target, mode)) = char_selection(call, f.env.len())
        else {
            return Ok(false);
        };
        let coll = self.slot(f);
        self.lower(f, input, coll)?;
        let done = self.ctx.append_basic_block(f.func, "char_done");
        let target = self.i32t.const_int(u64::from(target), false);
        self.emit_char_selection(f, dest, coll, target, mode, done);
        let pred = self.slot(f);
        let selected = self.slot(f);
        self.lower(f, predicate, pred)?;
        self.core_call_owned(f, inner, &[pred, coll], selected);
        self.core_call_owned(f, call, &[selected], dest);
        self.free_slots(f, &[pred, selected]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &[coll]);
        Ok(true)
    }

    fn emit_char_selection(
        &self,
        f: &FnCtx<'ctx>,
        dest: PointerValue<'ctx>,
        coll: PointerValue<'ctx>,
        target: IntValue<'ctx>,
        mode: u8,
        done: BasicBlock<'ctx>,
    ) {
        let hit = self
            .call(
                "rt_n_select_chars",
                Some(self.i8t),
                &[
                    dest.into(),
                    coll.into(),
                    target.into(),
                    self.i8t.const_int(u64::from(mode), false).into(),
                ],
            )
            .expect("selection status");
        let fallback = self.ctx.append_basic_block(f.func, "char_fallback");
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "char_hit")
            .expect("cmp");
        self.builder
            .build_conditional_branch(ok, done, fallback)
            .expect("br");
        self.builder.position_at_end(fallback);
    }

    fn emit_char_filter_probe(
        &self,
        f: &FnCtx<'ctx>,
        hl: &HofLoop<'_>,
        base: usize,
        coll: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let mode = match hl.kind {
            HofKind::CountFilter => 0,
            HofKind::FilterCollect => 1,
            _ => return,
        };
        let Some(target) = char_comparison(hl.arity, base) else {
            return;
        };
        if let Expr::Literal(Value::Char(ch)) = target {
            let cp = self.i32t.const_int(u64::from(*ch), false);
            self.emit_char_selection(f, dest, coll, cp, mode, done);
        } else if let Some((index, offset)) = invariant_char(target)
            && let Some(slot) = self.slot_of(f, index)
        {
            // Read only immutable enclosing locals. Do not execute a
            // cast speculatively: an empty input never calls the predicate.
            let slow = self.ctx.append_basic_block(f.func, "char_slow");
            let cp = if let Some(offset) = offset {
                self.when_ints(f, &[slot], slow);
                self.char_offset(f, slot, offset, slow)
            } else {
                self.when_tag(f, &[slot], TAG_CHAR, slow);
                self.char_payload(slot)
            };
            self.emit_char_selection(f, dest, coll, cp, mode, done);
            self.builder.build_unconditional_branch(slow).expect("br");
            self.builder.position_at_end(slow);
        }
    }

    /// Just the total part of `char`'s integer fast path. Adding a
    /// 16-bit offset to a long cannot wrap into the accepted interval.
    fn char_offset(
        &self,
        f: &FnCtx<'ctx>,
        slot: PointerValue<'ctx>,
        offset: u16,
        slow: BasicBlock<'ctx>,
    ) -> IntValue<'ctx> {
        let offset = self.i64t.const_int(u64::from(offset), false);
        let n = self
            .builder
            .build_int_add(self.int_payload(slot), offset, "ch_offset")
            .expect("add");
        let ok = self
            .builder
            .build_int_compare(
                IntPredicate::ULT,
                n,
                self.i64t.const_int(0xD800, false),
                "ch_bmp",
            )
            .expect("cmp");
        let ready = self.ctx.append_basic_block(f.func, "char_ready");
        self.builder
            .build_conditional_branch(ok, ready, slow)
            .expect("br");
        self.builder.position_at_end(ready);
        self.builder
            .build_int_truncate(n, self.i32t, "ch_code")
            .expect("trunc")
    }

    fn try_lower_mapped_str_join(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith {
            return Ok(false);
        }
        let Some((separator, input)) = mapped_str_join(call) else {
            return Ok(false);
        };
        let coll = self.slot(f);
        self.lower(f, input, coll)?;
        let sep = self.str_ptr(separator);
        let status = self
            .call(
                "rt_n_join_mapped_str",
                Some(self.i32t),
                &[dest.into(), sep.into(), coll.into()],
            )
            .expect("join status");
        self.check(f, status);
        self.free_slots(f, &[coll]);
        Ok(true)
    }

    fn try_lower_scaled_long(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith {
            return Ok(false);
        }
        let Some(args) = scaled_long_args(call) else {
            return Ok(false);
        };
        // Only inert operands may be read before the product is checked.
        // Cloning the forms keeps their original last-use moves in the
        // fallback. The probe borrows local operands.
        let borrowed = args.map(Expr::clone);
        let (refs, temps, _) = self.arg_refs(f, borrowed.iter(), dest)?;
        let hit = self
            .call(
                "rt_n_scaled_long",
                Some(self.i8t),
                &[dest.into(), refs[0].into(), refs[1].into(), refs[2].into()],
            )
            .expect("hit");
        self.free_slots(f, &temps);
        let boxed = self.ctx.append_basic_block(f.func, "scale_boxed");
        let scaled = self.ctx.append_basic_block(f.func, "scale_fast");
        let done = self.ctx.append_basic_block(f.func, "scale_done");
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "scale_hit")
            .expect("cmp");
        self.builder
            .build_conditional_branch(ok, scaled, boxed)
            .expect("br");
        self.builder.position_at_end(scaled);
        for arg in args {
            if let Expr::Local(idx) = arg
                && is_move(f, arg)
                && let Some(slot) = self.local_slot(f, *idx).filter(|&slot| slot != dest)
            {
                self.drop_and_nil_slots(f.func, &[slot]);
            }
        }
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(boxed);
        self.lower_direct_with(f, call, None, dest)?;
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        Ok(true)
    }

    /// Specialize a collection call or run a [`HofLoop`] inline. The collection (and a
    /// `reduce` init) evaluate in argument order; then a persistent vector
    /// or long range runs the `fn`'s body per item right here, with its
    /// params bound like a `let` (no closure, no lazy seq, no call). Any
    /// other collection takes the general call, the `fn` made into a
    /// closure, over the already-evaluated collection: exactly what `run`
    /// does, lazy forcing order included.
    fn try_lower_collection_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if call.var.sym.namespace() != Some("clojure.core") {
            return Ok(false);
        }
        let specialized = match call.var.sym.name() {
            "assoc" | "conj" => self.try_lower_update_call(f, call, dest),
            "first" => self.try_lower_first_mapped(f, call, dest),
            "into" => self.try_lower_into_mapcat(f, call, dest),
            "vec" => self.try_lower_sort_vec(f, call, dest),
            "reduce" => self.try_lower_numeric_fold(f, call, dest),
            "print" | "println" => self.try_lower_print_join(f, call, dest),
            "mapv" => self.try_lower_mapv_global_parse(f, call, dest),
            "nth" => self.try_lower_nested_nth(f, call, dest),
            _ => Ok(false),
        };
        if specialized? || self.try_lower_comprehension(f, call, dest)? {
            return Ok(true);
        }
        self.try_lower_hof_loop(f, call, dest)
    }

    /// The one-arity `fn` `(fn [a…] (clojure.core/name a…))` over params
    /// from `base`, built from the front end's eta template (#271), or the
    /// identity `(fn [a] a)` for `name` `""`: `None` without a template.
    /// Traversals lower inline only for programs that cannot rebind core
    /// vars ([`try_lower_collection_call`] runs under `inline_arith`), so
    /// the template's direct call snapshots the root the program sees. The
    /// call takes the traversal's `span`. Built once per traversal site and
    /// kept for the whole build (the loop borrows its arity as it does a
    /// literal `fn`'s).
    fn eta_fn(
        &self,
        name: &str,
        n: usize,
        base: usize,
        span: clj_reader::Span,
    ) -> Option<&'static FunExpr> {
        let body = if name.is_empty() {
            Expr::Local(base)
        } else {
            let mut call = self.eta.get(&(name.to_owned(), n))?.clone();
            call.args = (base..base + n).map(Expr::Local).collect();
            call.site = std::sync::Arc::new(clj_eval::expr::DirectSite {
                span,
                ..(*call.site).clone()
            });
            Expr::DirectNative(call)
        };
        Some(eta_wrap(format!("clojure.core/{name}--eta"), n, body))
    }

    /// Whether `fe`, a fn passed by name, calls with `n` args as an eta
    /// `fn` ([`named_fn`](Self::named_fn)) builds.
    fn named_callable(&self, fe: &Expr, n: usize) -> bool {
        let Expr::Global(var) = fe else { return false };
        if var.sym.namespace() == Some("clojure.core") {
            return self.eta.contains_key(&(var.sym.name().to_owned(), n));
        }
        // A stable map, set or keyword (#271 Slice 6l) calls as its
        // lookup once its `def` has run (`try_lower_stable_lookup`).
        let lookup = |sr: StableRoot<'ctx>| {
            matches!(sr.kind, StableKind::Lookup) && self.stable_unchecked(sr) && n <= 2
        };
        self.stable_of(var).is_some_and(|sr| {
            self.unit >= sr.unit && (self.direct_target(fe, n).is_some() || lookup(sr))
        })
    }

    /// `fe`, a fn passed by name, as the one-arity `fn` calling it with `n`
    /// params from `base`: a `clojure.core` fn through its eta template
    /// ([`eta_fn`](Self::eta_fn)), or (#271 Slice 6e) a program `defn` with
    /// a compiled fixed arity of `n` whose var is stable here (its `def`
    /// has run and nothing rebinds it), so calling the var per item calls
    /// the root the traversal would have read once: a guarded direct call
    /// (or the callee inlined) instead of a generic invoke per item.
    fn named_fn(
        &self,
        fe: &Expr,
        n: usize,
        base: usize,
        span: clj_reader::Span,
    ) -> Option<&'static FunExpr> {
        let Expr::Global(var) = fe.clone() else {
            return None;
        };
        if !self.named_callable(fe, n) {
            return None;
        }
        if var.sym.namespace() == Some("clojure.core") {
            return self.eta_fn(var.sym.name(), n, base, span);
        }
        let body = Expr::Invoke {
            head: Box::new(fe.clone()),
            args: (base..base + n).map(Expr::Local).collect(),
            span,
        };
        Some(eta_wrap(format!("{}--eta", var.sym), n, body))
    }

    fn try_lower_hof_loop(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let base = f.env.len();
        let fns = LoopFns {
            lowerer: self,
            base,
            span: call.span,
        };
        let Some(hl) = hof_loop(call, &fns) else {
            return Ok(false);
        };
        // The analysis saw the `fn` capture its free locals before the
        // collection (and init) evaluated, so it may let those move a local
        // the body still reads. Here the body runs after them, and the
        // general path's closure is made after them: keep those locals.
        let mut free = BTreeSet::new();
        arity_free(hl.arity, base, &mut free);
        let enclosing = f.moves.clone();
        f.moves.retain(|m| !free.contains(&m.1));
        let lowered = self.lower_hof_loop(f, &hl, base, dest);
        f.moves = enclosing;
        lowered?;
        Ok(true)
    }

    fn try_lower_sort_vec(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let [arg] = call.args.as_slice() else {
            return Ok(false);
        };
        let Some(("sort", args @ ([_] | [_, _]))) = core_call(arg) else {
            return Ok(false);
        };
        let (base, elems) = self.slot_array(f, args.len());
        for (arg, elem) in args.iter().zip(&elems) {
            self.lower(f, arg, *elem)?;
        }
        let slice = self.slots_ref(f, base, args.len());
        let status = self
            .call(
                "rt_n_sort_vec",
                Some(self.i32t),
                &[dest.into(), slice.into()],
            )
            .expect("sort status");
        self.check(f, status);
        self.free_slot_array(f, base, elems);
        Ok(true)
    }

    fn try_lower_first_mapped(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let [coll] = call.args.as_slice() else {
            return Ok(false);
        };
        if !matches!(
            core_call(coll),
            Some(("map" | "mapcat" | "filter" | "remove", [_, _]))
        ) {
            return Ok(false);
        }
        let input = self.slot(f);
        self.lower(f, coll, input)?;
        let st = self
            .call(
                "rt_n_first_mapped",
                Some(self.i32t),
                &[dest.into(), input.into()],
            )
            .expect("first status");
        self.check(f, st);
        self.free_slots(f, &[input]);
        Ok(true)
    }

    fn try_lower_into_mapcat(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let [Expr::VecLit(items, None), transform, src] = call.args.as_slice() else {
            return Ok(false);
        };
        if !items.is_empty() {
            return Ok(false);
        }
        let Some(("mapcat", [fe])) = core_call(transform) else {
            return Ok(false);
        };
        let callable = self.slot(f);
        self.lower(f, fe, callable)?;
        let coll = self.slot(f);
        self.lower(f, src, coll)?;
        let st = self
            .call(
                "rt_n_into_mapcat",
                Some(self.i32t),
                &[dest.into(), callable.into(), coll.into()],
            )
            .expect("collect status");
        self.check(f, st);
        self.free_slots(f, &[callable, coll]);
        Ok(true)
    }

    fn global_parse_num_mode(&self, var: &clj_value::Var) -> Option<u8> {
        if var.sym.namespace() == Some("clojure.core") {
            return match var.sym.name() {
                "parse-long" => Some(0),
                "parse-double" => Some(2),
                _ => None,
            };
        }
        let sr = self.stable_of(var)?;
        if !self.stable_unchecked(sr) {
            return None;
        }
        let arities = self.callees.get(&var_key(&var.sym))?;
        let arity = arities
            .iter()
            .find(|a| a.rest.is_none() && a.fixed.len() == 1)?;
        matches!(arity.fixed[0], Pattern::Symbol(_))
            .then(|| parse_num_arity(arity, 0))
            .flatten()
    }

    fn try_lower_mapv_global_parse(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let [Expr::Global(var), coll] = call.args.as_slice() else {
            return Ok(false);
        };
        let Some(mode) = self.global_parse_num_mode(var) else {
            return Ok(false);
        };
        let coll_s = self.slot(f);
        self.lower(f, coll, coll_s)?;
        let done = self.ctx.append_basic_block(f.func, "mp_done");
        let slow = self.ctx.append_basic_block(f.func, "mp_slow");
        let hit = self
            .call(
                "rt_n_mapv_parse_num",
                Some(self.i8t),
                &[
                    dest.into(),
                    coll_s.into(),
                    self.i8t.const_int(u64::from(mode), false).into(),
                ],
            )
            .expect("hit");
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "mp_ok")
            .expect("cmp");
        self.builder
            .build_conditional_branch(ok, done, slow)
            .expect("br");
        self.builder.position_at_end(slow);
        let fn_s = self.slot(f);
        self.lower(f, &call.args[0], fn_s)?;
        self.core_call_owned(f, call, &[fn_s, coll_s], dest);
        self.free_slots(f, &[fn_s]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &[coll_s]);
        Ok(true)
    }

    fn try_lower_atom_nth(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let Some((deref, atom, indices)) = atom_nth_args(call) else {
            return Ok(false);
        };
        let (helper, op) = if indices.len() == 1 {
            ("rt_n_op2", native_abi::OP_ATOM_NTH)
        } else {
            ("rt_n_op3", native_abi::OP_ATOM_NTH2)
        };
        let k = (self.var_of(deref) << 32) | self.var_of(&call.var);
        let mut args = vec![
            dest.into(),
            self.i32t.const_int(u64::from(op), false).into(),
            self.u64c(k),
        ];
        let mut slots = Vec::new();
        for expr in std::iter::once(atom).chain(indices) {
            let slot = self.slot(f);
            self.lower(f, expr, slot)?;
            slots.push(slot);
            args.push(slot.into());
        }
        let st = self.call(helper, Some(self.i32t), &args).expect("status");
        self.check(f, st);
        self.free_slots(f, &slots);
        Ok(true)
    }

    fn try_lower_nested_nth(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if self.try_lower_atom_nth(f, call, dest)? {
            return Ok(true);
        }
        let [Expr::DirectNative(inner), index] = call.args.as_slice() else {
            return Ok(false);
        };
        if inner.var.sym.namespace() != Some("clojure.core") || !inert_index(index) {
            return Ok(false);
        }
        let (helper, prefix, args) = match (inner.var.sym.name(), inner.args.as_slice()) {
            // With bitcode, a borrowing read chain inlines both reads.
            ("nth", [source, row])
                if inert_index(row)
                    && !(self.use_bitcode && self.chain_ok(f, &call.args[0], &[index])) =>
            {
                ("rt_n_nth2", 0, vec![source, row, index])
            }
            ("peek", [source]) => (
                "rt_n_peek_nth",
                self.var_of(&inner.var) << 32,
                vec![source, index],
            ),
            _ => return Ok(false),
        };
        let (refs, temps, moved) = self.arg_refs(f, args.into_iter(), dest)?;
        let k = prefix | self.var_of(&call.var);
        let mut params = vec![dest.into(), self.u64c(k)];
        params.extend(refs.into_iter().map(BasicMetadataValueEnum::from));
        let st = self
            .call(helper, Some(self.i32t), &params)
            .expect("nth status");
        self.check(f, st);
        self.free_slots(f, &temps);
        self.drop_and_nil_slots(f.func, &moved);
        Ok(true)
    }

    fn try_lower_swap_fx(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith
            || call.var.sym.namespace() != Some("clojure.core")
            || call.var.sym.name() != "swap!"
        {
            return Ok(false);
        }
        let (op_name, arg_ptrs): (&str, Vec<&Expr>) = match call.args.as_slice() {
            [atom, fe, Expr::VecLit(ks, None), v]
                if ks.len() == 2 && is_core_global(fe, "assoc-in") =>
            {
                ("swap-assoc-in2-fx!", vec![atom, fe, &ks[0], &ks[1], v])
            }
            args if matches!(args.len(), 3 | 4) => ("swap-fx!", args.iter().collect()),
            _ => return Ok(false),
        };
        let k = self.var_of(&call.var);
        let dest = self.slot(f);
        let res = self.lower_own_call(f, k, Some(op_name), &arg_ptrs, dest);
        self.free_slots(f, &[dest]);
        res?;
        Ok(true)
    }

    fn try_lower_numeric_fold(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if self.try_lower_reverse_scale_add(f, call, dest)? {
            return Ok(true);
        }
        let Some((plus, init, m, star, c1, c2)) = dot_product_call(call) else {
            return Ok(false);
        };
        let init_s = self.slot(f);
        self.lower(f, init, init_s)?;
        let c1_s = self.slot(f);
        self.lower(f, c1, c1_s)?;
        let c2_s = self.slot(f);
        self.lower(f, c2, c2_s)?;
        let ok = self
            .call(
                "rt_n_dot",
                Some(self.i8t),
                &[dest.into(), init_s.into(), c1_s.into(), c2_s.into()],
            )
            .expect("ok");
        let slow = self.ctx.append_basic_block(f.func, "dot_slow");
        let done = self.ctx.append_basic_block(f.func, "dot_done");
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "dot_ok")
            .expect("cmp");
        self.builder
            .build_conditional_branch(hit, done, slow)
            .expect("br");
        self.builder.position_at_end(slow);
        let plus_s = self.slot(f);
        self.lower(f, plus, plus_s)?;
        let star_s = self.slot(f);
        self.lower(f, star, star_s)?;
        let seq = self.slot(f);
        self.core_call_owned(f, m, &[star_s, c1_s, c2_s], seq);
        self.core_call_owned(f, call, &[plus_s, init_s, seq], dest);
        self.free_slots(f, &[plus_s, star_s, seq]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &[init_s, c1_s, c2_s]);
        Ok(true)
    }

    fn try_lower_print_join(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let Some(pj) = print_join_call(call) else {
            return Ok(false);
        };
        let sep_s = self.slot(f);
        self.lower(f, pj.sep, sep_s)?;
        let coll_s = self.slot(f);
        self.lower(f, pj.coll, coll_s)?;
        let hit_slot = self.entry_alloca(f, self.i8t, "pjh");
        let st = self
            .call(
                "rt_n_print_join",
                Some(self.i32t),
                &[
                    hit_slot.into(),
                    sep_s.into(),
                    coll_s.into(),
                    self.i8t.const_int(u64::from(pj.flags), false).into(),
                ],
            )
            .expect("st");
        self.check(f, st);
        let fast = self.ctx.append_basic_block(f.func, "pj_fast");
        let slow = self.ctx.append_basic_block(f.func, "pj_slow");
        let done = self.ctx.append_basic_block(f.func, "pj_done");
        let hit = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                self.load_i8(hit_slot),
                self.i8t.const_zero(),
                "pj_ok",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(hit, fast, slow)
            .expect("br");
        self.builder.position_at_end(fast);
        self.drop_v(f.func, dest);
        self.write_tag(dest, 0);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(slow);
        let joined = self.slot(f);
        self.core_call_owned(f, pj.join, &[sep_s, coll_s], joined);
        if let Some((str_call, nl_expr)) = pj.str_call {
            let nl_s = self.slot(f);
            self.lower(f, nl_expr, nl_s)?;
            let out_s = self.slot(f);
            self.core_call_owned(f, str_call, &[joined, nl_s], out_s);
            self.core_call_owned(f, call, &[out_s], dest);
            self.free_slots(f, &[nl_s, out_s]);
        } else {
            self.core_call_owned(f, call, &[joined], dest);
        }
        self.free_slots(f, &[joined]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &[sep_s, coll_s]);
        Ok(true)
    }

    fn emit_iter_plan(
        &self,
        f: &FnCtx<'ctx>,
        coll: PointerValue<'ctx>,
    ) -> (IntValue<'ctx>, PointerValue<'ctx>) {
        let plan_ty = self.ctx.struct_type(&[self.i64t.into(); 3], false);
        let plan = self.entry_alloca(f, plan_ty, "plan");
        let kind = self
            .call(
                "rt_n_iter_plan",
                Some(self.i8t),
                &[coll.into(), plan.into()],
            )
            .expect("kind");
        (kind, plan)
    }

    fn load_loop_state(
        &self,
        acc: PointerValue<'ctx>,
        coll: PointerValue<'ctx>,
        kind: IntValue<'ctx>,
        plan: PointerValue<'ctx>,
    ) -> LoopState<'ctx> {
        let plan_ty = self.ctx.struct_type(&[self.i64t.into(); 3], false);
        let fields = (0..3)
            .map(|i| {
                let p = self
                    .builder
                    .build_struct_gep(plan_ty, plan, i, "plan_field")
                    .expect("gep");
                self.builder
                    .build_load(self.i64t, p, "plan_v")
                    .expect("load")
                    .into_int_value()
            })
            .collect::<Vec<_>>();
        LoopState {
            acc,
            coll,
            kind,
            n: fields[0],
            start: fields[1],
            step: fields[2],
        }
    }

    fn emit_parse_num_probe(
        &self,
        f: &FnCtx<'ctx>,
        coll: PointerValue<'ctx>,
        mode: u8,
        dest: PointerValue<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let hit = self
            .call(
                "rt_n_mapv_parse_num",
                Some(self.i8t),
                &[
                    dest.into(),
                    coll.into(),
                    self.i8t.const_int(u64::from(mode), false).into(),
                ],
            )
            .expect("hit");
        let plan_b = self.ctx.append_basic_block(f.func, "loop_plan");
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "parsed")
            .expect("cmp");
        self.builder
            .build_conditional_branch(ok, done, plan_b)
            .expect("br");
        self.builder.position_at_end(plan_b);
    }

    fn load_hof_states(
        &self,
        acc: PointerValue<'ctx>,
        coll: PointerValue<'ctx>,
        plan1: (IntValue<'ctx>, PointerValue<'ctx>),
        coll2: Option<PointerValue<'ctx>>,
        plan2: Option<(IntValue<'ctx>, PointerValue<'ctx>)>,
    ) -> (LoopState<'ctx>, Option<LoopState<'ctx>>) {
        let mut state = self.load_loop_state(acc, coll, plan1.0, plan1.1);
        let state2 = coll2
            .zip(plan2)
            .map(|(c2, (k2, p2))| self.load_loop_state(acc, c2, k2, p2));
        if let Some(st2) = &state2 {
            let lt = self
                .builder
                .build_int_compare(IntPredicate::SLT, state.n, st2.n, "n_lt")
                .expect("cmp");
            state.n = self
                .builder
                .build_select(lt, state.n, st2.n, "n_min")
                .expect("sel")
                .into_int_value();
        }
        (state, state2)
    }

    /// One fused-loop collection's `(plan kind, plan slots, range source)`:
    /// a [`range_plan_call`] lowers its argument exprs into slots and
    /// classifies them in place (`rt_n_range_plan`) without building the
    /// range value (#271 Slice 5l) — the returned source materializes the
    /// range into `slot` on the general path. Every other collection
    /// lowers into `slot` and classifies through `rt_n_iter_plan`.
    fn emit_coll_plan<'a>(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &'a Expr,
        slot: PointerValue<'ctx>,
    ) -> Result<
        (
            IntValue<'ctx>,
            PointerValue<'ctx>,
            Option<RangeSrc<'a, 'ctx>>,
        ),
        Unsupported,
    > {
        let Some(call) = range_plan_call(e) else {
            self.lower(f, e, slot)?;
            let (kind, plan) = self.emit_iter_plan(f, slot);
            return Ok((kind, plan, None));
        };
        let mut args = Vec::with_capacity(call.args.len());
        for a in &call.args {
            let s = self.slot(f);
            self.lower(f, a, s)?;
            args.push(s);
        }
        let plan_ty = self.ctx.struct_type(&[self.i64t.into(); 3], false);
        let plan = self.entry_alloca(f, plan_ty, "plan");
        let mut all_int = self.ctx.bool_type().const_int(1, false);
        for a in &args {
            let is_int = self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    self.tag(*a),
                    self.i8t.const_int(2, false),
                    "rng_i",
                )
                .expect("cmp");
            all_int = self
                .builder
                .build_and(all_int, is_int, "rng_ints")
                .expect("and");
        }
        let fast = self.ctx.append_basic_block(f.func, "range_fast");
        let slow = self.ctx.append_basic_block(f.func, "range_slow");
        let join = self.ctx.append_basic_block(f.func, "range_join");
        self.builder
            .build_conditional_branch(all_int, fast, slow)
            .expect("br");
        self.builder.position_at_end(fast);
        let mut bound = [self.i64t.const_zero(); 3];
        for (b, a) in bound.iter_mut().zip(&args) {
            *b = self.int_payload(*a);
        }
        let argc = self.i8t.const_int(args.len() as u64, false);
        let fast_kind = self
            .call(
                "rt_n_range_plan",
                Some(self.i8t),
                &[
                    argc.into(),
                    bound[0].into(),
                    bound[1].into(),
                    bound[2].into(),
                    plan.into(),
                ],
            )
            .expect("kind");
        self.builder.build_unconditional_branch(join).expect("br");
        self.builder.position_at_end(slow);
        let slow_kind = self.i8t.const_zero();
        self.builder.build_unconditional_branch(join).expect("br");
        self.builder.position_at_end(join);
        let kind = self.builder.build_phi(self.i8t, "rng_kind").expect("phi");
        kind.add_incoming(&[(&fast_kind, fast), (&slow_kind, slow)]);
        let kind = kind.as_basic_value().into_int_value();
        Ok((kind, plan, Some(RangeSrc { call, args })))
    }

    /// [`try_lower_collection_call`] once the moves are safe.
    /// A fused loop's first collection, planned for its shape: the
    /// parse-num probe reads the collection value, so a probed `mapv`
    /// keeps the materialized path (`rt_n_iter_plan`); anything else
    /// goes through [`Self::emit_coll_plan`].
    fn plan_first_coll<'a>(
        &mut self,
        f: &mut FnCtx<'ctx>,
        hl: &HofLoop<'a>,
        base: usize,
        coll: PointerValue<'ctx>,
    ) -> Result<
        (
            IntValue<'ctx>,
            PointerValue<'ctx>,
            Option<RangeSrc<'a, 'ctx>>,
            Option<u8>,
        ),
        Unsupported,
    > {
        let probe = (hl.kind == HofKind::Collect && hl.coll2.is_none())
            .then(|| parse_num_arity(hl.arity, base))
            .flatten();
        if probe.is_none() {
            let (kind, plan, rsrc) = self.emit_coll_plan(f, hl.coll, coll)?;
            return Ok((kind, plan, rsrc, None));
        }
        self.lower(f, hl.coll, coll)?;
        let (kind, plan) = self.emit_iter_plan(f, coll);
        Ok((kind, plan, None, probe))
    }

    /// The general block's range materializations: every range source
    /// that skipped its value builds it here, once, over the already
    /// lowered argument slots (moved into the call). Returns the
    /// argument slots for the caller to free.
    fn materialize_range_srcs(
        &mut self,
        f: &mut FnCtx<'ctx>,
        rsrc1: Option<&RangeSrc<'_, 'ctx>>,
        rsrc2: Option<&RangeSrc<'_, 'ctx>>,
        coll: PointerValue<'ctx>,
        coll2: Option<PointerValue<'ctx>>,
    ) -> Vec<PointerValue<'ctx>> {
        let mut range_args: Vec<PointerValue<'ctx>> = Vec::new();
        let pairs = [(rsrc1, Some(coll)), (rsrc2, coll2)];
        for (rs, dest) in pairs
            .into_iter()
            .filter_map(|(rs, dest)| Some((rs?, dest?)))
        {
            self.core_call_owned(f, rs.call, &rs.args, dest);
            range_args.extend_from_slice(&rs.args);
        }
        range_args
    }

    /// Fuse a reduce whose body applies one pure 2x2 Double transform to
    /// two columns of every row. The runtime validates the entire matrix
    /// before writing, so any miss can run the original loop unchanged.
    fn try_lower_pair_linear_matrix_hof(
        &mut self,
        f: &mut FnCtx<'ctx>,
        hl: &HofLoop<'_>,
        base: usize,
        target: PairLinearTarget<'ctx>,
        st: &LoopState<'ctx>,
    ) -> Result<bool, Unsupported> {
        let PairLinearTarget { acc, dest, done } = target;
        let Some(update) = pair_linear_matrix_transform(f, hl, base) else {
            return Ok(false);
        };
        if !pair_linear_key_supported(f, update.column1, base)
            || !pair_linear_key_supported(f, update.column2, base)
        {
            return Ok(false);
        }

        let slow = self.ctx.append_basic_block(f.func, "pair_linear_slow");
        let range = self.ctx.append_basic_block(f.func, "pair_linear_range");
        let is_range = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                st.kind,
                self.i8t.const_int(2, false),
                "pair_linear_is_range",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(is_range, range, slow)
            .expect("br");

        self.builder.position_at_end(range);
        let column1 = self.emit_pair_int_index(f, update.column1, slow);
        let column2 = self.emit_pair_int_index(f, update.column2, slow);
        let mut double_locals = HashMap::new();
        let coefficients = update.coefficients.map(|coefficient| {
            self.emit_pair_double_coefficient(f, coefficient, slow, &mut double_locals)
        });
        let status = self
            .call(
                "rt_n_matrix_pair_linear_update",
                Some(self.i8t),
                &[
                    acc.into(),
                    st.start.into(),
                    st.step.into(),
                    st.n.into(),
                    column1.into(),
                    column2.into(),
                    coefficients[0].into(),
                    coefficients[1].into(),
                    self.i8t
                        .const_int(u64::from(update.subtract[0]), false)
                        .into(),
                    coefficients[2].into(),
                    coefficients[3].into(),
                    self.i8t
                        .const_int(u64::from(update.subtract[1]), false)
                        .into(),
                ],
            )
            .expect("pair linear matrix update status");
        let hit = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                status,
                self.i8t.const_zero(),
                "pair_linear_hit",
            )
            .expect("cmp");
        let fast = self.ctx.append_basic_block(f.func, "pair_linear_fast");
        self.builder
            .build_conditional_branch(hit, fast, slow)
            .expect("br");
        self.builder.position_at_end(fast);
        self.move_v(f.func, dest, acc);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(slow);
        Ok(true)
    }

    fn emit_pair_int_index(
        &mut self,
        f: &FnCtx<'ctx>,
        expr: &Expr,
        slow: BasicBlock<'ctx>,
    ) -> IntValue<'ctx> {
        let (index, is_int) = self.raw_assoc_pair_index(f, expr);
        let ready = self
            .ctx
            .append_basic_block(f.func, "pair_linear_index_ready");
        self.builder
            .build_conditional_branch(is_int, ready, slow)
            .expect("br");
        self.builder.position_at_end(ready);
        index
    }

    fn emit_pair_double_coefficient(
        &mut self,
        f: &FnCtx<'ctx>,
        coefficient: PairCoefficient,
        slow: BasicBlock<'ctx>,
        locals: &mut HashMap<usize, inkwell::values::FloatValue<'ctx>>,
    ) -> inkwell::values::FloatValue<'ctx> {
        match coefficient {
            PairCoefficient::Literal(value) => self.ctx.f64_type().const_float(value),
            PairCoefficient::Local(index) => {
                if let Some(value) = locals.get(&index).copied() {
                    return value;
                }
                let slot = self
                    .local_slot(f, index)
                    .expect("stable pair coefficient is visible");
                let is_double = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        self.tag(slot),
                        self.i8t.const_int(3, false),
                        "pair_linear_coefficient_double",
                    )
                    .expect("cmp");
                let ready = self
                    .ctx
                    .append_basic_block(f.func, "pair_linear_coefficient_ready");
                self.builder
                    .build_conditional_branch(is_double, ready, slow)
                    .expect("br");
                self.builder.position_at_end(ready);
                let value = self.double_payload(slot);
                locals.insert(index, value);
                value
            }
        }
    }

    fn lower_hof_loop(
        &mut self,
        f: &mut FnCtx<'ctx>,
        hl: &HofLoop<'_>,
        base: usize,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let acc = self.slot(f);
        if let Some(init) = hl.init {
            self.lower(f, init, acc)?;
        }
        let coll = self.slot(f);
        let (kind1, plan1, rsrc1, probe) = self.plan_first_coll(f, hl, base, coll)?;
        let mut coll2 = None;
        let mut plan2 = None;
        let mut rsrc2 = None;
        if let Some(c2) = hl.coll2 {
            let s = self.slot(f);
            let (k, p, r) = self.emit_coll_plan(f, c2, s)?;
            coll2 = Some(s);
            plan2 = Some((k, p));
            rsrc2 = r;
        }
        let done = self.ctx.append_basic_block(f.func, "loop_done");
        self.emit_char_filter_probe(f, hl, base, coll, dest, done);
        if let Some(mode) = probe {
            self.emit_parse_num_probe(f, coll, mode, dest, done);
        }
        let direct = self.ctx.append_basic_block(f.func, "loop_direct");
        let general = self.ctx.append_basic_block(f.func, "loop_general");
        let mut is_direct = self
            .builder
            .build_int_compare(IntPredicate::NE, kind1, self.i8t.const_zero(), "direct")
            .expect("cmp");
        if let Some((k2, _)) = plan2 {
            let d2 = self
                .builder
                .build_int_compare(IntPredicate::NE, k2, self.i8t.const_zero(), "direct2")
                .expect("cmp");
            is_direct = self
                .builder
                .build_and(is_direct, d2, "both_direct")
                .expect("and");
        }
        self.builder
            .build_conditional_branch(is_direct, direct, general)
            .expect("br");
        self.builder.position_at_end(direct);
        let (state, state2) = self.load_hof_states(acc, coll, (kind1, plan1), coll2, plan2);
        if hl.kind == HofKind::Reduce && hl.init.is_none() {
            // `(reduce f xs)` over no items is `(f)`: the general path.
            let go = self.ctx.append_basic_block(f.func, "reduce_go");
            let empty = self
                .builder
                .build_int_compare(IntPredicate::SLE, state.n, self.i64t.const_zero(), "empty")
                .expect("cmp");
            self.builder
                .build_conditional_branch(empty, general, go)
                .expect("br");
            self.builder.position_at_end(go);
        }
        self.try_lower_pair_linear_matrix_hof(
            f,
            hl,
            base,
            PairLinearTarget { acc, dest, done },
            &state,
        )?;
        self.try_lower_scalar_hof(f, hl, base, acc, &state, state2.as_ref(), dest, done)?;
        self.init_hof_acc(f.func, hl.kind, hl.init.is_some(), acc, state.n);
        self.emit_hof_direct(f, hl, base, &state, state2.as_ref(), dest)?;
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(general);
        let range_args =
            self.materialize_range_srcs(f, rsrc1.as_ref(), rsrc2.as_ref(), coll, coll2);
        self.emit_hof_general(f, hl, base, &state, state2.as_ref(), dest)?;
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &[coll, acc]);
        if let Some(c2) = coll2 {
            self.free_slots(f, &[c2]);
        }
        self.free_slots(f, &range_args);
        Ok(())
    }

    fn init_hof_acc(
        &self,
        func: FunctionValue<'ctx>,
        kind: HofKind,
        has_init: bool,
        acc: PointerValue<'ctx>,
        cap: IntValue<'ctx>,
    ) {
        match kind {
            HofKind::Collect => {
                self.call(
                    "rt_n_vec_new",
                    None,
                    &[acc.into(), cap.into(), self.i8t.const_zero().into()],
                );
            }
            HofKind::FilterCollect => {
                self.call(
                    "rt_n_vec_new",
                    None,
                    &[
                        acc.into(),
                        self.i64t.const_zero().into(),
                        self.i8t.const_zero().into(),
                    ],
                );
            }
            HofKind::CountFilter => {
                self.write_int(func, acc, self.i64t.const_zero());
            }
            HofKind::Sum if !has_init => {
                self.write_int(func, acc, self.i64t.const_zero());
            }
            HofKind::Some => self.write_tag(acc, 0),
            HofKind::Every => {
                self.write_bool(func, acc, self.ctx.bool_type().const_int(1, false));
            }
            HofKind::Each | HofKind::Sum | HofKind::Reduce => {}
        }
    }

    /// The inline loop of [`try_lower_collection_call`] over a vector (items by
    /// index) or a long range (items by arithmetic): binds the params,
    /// lowers the body with its own moves (a param or a body local may be
    /// moved; an enclosing local is read afresh every item), and folds the
    /// result into the accumulator. Leaves the loop's value in `dest`.
    fn emit_hof_direct(
        &mut self,
        f: &mut FnCtx<'ctx>,
        hl: &HofLoop<'_>,
        base: usize,
        st: &LoopState<'ctx>,
        st2: Option<&LoopState<'ctx>>,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let i_ptr = self.entry_alloca(f, self.i64t, "loop_i");
        let cur_ptr = self.entry_alloca(f, self.i64t, "loop_cur");
        self.builder
            .build_store(i_ptr, self.i64t.const_zero())
            .expect("store");
        self.builder.build_store(cur_ptr, st.start).expect("store");
        let cur2_ptr = st2.map(|s2| {
            let p = self.entry_alloca(f, self.i64t, "loop_cur2");
            self.builder.build_store(p, s2.start).expect("store");
            p
        });
        let head = self.ctx.append_basic_block(f.func, "loop_head");
        let body = self.ctx.append_basic_block(f.func, "loop_body");
        let exit = self.ctx.append_basic_block(f.func, "loop_exit");
        self.builder.build_unconditional_branch(head).expect("br");
        self.builder.position_at_end(head);
        let i = self
            .builder
            .build_load(self.i64t, i_ptr, "i")
            .expect("load")
            .into_int_value();
        let more = self
            .builder
            .build_int_compare(IntPredicate::SLT, i, st.n, "more")
            .expect("cmp");
        self.builder
            .build_conditional_branch(more, body, exit)
            .expect("br");
        self.builder.position_at_end(body);
        let item = self.slot(f);
        let kv = match kv_item(hl) {
            Some(at) => {
                let (k, v) = (self.slot(f), self.slot(f));
                self.emit_loop_item_kv(f, st, item, (k, v), i, cur_ptr);
                Some((at, k, v))
            }
            None => {
                self.emit_loop_item(f, st, item, i, cur_ptr);
                None
            }
        };
        let mut items = vec![item];
        if let (Some(s2), Some(c2p)) = (st2, cur2_ptr) {
            let item2 = self.slot(f);
            self.emit_loop_item(f, s2, item2, i, c2p);
            items.push(item2);
        }
        let next = self
            .builder
            .build_int_add(i, self.i64t.const_int(1, false), "i_next")
            .expect("add");
        self.builder.build_store(i_ptr, next).expect("store");
        if hl.kind == HofKind::Reduce && hl.init.is_none() {
            // `(reduce f xs)` folds from the first item (#271).
            let is_first = self
                .builder
                .build_int_compare(IntPredicate::EQ, i, self.i64t.const_zero(), "first")
                .expect("cmp");
            let first_b = self.ctx.append_basic_block(f.func, "reduce_first");
            let fold_b = self.ctx.append_basic_block(f.func, "reduce_fold");
            self.builder
                .build_conditional_branch(is_first, first_b, fold_b)
                .expect("br");
            self.builder.position_at_end(first_b);
            self.move_v(f.func, st.acc, item);
            self.builder.build_unconditional_branch(head).expect("br");
            self.builder.position_at_end(fold_b);
        }
        let params = match hl.kind {
            HofKind::Reduce => vec![st.acc, item],
            _ => items.clone(),
        };
        let res = self.slot(f);
        self.lower_inline_body(
            f,
            hl.arity,
            (base, &params),
            hl.kind != HofKind::FilterCollect,
            kv,
            res,
        )?;
        let first_sum = (hl.kind == HofKind::Sum && hl.init.is_none()).then_some(i);
        self.emit_hof_fold(f, hl.kind, st.acc, &items, res, first_sum, head, exit);
        self.builder.position_at_end(exit);
        f.free_slots.extend_from_slice(&items);
        f.free_slots.push(res);
        match hl.kind {
            HofKind::Each => self.write_nil(f.func, dest),
            HofKind::Collect | HofKind::FilterCollect => {
                self.call("rt_n_vec_done", None, &[dest.into(), st.acc.into()]);
            }
            HofKind::CountFilter
            | HofKind::Some
            | HofKind::Every
            | HofKind::Sum
            | HofKind::Reduce => {
                self.move_v(f.func, dest, st.acc);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_hof_fold(
        &self,
        f: &FnCtx<'ctx>,
        kind: HofKind,
        acc: PointerValue<'ctx>,
        items: &[PointerValue<'ctx>],
        res: PointerValue<'ctx>,
        first_sum: Option<IntValue<'ctx>>,
        head: BasicBlock<'ctx>,
        exit: BasicBlock<'ctx>,
    ) {
        let func = f.func;
        let item = items[0];
        match kind {
            HofKind::Each => {
                self.drop_and_nil_slots(func, &[res]);
                self.drop_and_nil_slots(func, items);
                self.builder.build_unconditional_branch(head).expect("br");
            }
            HofKind::Collect => {
                self.call("rt_n_vec_push", None, &[acc.into(), res.into()]);
                self.drop_and_nil_slots(func, items);
                self.builder.build_unconditional_branch(head).expect("br");
            }
            HofKind::FilterCollect => {
                let ok = self.truthy(res);
                self.drop_and_nil_slots(func, &[res]);
                let keep_b = self.ctx.append_basic_block(func, "filter_keep");
                let next_b = self.ctx.append_basic_block(func, "filter_next");
                self.builder
                    .build_conditional_branch(ok, keep_b, next_b)
                    .expect("br");
                self.builder.position_at_end(keep_b);
                self.call("rt_n_vec_push", None, &[acc.into(), item.into()]);
                self.builder.build_unconditional_branch(next_b).expect("br");
                self.builder.position_at_end(next_b);
                self.drop_and_nil_slots(func, &[item]);
                self.builder.build_unconditional_branch(head).expect("br");
            }
            HofKind::CountFilter => {
                let ok = self.truthy(res);
                let inc = self
                    .builder
                    .build_int_z_extend(ok, self.i64t, "inc")
                    .expect("zext");
                let cur = self.int_payload(acc);
                let next_c = self.builder.build_int_add(cur, inc, "cnt").expect("add");
                self.builder
                    .build_store(self.byte_at(acc, 8), next_c)
                    .expect("store");
                self.drop_and_nil_slots(func, &[res, item]);
                self.builder.build_unconditional_branch(head).expect("br");
            }
            HofKind::Some => {
                let ok = self.truthy(res);
                self.drop_and_nil_slots(func, &[item]);
                let hit_b = self.ctx.append_basic_block(func, "some_hit");
                let miss_b = self.ctx.append_basic_block(func, "some_miss");
                self.builder
                    .build_conditional_branch(ok, hit_b, miss_b)
                    .expect("br");
                self.builder.position_at_end(hit_b);
                self.move_v(func, acc, res);
                self.builder.build_unconditional_branch(exit).expect("br");
                self.builder.position_at_end(miss_b);
                self.drop_and_nil_slots(func, &[res]);
                self.builder.build_unconditional_branch(head).expect("br");
            }
            HofKind::Every => {
                let ok = self.truthy(res);
                self.drop_and_nil_slots(func, &[res, item]);
                let fail_b = self.ctx.append_basic_block(func, "every_fail");
                self.builder
                    .build_conditional_branch(ok, head, fail_b)
                    .expect("br");
                self.builder.position_at_end(fail_b);
                self.write_bool(func, acc, self.ctx.bool_type().const_zero());
                self.builder.build_unconditional_branch(exit).expect("br");
            }
            HofKind::Sum => {
                self.drop_and_nil_slots(func, items);
                if let Some(i) = first_sum {
                    let is_first = self
                        .builder
                        .build_int_compare(IntPredicate::EQ, i, self.i64t.const_zero(), "sum_first")
                        .expect("cmp");
                    let set_b = self.ctx.append_basic_block(func, "sum_set");
                    let add_b = self.ctx.append_basic_block(func, "sum_add");
                    self.builder
                        .build_conditional_branch(is_first, set_b, add_b)
                        .expect("br");
                    self.builder.position_at_end(set_b);
                    self.move_v(func, acc, res);
                    self.builder.build_unconditional_branch(head).expect("br");
                    self.builder.position_at_end(add_b);
                }
                let st = self
                    .call("rt_n_add_acc", Some(self.i32t), &[acc.into(), res.into()])
                    .expect("st");
                self.check(f, st);
                self.builder.build_unconditional_branch(head).expect("br");
            }
            HofKind::Reduce => {
                self.move_v(func, acc, res);
                self.drop_and_nil_slots(func, &[item]);
                let stop = self
                    .call("rt_n_unreduce", Some(self.i8t), &[acc.into()])
                    .expect("stop");
                let stopped = self
                    .builder
                    .build_int_compare(IntPredicate::NE, stop, self.i8t.const_zero(), "stopped")
                    .expect("cmp");
                self.builder
                    .build_conditional_branch(stopped, exit, head)
                    .expect("br");
            }
        }
    }

    /// `item =` the loop's `i`th item: a vector's element (by index), or a
    /// long range's current value (then advanced by its step; wrapping, so
    /// the never-used value after the last cannot trap).
    fn emit_loop_item(
        &mut self,
        f: &FnCtx<'ctx>,
        st: &LoopState<'ctx>,
        item: PointerValue<'ctx>,
        i: IntValue<'ctx>,
        cur_ptr: PointerValue<'ctx>,
    ) {
        let vec_b = self.ctx.append_basic_block(f.func, "loop_vec_item");
        let range_b = self.ctx.append_basic_block(f.func, "loop_range_item");
        let got = self.ctx.append_basic_block(f.func, "loop_item");
        let is_vec = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                st.kind,
                self.i8t.const_int(1, false),
                "is_vec",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(is_vec, vec_b, range_b)
            .expect("br");
        self.builder.position_at_end(vec_b);
        self.emit_indexed_item(f, st, item, i, got);
        self.builder.build_unconditional_branch(got).expect("br");
        self.builder.position_at_end(range_b);
        let cur = self
            .builder
            .build_load(self.i64t, cur_ptr, "cur")
            .expect("load")
            .into_int_value();
        self.write_int(f.func, item, cur);
        let after = self
            .builder
            .build_int_add(cur, st.step, "cur_next")
            .expect("add");
        self.builder.build_store(cur_ptr, after).expect("store");
        self.builder.build_unconditional_branch(got).expect("br");
        self.builder.position_at_end(got);
    }

    /// For an indexed plan, `start` and `step` hold the data address
    /// and element tag. The loop retains `coll` and bounds `i` by the
    /// shortest source, including for a window with a nonzero offset.
    fn emit_indexed_item(
        &self,
        f: &FnCtx<'ctx>,
        st: &LoopState<'ctx>,
        item: PointerValue<'ctx>,
        i: IntValue<'ctx>,
        got: BasicBlock<'ctx>,
    ) {
        let bytes = self.ctx.append_basic_block(f.func, "loop_ascii");
        let numbers = self.ctx.append_basic_block(f.func, "loop_number");
        let other = self.ctx.append_basic_block(f.func, "loop_indexed");
        let tag = st.step;
        self.builder
            .build_switch(
                tag,
                other,
                &[
                    (self.i64t.const_int(TAG_CHAR, false), bytes),
                    (self.i64t.const_int(TAG_INT, false), numbers),
                    (self.i64t.const_int(3, false), numbers),
                ],
            )
            .expect("switch");

        self.builder.position_at_end(bytes);
        let at = self
            .builder
            .build_int_add(st.start, i, "byte_at")
            .expect("add");
        let ptr = self
            .builder
            .build_int_to_ptr(at, self.ptr, "byte_ptr")
            .expect("ptr");
        let cp = self
            .builder
            .build_int_z_extend(self.load_i8(ptr), self.i32t, "ascii")
            .expect("zext");
        self.write_char(f.func, item, cp);
        self.builder.build_unconditional_branch(got).expect("br");

        self.builder.position_at_end(numbers);
        let offset = self
            .builder
            .build_left_shift(i, self.i64t.const_int(3, false), "offset")
            .expect("shl");
        let at = self
            .builder
            .build_int_add(st.start, offset, "number_at")
            .expect("add");
        let ptr = self
            .builder
            .build_int_to_ptr(at, self.ptr, "number_ptr")
            .expect("ptr");
        let bits = self
            .builder
            .build_load(self.i64t, ptr, "bits")
            .expect("load");
        self.drop_v(f.func, item);
        let tag = self
            .builder
            .build_int_truncate(tag, self.i8t, "number_tag")
            .expect("trunc");
        self.builder.build_store(item, tag).expect("store");
        self.builder
            .build_store(self.byte_at(item, 8), bits)
            .expect("store");
        self.builder.build_unconditional_branch(got).expect("br");

        self.builder.position_at_end(other);
        self.call(
            "rt_n_vec_item",
            None,
            &[item.into(), st.coll.into(), i.into()],
        );
    }

    /// [`Self::emit_loop_item`] for an item unpacked as `[k v]` (see
    /// [`kv_item`]): an indexed map's entry writes its key and value
    /// straight into `k` and `v`, no entry built; any other item (a
    /// vector's, a range's long) unpacks through `nth` as written.
    fn emit_loop_item_kv(
        &mut self,
        f: &mut FnCtx<'ctx>,
        st: &LoopState<'ctx>,
        item: PointerValue<'ctx>,
        (k, v): (PointerValue<'ctx>, PointerValue<'ctx>),
        i: IntValue<'ctx>,
        cur_ptr: PointerValue<'ctx>,
    ) {
        let vec_b = self.ctx.append_basic_block(f.func, "kv_vec_item");
        let range_b = self.ctx.append_basic_block(f.func, "kv_range_item");
        let got = self.ctx.append_basic_block(f.func, "kv_item");
        let unpack = self.ctx.append_basic_block(f.func, "kv_unpack");
        let done = self.ctx.append_basic_block(f.func, "kv_done");
        let is_vec = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                st.kind,
                self.i8t.const_int(1, false),
                "is_vec",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(is_vec, vec_b, range_b)
            .expect("br");
        self.builder.position_at_end(vec_b);
        let direct = self
            .call(
                "rt_n_vec_item_kv",
                Some(self.i8t),
                &[k.into(), v.into(), item.into(), st.coll.into(), i.into()],
            )
            .expect("kv");
        let from_vec = self.builder.get_insert_block().expect("block");
        self.builder.build_unconditional_branch(got).expect("br");
        self.builder.position_at_end(range_b);
        let cur = self
            .builder
            .build_load(self.i64t, cur_ptr, "cur")
            .expect("load")
            .into_int_value();
        self.write_int(f.func, item, cur);
        let after = self
            .builder
            .build_int_add(cur, st.step, "cur_next")
            .expect("add");
        self.builder.build_store(cur_ptr, after).expect("store");
        // `write_int` may end in a block of its own: the phi names the
        // blocks that actually branch here.
        let from_range = self.builder.get_insert_block().expect("block");
        self.builder.build_unconditional_branch(got).expect("br");
        self.builder.position_at_end(got);
        let phi = self.builder.build_phi(self.i8t, "kv_direct").expect("phi");
        phi.add_incoming(&[(&direct, from_vec), (&self.i8t.const_zero(), from_range)]);
        let unpacked = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                phi.as_basic_value().into_int_value(),
                self.i8t.const_zero(),
                "kv_unpacked",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(unpacked, done, unpack)
            .expect("br");
        self.builder.position_at_end(unpack);
        self.emit_nth_nil(f, k, item, 0);
        self.emit_nth_nil(f, v, item, 1);
        self.drop_and_nil_slots(f.func, &[item]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    /// Lower a literal `fn` arity's body in place, its params bound to
    /// `params` like a `let` (at env index `base` onward, where the
    /// analyzer placed them) and the body's own last uses as its moves.
    fn lower_inline_body(
        &mut self,
        f: &mut FnCtx<'ctx>,
        arity: &Arity,
        (base, params): (usize, &[PointerValue<'ctx>]),
        own_params: bool,
        kv: Option<(usize, PointerValue<'ctx>, PointerValue<'ctx>)>,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let mut bindings = Vec::new();
        for (at, (pattern, &param)) in arity.fixed.iter().zip(params).enumerate() {
            // A `[k v]` item already unpacked (see `emit_loop_item_kv`).
            if let Some((_, k, v)) = kv.filter(|kv| kv.0 == at) {
                f.env.push(Some(LocalRef::Slot(k)));
                f.env.push(Some(LocalRef::Slot(v)));
                bindings.extend([k, v]);
                continue;
            }
            // A destructured item or accumulator (`[k v]`, `{:keys …}`)
            // binds out of its slot like a `let`; an owned one is spent
            // there, a filter's item stays for collecting.
            let bound = match pattern {
                Pattern::Symbol(_) => {
                    f.env.push(Some(LocalRef::Slot(param)));
                    continue;
                }
                Pattern::Vec(v) => self.bind_vec(f, v, param)?,
                Pattern::Map(m) => self.bind_map(f, m, pattern, param)?,
            };
            bindings.extend(bound);
            if own_params {
                self.drop_and_nil_slots(f.func, &[param]);
            }
        }
        let owned: Vec<usize> = if own_params {
            (base..f.env.len()).collect()
        } else {
            Vec::new()
        };
        let moves = collect_body_moves(&arity.body, base, &f.env, &owned);
        let saved = std::mem::replace(&mut f.moves, moves);
        let lowered = self.lower_body(f, &arity.body, dest);
        f.moves = saved;
        f.env.truncate(base);
        self.free_slots(f, &bindings);
        lowered
    }

    /// The general path of [`try_lower_collection_call`]: the `fn` as a closure,
    /// then the original core calls (`map` then `dorun` / `vec` / `into`,
    /// or `mapv` / `reduce`) over the evaluated collection.
    fn emit_hof_general(
        &mut self,
        f: &mut FnCtx<'ctx>,
        hl: &HofLoop<'_>,
        base: usize,
        state: &LoopState<'ctx>,
        state2: Option<&LoopState<'ctx>>,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let closure = self.slot(f);
        match hl.eta {
            Some(fe) => self.lower(f, fe, closure)?,
            None => self.make_closure(f, hl.fun, base, closure)?,
        }
        let mut args = vec![closure];
        let folds_items =
            hl.kind == HofKind::Reduce || (hl.kind == HofKind::Sum && hl.outer.is_none());
        if folds_items && hl.init.is_some() {
            args.push(state.acc);
        }
        args.push(state.coll);
        if let Some(second) = state2 {
            args.push(second.coll);
        }
        let Some((outer, prefix)) = hl.outer else {
            self.core_call_owned(f, hl.inner, &args, dest);
            return Ok(());
        };
        let seq = self.slot(f);
        self.core_call_owned(f, hl.inner, &args, seq);
        let mut outer_args = Vec::new();
        if let Some(p) = prefix {
            let s = self.slot(f);
            self.lower(f, p, s)?;
            outer_args.push(s);
        }
        if hl.kind == HofKind::Sum && hl.init.is_some() {
            outer_args.push(state.acc);
        }
        outer_args.push(seq);
        self.core_call_owned(f, outer, &outer_args, dest);
        Ok(())
    }

    /// `dest = (var args…)` through the core var's native, the `args`
    /// slots moved over (left nil), as the original call took its
    /// temporaries: a `map` seq reaches `dorun` / `vec` uniquely held, so
    /// the walk can fuse it (`walk_sole_map`).
    fn core_call_owned(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        args: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
    ) {
        let (k, op) = self.own_target(call, args.len());
        self.core_own_args(f, k, op, args, dest);
    }

    /// `call`'s var index and owned/inline op for `n` args (`u32::MAX`:
    /// the var's native).
    fn own_target(&mut self, call: &clj_eval::expr::DirectCall, n: usize) -> (u64, u32) {
        let name = call.var.sym.name();
        let op = native_abi::own_op(name, n)
            .or_else(|| native_abi::inline_op(name, n))
            .unwrap_or(u32::MAX);
        (self.var_of(&call.var), op)
    }

    /// [`core_call_owned`](Self::core_call_owned) by var index and op.
    fn core_own_args(
        &mut self,
        f: &mut FnCtx<'ctx>,
        k: u64,
        op: u32,
        args: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
    ) {
        let n = args.len();
        let (arr, elems) = self.slot_array(f, n);
        for (e, a) in elems.iter().zip(args) {
            self.move_v(f.func, *e, *a);
        }
        let aref = self.slots_ref(f, arr, n);
        let st = self
            .call(
                "rt_n_core_own",
                Some(self.i32t),
                &[
                    dest.into(),
                    self.i32t.const_int(u64::from(op), false).into(),
                    self.u64c(k),
                    aref.into(),
                ],
            )
            .expect("st");
        self.check(f, st);
        self.free_slot_array(f, arr, elems);
    }

    fn lower_direct_with(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        bc_override: Option<&'static str>,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if !self.inline_arith {
            return self.lower_direct_owned(f, call, dest);
        }
        let n = call.args.len();
        let fast = fast_op(call.fast, n);
        let ns = call.var.sym.namespace();
        let name = call.var.sym.name();
        let core_name = (ns == Some("clojure.core")).then(|| name.to_owned());
        if self.try_lower_get_in2_call(f, call, core_name.as_deref(), dest)? {
            return Ok(());
        }
        let k = self.var_of(&call.var);
        let bc_sym = bc_override.or_else(|| {
            (fast.is_none() && self.use_bitcode)
                .then(|| clj_bc::bc_ns_op_symbol(ns, name, n))
                .flatten()
        });
        if self.try_lower_cached_sort(f, call, k, core_name.as_deref(), bc_sym, fast, dest)? {
            return Ok(());
        }
        if bc_sym.is_none() && fast.is_none() && is_direct_moving(f, call, core_name.as_deref()) {
            return self.lower_direct_moving(f, call, k, core_name.as_deref(), dest);
        }
        let (refs, temps, moved, borrowed) =
            self.direct_arg_refs(f, core_name.as_deref(), &call.args, dest)?;
        let slow = self.ctx.append_basic_block(f.func, "native_slow");
        let done = self.ctx.append_basic_block(f.func, "native_done");
        self.emit_direct_inline(
            f,
            fast,
            core_name.as_deref(),
            bc_sym,
            &refs,
            dest,
            slow,
            done,
        );
        self.emit_direct_with_slow(
            f,
            core_name.as_deref(),
            n,
            borrowed,
            &refs,
            &temps,
            &moved,
            k,
            dest,
            slow,
            done,
        );
        self.free_slots(f, &temps);
        self.drop_and_nil_slots(f.func, &moved);
        Ok(())
    }

    /// The slow path of [`lower_direct_with`](Self::lower_direct_with):
    /// the owned `count` path takes its single argument, anything else
    /// the direct slow path over the borrowed arguments.
    #[allow(clippy::too_many_arguments)]
    fn emit_direct_with_slow(
        &mut self,
        f: &mut FnCtx<'ctx>,
        core_name: Option<&str>,
        n: usize,
        borrowed: bool,
        refs: &[PointerValue<'ctx>],
        temps: &[PointerValue<'ctx>],
        moved: &[PointerValue<'ctx>],
        k: u64,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        // The owned `count` slow path takes its arg: never a read chain's
        // pointer into another collection's storage.
        let owned_count = core_name == Some("count") && n == 1 && !borrowed;
        if owned_count && (temps.len() + moved.len() == 1) {
            self.emit_owned_slow1(f, refs[0], k, dest, slow, done);
        } else {
            self.emit_direct_slow(f, refs, k, n, core_name, dest, slow, done);
        }
    }

    fn emit_owned_slow1(
        &mut self,
        f: &FnCtx<'ctx>,
        arg: PointerValue<'ctx>,
        k: u64,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        self.builder.position_at_end(slow);
        let aref = self.slots_ref(f, arg, 1);
        let st = self
            .call(
                "rt_n_core_own",
                Some(self.i32t),
                &[
                    dest.into(),
                    self.i32t.const_int(u64::from(u32::MAX), false).into(),
                    self.u64c(k),
                    aref.into(),
                ],
            )
            .expect("st");
        self.check(f, st);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    /// The fast path of a direct-native call: an intrinsic, `FastArith`,
    /// or bitcode helper op that falls through to `done`, else a branch to `slow`.
    #[allow(clippy::too_many_arguments)]
    fn emit_direct_inline(
        &mut self,
        f: &mut FnCtx<'ctx>,
        fast: Option<clj_eval::ext::FastArith>,
        core_name: Option<&str>,
        bc_override: Option<&'static str>,
        refs: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let bc_sym = if bc_override.is_some() {
            bc_override
        } else if fast.is_none() && self.use_bitcode {
            core_name.and_then(|name| clj_bc::bc_op_symbol(name, refs.len()))
        } else {
            None
        };
        let bc_block = bc_sym.map(|_| self.ctx.append_basic_block(f.func, "bc_try"));
        let miss = bc_block.unwrap_or(slow);
        let inline = match (fast, core_name) {
            (None, Some(name)) => self.lower_intrinsic(f, name, refs, dest, miss, done),
            _ => false,
        };
        if !inline {
            match fast {
                Some(op) => self.lower_fast_arith(f, op, refs, dest, slow, done),
                None => {
                    self.builder.build_unconditional_branch(miss).expect("br");
                }
            }
        }
        if let (Some(sym), Some(bb)) = (bc_sym, bc_block) {
            self.emit_bc_op(f.func, bb, sym, refs, dest, slow, done);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_bc_op(
        &self,
        func: FunctionValue<'ctx>,
        bb: BasicBlock<'ctx>,
        shim: &str,
        refs: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        self.builder.position_at_end(bb);
        self.drop_v(func, dest);
        if matches!(shim, "rt_bc_2_nth" | "rt_bc_3_nth") {
            self.emit_nth_flat(func, refs, dest, done);
        }
        let mut call_args: Vec<BasicMetadataValueEnum> = vec![dest.into()];
        call_args.extend(refs.iter().map(|r| BasicMetadataValueEnum::from(*r)));
        if matches!(
            shim,
            "rt_bc_1_count" | "rt_bc_2_nth" | "rt_bc_2_get" | "rt_bc_3_nth" | "rt_bc_3_get"
        ) {
            let probe = self.helper("rt_n_str_ascii", Some(self.i8t.into()), &[self.ptr.into()]);
            call_args.push(probe.as_global_value().as_pointer_value().into());
        }
        let ok = self.call(shim, Some(self.i8t), &call_args).expect("ok");
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "ok")
            .expect("cmp");
        self.builder
            .build_conditional_branch(hit, done, slow)
            .expect("br");
    }

    /// `(nth coll i)`'s front: a flat vector's item straight to `done`
    /// (`rt_bc_nth_flat`, one shared copy, #271), else on to the general
    /// read at the insertion point. Only vectors make the call, so a
    /// string or transient read pays one tag compare.
    fn emit_nth_flat(
        &self,
        func: FunctionValue<'ctx>,
        refs: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let general = self.ctx.append_basic_block(func, "nth_general");
        let flat = self.ctx.append_basic_block(func, "nth_flat");
        let is_vec = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                self.tag(refs[0]),
                self.i8t.const_int(TAG_VECTOR, false),
                "is_vec",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(is_vec, flat, general)
            .expect("br");
        self.builder.position_at_end(flat);
        let ok = self
            .call(
                "rt_bc_nth_flat",
                Some(self.i8t),
                &[dest.into(), refs[0].into(), refs[1].into()],
            )
            .expect("ok");
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "flat")
            .expect("cmp");
        self.builder
            .build_conditional_branch(hit, done, general)
            .expect("br");
        self.builder.position_at_end(general);
    }

    /// A `(sort-by keyfn coll)` call with a literal pure keyfn through
    /// [`lower_cached_sort_by`](Self::lower_cached_sort_by) (`true`),
    /// else `false` to keep the general call lowering (#277). Runs
    /// before the moving-call path (a fn literal is a temporary, so
    /// that path would claim the call first). Needs no bitcode (the
    /// helper is a plain runtime call), so unlike the pair fronts it
    /// also fires for out-of-line builds and the JIT.
    #[allow(clippy::too_many_arguments)]
    fn try_lower_cached_sort(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        k: u64,
        core_name: Option<&str>,
        bc_sym: Option<&'static str>,
        fast: Option<clj_eval::ext::FastArith>,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if bc_sym.is_some() || fast.is_some() {
            return Ok(false);
        }
        let (Some("sort-by"), [fexpr @ Expr::Fn(fun), coll]) = (core_name, call.args.as_slice())
        else {
            return Ok(false);
        };
        if !sort_keyfn_pure(fun) {
            return Ok(false);
        }
        self.lower_cached_sort_by(f, k, fexpr, coll, dest)?;
        Ok(true)
    }

    /// A `(get-in m [k1 k2])` literal-pair call through
    /// [`lower_get_in2`](Self::lower_get_in2) (`true`), else `false` to
    /// keep the general call lowering (#277).
    fn try_lower_get_in2_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        core_name: Option<&str>,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        let (Some("get-in"), [m, Expr::VecLit(ks, None)]) = (core_name, call.args.as_slice())
        else {
            return Ok(false);
        };
        let [k1, k2] = ks.as_slice() else {
            return Ok(false);
        };
        self.lower_get_in2(f, [m, k1, k2], dest)?;
        Ok(true)
    }

    /// A `(sort-by keyfn coll)` call over cached keys (#277): the
    /// closure is built once, then `rt_n_cached_sort_by` projects one
    /// key per item and index-sorts (status 0). Status 2 (small inputs
    /// or a rebound comparator) falls back to the general call over
    /// the same slots; any other status raises.
    fn lower_cached_sort_by(
        &mut self,
        f: &mut FnCtx<'ctx>,
        k: u64,
        fexpr: &Expr,
        coll: &Expr,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let func = f.func;
        let keyslot = self.slot(f);
        self.lower(f, fexpr, keyslot)?;
        let (crefs, ctemps, cmoved) = self.arg_refs(f, [coll].into_iter(), dest)?;
        let slow = self.ctx.append_basic_block(func, "sort_cached_slow");
        let slow_done = self.ctx.append_basic_block(func, "sort_cached_done");
        let done = self.ctx.append_basic_block(func, "native_done");
        self.drop_v(func, dest);
        let st = self
            .call(
                "rt_n_cached_sort_by",
                Some(self.i32t),
                &[dest.into(), keyslot.into(), crefs[0].into()],
            )
            .expect("st");
        let is_ok = self
            .builder
            .build_int_compare(IntPredicate::EQ, st, self.i32t.const_zero(), "cached_ok")
            .expect("cmp");
        let check = self.ctx.append_basic_block(func, "sort_cached_check");
        self.builder
            .build_conditional_branch(is_ok, done, check)
            .expect("br");
        self.builder.position_at_end(check);
        let is_fallback = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                st,
                self.i32t.const_int(2, false),
                "cached_fb",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(is_fallback, slow, f.fail)
            .expect("br");
        let slow_refs = vec![keyslot, crefs[0]];
        self.emit_direct_slow(f, &slow_refs, k, 2, Some("sort-by"), dest, slow, slow_done);
        self.builder.position_at_end(slow_done);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &[keyslot]);
        self.free_slots(f, &ctemps);
        self.drop_and_nil_slots(func, &cmoved);
        Ok(())
    }

    /// `(get-in m [k1 k2])`: evaluate the source and both keys in order,
    /// then borrow them even on a flat-probe miss. `NONE` selects `get-in`
    /// semantics in the nested read helper instead of two `nth` calls.
    fn lower_get_in2(
        &mut self,
        f: &mut FnCtx<'ctx>,
        parts: [&Expr; 3],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let (refs, temps, moved) = self.arg_refs(f, parts.into_iter(), dest)?;
        let func = f.func;
        let done = self.ctx.append_basic_block(func, "get_in2_done");
        if self.use_bitcode {
            let general = self.ctx.append_basic_block(func, "get_in2_general");
            self.drop_v(func, dest);
            let ok = self
                .call(
                    "rt_bc_get_in2_flat",
                    Some(self.i8t),
                    &[dest.into(), refs[0].into(), refs[1].into(), refs[2].into()],
                )
                .expect("ok");
            let hit = self
                .builder
                .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "flat")
                .expect("cmp");
            self.builder
                .build_conditional_branch(hit, done, general)
                .expect("br");
            self.builder.position_at_end(general);
        }
        let st = self
            .call(
                "rt_n_nth2",
                Some(self.i32t),
                &[
                    dest.into(),
                    self.u64c(NONE),
                    refs[0].into(),
                    refs[1].into(),
                    refs[2].into(),
                ],
            )
            .expect("get-in status");
        self.check(f, st);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        self.free_slots(f, &temps);
        self.drop_and_nil_slots(func, &moved);
        Ok(())
    }

    /// Two adjacent literal two-key `get-in` bindings that share their
    /// matrix and row. Flat rows answer both reads through one bitcode call;
    /// a miss evaluates the original reads in order.
    fn lower_get_in2_pair(
        &mut self,
        f: &mut FnCtx<'ctx>,
        parts: [&Expr; 4],
        first: &Expr,
        second: &Expr,
        dest1: PointerValue<'ctx>,
        dest2: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let mut inputs = Vec::with_capacity(parts.len());
        let mut temps = Vec::new();
        for expr in parts {
            match expr {
                Expr::Local(i) => {
                    let src = self.local_slot(f, *i).expect("stable local is visible");
                    inputs.push(src);
                }
                _ => {
                    let slot = self.slot(f);
                    self.lower(f, expr, slot)?;
                    inputs.push(slot);
                    temps.push(slot);
                }
            }
        }

        let func = f.func;
        let slow = self.ctx.append_basic_block(func, "get_in2_pair_slow");
        let done = self.ctx.append_basic_block(func, "get_in2_pair_done");
        let hit = self
            .call(
                "rt_bc_get_in2_pair_flat",
                Some(self.i8t),
                &[
                    dest1.into(),
                    dest2.into(),
                    inputs[0].into(),
                    inputs[1].into(),
                    inputs[2].into(),
                    inputs[3].into(),
                ],
            )
            .expect("paired get-in hit");
        let fast = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                hit,
                self.i8t.const_zero(),
                "get_in2_pair_hit",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(fast, done, slow)
            .expect("br");

        self.builder.position_at_end(slow);
        self.lower(f, first, dest1)?;
        self.lower(f, second, dest2)?;
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(done);
        self.free_slots(f, &temps);
        Ok(())
    }

    /// The slow path of a direct-native call: the VM's inline op over the
    /// borrowed args, else the native (args cloned only there). 1-3 args
    /// go as direct operands; more through a slice.
    #[allow(clippy::too_many_arguments)]
    fn emit_direct_slow(
        &mut self,
        f: &mut FnCtx<'ctx>,
        refs: &[PointerValue<'ctx>],
        k: u64,
        n: usize,
        core_name: Option<&str>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        self.builder.position_at_end(slow);
        let op = core_name
            .and_then(|name| native_abi::inline_op(name, n))
            .unwrap_or(u32::MAX);
        let st = if op == u32::MAX {
            let s = self.refs_slice(f, refs);
            self.call(
                "rt_n_core_call",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), s.into()],
            )
            .expect("st")
        } else if native_abi::is_re_op(op) && refs.len() == 2 {
            self.call(
                "rt_n_op2_re",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), refs[0].into(), refs[1].into()],
            )
            .expect("st")
        } else {
            let mut call_args: Vec<BasicMetadataValueEnum> = vec![
                dest.into(),
                self.i32t.const_int(u64::from(op), false).into(),
                self.u64c(k),
            ];
            let shim = match refs.len() {
                1 => "rt_n_op1",
                2 => "rt_n_op2",
                3 => "rt_n_op3",
                _ => "rt_n_core_ref",
            };
            if (1..=3).contains(&refs.len()) {
                call_args.extend(refs.iter().map(|r| BasicMetadataValueEnum::from(*r)));
            } else {
                call_args.push(self.refs_slice(f, refs).into());
            }
            self.call(shim, Some(self.i32t), &call_args).expect("st")
        };
        self.check(f, st);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    /// A core call taking a local at its last use (inside `recur` args)
    /// by move: the args are owned (the moved local's slot is left nil),
    /// so a native with an owned-args entry gets a uniquely held
    /// collection and updates it in place, like the VM's last-use moves.
    fn lower_direct_moving(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        k: u64,
        core_name: Option<&str>,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if let Some(pair_args) = assoc_in2_pair_args(f, call, core_name) {
            return self.lower_assoc_in2_pair(f, k, &pair_args, dest);
        }
        let (op_name, arg_ptrs): (Option<&str>, Vec<&Expr>) =
            match (core_name, call.args.as_slice()) {
                (Some("assoc-in"), [m, Expr::VecLit(ks, None), vf]) if ks.len() == 2 => {
                    (Some("assoc-in2"), vec![m, &ks[0], &ks[1], vf])
                }
                (Some("update-in"), [m, Expr::VecLit(ks, None), vf]) if ks.len() == 2 => {
                    (Some("update-in2"), vec![m, &ks[0], &ks[1], vf])
                }
                (Some("swap!"), [atom, fe, Expr::VecLit(ks, None), v])
                    if ks.len() == 2 && is_core_global(fe, "assoc-in") =>
                {
                    (Some("swap-assoc-in2!"), vec![atom, fe, &ks[0], &ks[1], v])
                }
                _ => (core_name, call.args.iter().collect()),
            };
        self.lower_own_call(f, k, op_name, &arg_ptrs, dest)
    }

    /// Extract a paired-assoc key's raw `i64` payload and an `i1` proof
    /// that it is an integer. The keys accepted by `assoc_in2_pair_args`
    /// are locals or literals, so extracting their tag/payload has no
    /// observable effects.
    fn raw_assoc_pair_index(
        &self,
        f: &FnCtx<'ctx>,
        expr: &Expr,
    ) -> (IntValue<'ctx>, IntValue<'ctx>) {
        let yes = self.ctx.bool_type().const_int(1, false);
        let no = self.ctx.bool_type().const_zero();
        match expr {
            Expr::Literal(Value::Int(n)) | Expr::Quote(Value::Int(n)) => {
                (self.i64t.const_int(*n as u64, true), yes)
            }
            Expr::Local(i) => {
                let slot = self.local_slot(f, *i).expect("stable key local is visible");
                let is_int = self
                    .builder
                    .build_int_compare(
                        IntPredicate::EQ,
                        self.tag(slot),
                        self.i8t.const_int(TAG_INT, false),
                        "assoc_pair_key_int",
                    )
                    .expect("cmp");
                (self.int_payload(slot), is_int)
            }
            _ => (self.i64t.const_zero(), no),
        }
    }

    /// Fuse adjacent `assoc-in` calls on the common owned matrix shape.
    /// The preflight runs before either value expression: a miss lowers
    /// both original calls in order, while a hit is limited to unique,
    /// in-bounds vectors where the intermediate update is unobservable.
    fn lower_assoc_in2_pair(
        &mut self,
        f: &mut FnCtx<'ctx>,
        k: u64,
        args: &[&Expr; 6],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let [coll, row, col1, val1, col2, val2] = *args;
        let (pair_arr, pair_slots) = self.slot_array(f, 6);
        if let Some(src) = self.moved_local_slot(f, coll) {
            self.move_v(f.func, pair_slots[0], src);
        } else {
            self.lower(f, coll, pair_slots[0])?;
        }

        let (row_index, row_is_int) = self.raw_assoc_pair_index(f, row);
        let (column1_index, column1_is_int) = self.raw_assoc_pair_index(f, col1);
        let (column2_index, column2_is_int) = self.raw_assoc_pair_index(f, col2);
        let keys_are_int = self
            .builder
            .build_and(row_is_int, column1_is_int, "assoc_pair_keys_int01")
            .expect("and");
        let keys_are_int = self
            .builder
            .build_and(keys_are_int, column2_is_int, "assoc_pair_keys_int")
            .expect("and");

        let check = self.ctx.append_basic_block(f.func, "assoc_pair_check");
        let fast = self.ctx.append_basic_block(f.func, "assoc_pair_fast");
        let slow = self.ctx.append_basic_block(f.func, "assoc_pair_slow");
        let done = self.ctx.append_basic_block(f.func, "assoc_pair_done");
        self.builder
            .build_conditional_branch(keys_are_int, check, slow)
            .expect("br");
        self.builder.position_at_end(check);
        let eligible = self
            .call(
                "rt_n_assoc_in2_pair_eligible",
                Some(self.i32t),
                &[
                    pair_slots[0].into(),
                    row_index.into(),
                    column1_index.into(),
                    column2_index.into(),
                ],
            )
            .expect("paired assoc-in eligibility");
        let can_fuse = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                eligible,
                self.i32t.const_zero(),
                "assoc_pair_eligible",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(can_fuse, fast, slow)
            .expect("br");

        self.builder.position_at_end(fast);
        if let Some((double1, double2)) = pair_double_tree(val1).zip(pair_double_tree(val2)) {
            self.lower_assoc_in2_pair_double_values(
                f,
                PairAssoc {
                    values: [(val1, &double1), (val2, &double2)],
                    dest,
                    pair_arr,
                    pair_slots: &pair_slots,
                    indices: [row_index, column1_index, column2_index],
                    done,
                },
            )?;
        } else {
            self.write_int(f.func, pair_slots[1], row_index);
            self.write_int(f.func, pair_slots[2], column1_index);
            self.write_int(f.func, pair_slots[4], column2_index);
            self.lower(f, val1, pair_slots[3])?;
            self.lower(f, val2, pair_slots[5])?;

            let is_double1 = self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    self.tag(pair_slots[3]),
                    self.i8t.const_int(3, false),
                    "assoc_pair_double1",
                )
                .expect("cmp");
            let is_double2 = self
                .builder
                .build_int_compare(
                    IntPredicate::EQ,
                    self.tag(pair_slots[5]),
                    self.i8t.const_int(3, false),
                    "assoc_pair_double2",
                )
                .expect("cmp");
            let are_doubles = self
                .builder
                .build_and(is_double1, is_double2, "assoc_pair_doubles")
                .expect("and");
            let double_try = self.ctx.append_basic_block(f.func, "assoc_pair_double_try");
            let generic = self.ctx.append_basic_block(f.func, "assoc_pair_generic");
            let double_done = self
                .ctx
                .append_basic_block(f.func, "assoc_pair_double_done");
            self.builder
                .build_conditional_branch(are_doubles, double_try, generic)
                .expect("br");

            self.builder.position_at_end(double_try);
            let row_idx = self
                .builder
                .build_int_truncate(row_index, self.i32t, "assoc_pair_row_i32")
                .expect("trunc");
            let column1_idx = self
                .builder
                .build_int_truncate(column1_index, self.i32t, "assoc_pair_column1_i32")
                .expect("trunc");
            let column2_idx = self
                .builder
                .build_int_truncate(column2_index, self.i32t, "assoc_pair_column2_i32")
                .expect("trunc");
            let double_status = self.call(
                "rt_n_assoc_in2_pair_doubles",
                Some(self.i8t),
                &[
                    dest.into(),
                    pair_slots[0].into(),
                    row_idx.into(),
                    column1_idx.into(),
                    self.double_payload(pair_slots[3]).into(),
                    column2_idx.into(),
                    self.double_payload(pair_slots[5]).into(),
                ],
            );
            let double_hit = self
                .builder
                .build_int_compare(
                    IntPredicate::NE,
                    double_status.expect("paired double assoc-in status"),
                    self.i8t.const_zero(),
                    "assoc_pair_double_hit",
                )
                .expect("cmp");
            self.builder
                .build_conditional_branch(double_hit, double_done, generic)
                .expect("br");
            self.builder.position_at_end(double_done);
            self.drop_and_nil_slots(f.func, &pair_slots);
            self.builder.build_unconditional_branch(done).expect("br");

            self.builder.position_at_end(generic);
            let st = self.call(
                "rt_n_assoc_in2_pair_own6",
                Some(self.i32t),
                &[dest.into(), pair_arr.into()],
            );
            self.check(f, st.expect("paired assoc-in status"));
            self.drop_and_nil_slots(f.func, &pair_slots);
            self.builder.build_unconditional_branch(done).expect("br");
        }

        self.builder.position_at_end(slow);
        let op = native_abi::own_op("assoc-in2", 4).expect("assoc-in2 owned op");
        self.lower(f, row, pair_slots[1])?;
        self.lower(f, col1, pair_slots[2])?;
        self.lower(f, val1, pair_slots[3])?;
        let st = self.call(
            "rt_n_assoc_in2_own4",
            Some(self.i32t),
            &[
                dest.into(),
                self.i32t.const_int(u64::from(op), false).into(),
                self.u64c(k),
                pair_arr.into(),
            ],
        );
        self.check(f, st.expect("first assoc-in status"));
        self.drop_and_nil_slots(f.func, &pair_slots[..4]);

        self.move_v(f.func, pair_slots[0], dest);
        self.lower(f, row, pair_slots[1])?;
        self.lower(f, col2, pair_slots[2])?;
        self.lower(f, val2, pair_slots[3])?;
        let st = self.call(
            "rt_n_assoc_in2_own4",
            Some(self.i32t),
            &[
                dest.into(),
                self.i32t.const_int(u64::from(op), false).into(),
                self.u64c(k),
                pair_arr.into(),
            ],
        );
        self.check(f, st.expect("second assoc-in status"));
        self.drop_and_nil_slots(f.func, &pair_slots);
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(done);
        f.free_arrays
            .entry(pair_slots.len())
            .or_default()
            .push((pair_arr, pair_slots));
        Ok(())
    }

    /// Evaluate known-pure arithmetic directly in Double SSA form. A
    /// non-Double local branches to the boxed path before any update; the
    /// checked pair preflight still precedes both value expressions.
    fn lower_assoc_in2_pair_double_values(
        &mut self,
        f: &mut FnCtx<'ctx>,
        pa: PairAssoc<'_, 'ctx, '_>,
    ) -> Result<(), Unsupported> {
        let PairAssoc {
            values: [(val1, double1), (val2, double2)],
            dest,
            pair_arr,
            pair_slots,
            indices,
            done,
        } = pa;
        let [row_index, column1_index, column2_index] = indices;
        let generic_values = self
            .ctx
            .append_basic_block(f.func, "assoc_pair_boxed_values");
        let generic = self.ctx.append_basic_block(f.func, "assoc_pair_generic");
        let double_fallback = self
            .ctx
            .append_basic_block(f.func, "assoc_pair_double_fallback");
        let double_done = self
            .ctx
            .append_basic_block(f.func, "assoc_pair_double_done");

        let mut double_locals = HashMap::new();
        let first = self
            .lower_pair_double(f, double1, generic_values, &mut double_locals)
            .expect("supported paired Double expression");
        let second = self
            .lower_pair_double(f, double2, generic_values, &mut double_locals)
            .expect("supported paired Double expression");

        let row_idx = self
            .builder
            .build_int_truncate(row_index, self.i32t, "assoc_pair_row_i32")
            .expect("trunc");
        let column1_idx = self
            .builder
            .build_int_truncate(column1_index, self.i32t, "assoc_pair_column1_i32")
            .expect("trunc");
        let column2_idx = self
            .builder
            .build_int_truncate(column2_index, self.i32t, "assoc_pair_column2_i32")
            .expect("trunc");
        let double_status = self.call(
            "rt_n_assoc_in2_pair_doubles",
            Some(self.i8t),
            &[
                dest.into(),
                pair_slots[0].into(),
                row_idx.into(),
                column1_idx.into(),
                first.into(),
                column2_idx.into(),
                second.into(),
            ],
        );
        let double_hit = self
            .builder
            .build_int_compare(
                IntPredicate::NE,
                double_status.expect("paired double assoc-in status"),
                self.i8t.const_zero(),
                "assoc_pair_double_hit",
            )
            .expect("cmp");
        self.builder
            .build_conditional_branch(double_hit, double_done, double_fallback)
            .expect("br");

        self.builder.position_at_end(double_done);
        // The successful Double ABI moved the matrix out of slot 0. This
        // branch never boxed keys or values, so every other slot is still
        // nil and the array is already safe to reuse.
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(double_fallback);
        self.write_int(f.func, pair_slots[1], row_index);
        self.write_int(f.func, pair_slots[2], column1_index);
        self.write_double(f.func, pair_slots[3], first);
        self.write_int(f.func, pair_slots[4], column2_index);
        self.write_double(f.func, pair_slots[5], second);
        self.builder
            .build_unconditional_branch(generic)
            .expect("br");

        self.builder.position_at_end(generic_values);
        self.write_int(f.func, pair_slots[1], row_index);
        self.write_int(f.func, pair_slots[2], column1_index);
        self.write_int(f.func, pair_slots[4], column2_index);
        self.lower(f, val1, pair_slots[3])?;
        self.lower(f, val2, pair_slots[5])?;
        self.builder
            .build_unconditional_branch(generic)
            .expect("br");

        self.builder.position_at_end(generic);
        let st = self.call(
            "rt_n_assoc_in2_pair_own6",
            Some(self.i32t),
            &[dest.into(), pair_arr.into()],
        );
        self.check(f, st.expect("paired assoc-in status"));
        self.drop_and_nil_slots(f.func, pair_slots);
        self.builder.build_unconditional_branch(done).expect("br");
        Ok(())
    }

    /// Lower a validated paired `Double` in Double SSA form. A local that is
    /// not a `Double` at run time branches to `boxed`.
    fn lower_pair_double(
        &mut self,
        f: &mut FnCtx<'ctx>,
        expr: &PairDouble,
        boxed: BasicBlock<'ctx>,
        locals: &mut HashMap<usize, inkwell::values::FloatValue<'ctx>>,
    ) -> Option<inkwell::values::FloatValue<'ctx>> {
        match expr {
            PairDouble::Literal(value) => Some(self.ctx.f64_type().const_float(*value)),
            PairDouble::Local(index) => self.lower_pair_local(f, *index, boxed, locals),
            PairDouble::Unary(op, arg) => self.lower_pair_unary(f, *op, arg, boxed, locals),
            PairDouble::Fold(op, first, rest) => {
                self.lower_pair_fold(f, *op, first, rest, boxed, locals)
            }
        }
    }

    /// A local's `Double` payload, after a tag check that branches to `boxed`
    /// when the local does not hold a `Double` at run time.
    fn lower_pair_local(
        &mut self,
        f: &mut FnCtx<'ctx>,
        index: usize,
        boxed: BasicBlock<'ctx>,
        locals: &mut HashMap<usize, inkwell::values::FloatValue<'ctx>>,
    ) -> Option<inkwell::values::FloatValue<'ctx>> {
        if let Some(value) = locals.get(&index).copied() {
            return Some(value);
        }
        let slot = self.local_slot(f, index)?;
        let is_double = self
            .builder
            .build_int_compare(
                IntPredicate::EQ,
                self.tag(slot),
                self.i8t.const_int(3, false),
                "assoc_pair_operand_double",
            )
            .expect("cmp");
        let ready = self
            .ctx
            .append_basic_block(f.func, "assoc_pair_operand_ready");
        self.builder
            .build_conditional_branch(is_double, ready, boxed)
            .expect("br");
        self.builder.position_at_end(ready);
        let value = self.double_payload(slot);
        locals.insert(index, value);
        Some(value)
    }

    fn lower_pair_unary(
        &mut self,
        f: &mut FnCtx<'ctx>,
        op: PairUnary,
        arg: &PairDouble,
        boxed: BasicBlock<'ctx>,
        locals: &mut HashMap<usize, inkwell::values::FloatValue<'ctx>>,
    ) -> Option<inkwell::values::FloatValue<'ctx>> {
        let value = self.lower_pair_double(f, arg, boxed, locals)?;
        let one = self.ctx.f64_type().const_float(1.0);
        let result = match op {
            PairUnary::Inc => self.builder.build_float_add(value, one, "assoc_pair_inc"),
            PairUnary::Dec => self.builder.build_float_sub(value, one, "assoc_pair_dec"),
            PairUnary::Neg => self.builder.build_float_neg(value, "assoc_pair_neg"),
            PairUnary::Recip => self.builder.build_float_div(one, value, "assoc_pair_recip"),
        };
        Some(result.expect("float op"))
    }

    /// Left-fold a paired `Double` operator over `first` and `rest`.
    fn lower_pair_fold(
        &mut self,
        f: &mut FnCtx<'ctx>,
        op: PairFold,
        first: &PairDouble,
        rest: &[PairDouble],
        boxed: BasicBlock<'ctx>,
        locals: &mut HashMap<usize, inkwell::values::FloatValue<'ctx>>,
    ) -> Option<inkwell::values::FloatValue<'ctx>> {
        let mut acc = self.lower_pair_double(f, first, boxed, locals)?;
        for arg in rest {
            let next = self.lower_pair_double(f, arg, boxed, locals)?;
            let result = match op {
                PairFold::Add => self.builder.build_float_add(acc, next, "assoc_pair_add"),
                PairFold::Sub => self.builder.build_float_sub(acc, next, "assoc_pair_sub"),
                PairFold::Mul => self.builder.build_float_mul(acc, next, "assoc_pair_mul"),
                PairFold::Div => self.builder.build_float_div(acc, next, "assoc_pair_div"),
            };
            acc = result.expect("float op");
        }
        Some(acc)
    }

    fn lower_own_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        k: u64,
        op_name: Option<&str>,
        arg_ptrs: &[&Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let n = arg_ptrs.len();
        let (arr, elems) = self.slot_array(f, n);
        let deferred = if matches!(
            (op_name, n),
            (Some("assoc" | "assoc-in"), 3) | (Some("assoc-in2"), 4)
        ) {
            self.moved_local_slot(f, arg_ptrs[0])
        } else {
            None
        };
        let skip = usize::from(deferred.is_some());
        for (&a, e) in arg_ptrs.iter().zip(&elems).skip(skip) {
            if let Some(src) = self.moved_local_slot(f, a) {
                self.move_v(f.func, *e, src);
            } else {
                self.lower(f, a, *e)?;
            }
        }
        if let Some(src) = deferred {
            self.move_v(f.func, elems[0], src);
        }
        let lean_done = self.try_lean_own(f, op_name, n, dest, arr, &elems);
        let op = if op_name == Some("assoc-in2") && n == 4 {
            native_abi::own_op("assoc-in2", 4).expect("assoc-in2 owned op")
        } else {
            op_name
                .and_then(|name| {
                    native_abi::own_op(name, n).or_else(|| native_abi::inline_op(name, n))
                })
                .unwrap_or(u32::MAX)
        };
        let st = if op_name == Some("assoc") && n == 3 {
            self.call(
                "rt_n_assoc_own3",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), arr.into()],
            )
        } else if op_name == Some("assoc-in2") && n == 4 {
            self.call(
                "rt_n_assoc_in2_own4",
                Some(self.i32t),
                &[
                    dest.into(),
                    self.i32t.const_int(u64::from(op), false).into(),
                    self.u64c(k),
                    arr.into(),
                ],
            )
        } else {
            let aref = self.slots_ref(f, arr, n);
            self.call(
                "rt_n_core_own",
                Some(self.i32t),
                &[
                    dest.into(),
                    self.i32t.const_int(u64::from(op), false).into(),
                    self.u64c(k),
                    aref.into(),
                ],
            )
        }
        .expect("owned call status");
        self.check(f, st);
        if let Some(done) = lean_done {
            self.builder.build_unconditional_branch(done).expect("br");
            self.builder.position_at_end(done);
        }
        self.free_slot_array(f, arr, elems);
        Ok(())
    }

    /// Vector `assoc`/`conj` on a uniquely held flat vector first try the
    /// inlined in-place bitcode path (#271): a hit moves the updated
    /// vector (arg 0) to `dest` and jumps to the returned block; a miss
    /// leaves the args untouched for the general owned call the caller
    /// emits next, which must then branch to that block.
    fn try_lean_own(
        &mut self,
        f: &FnCtx<'ctx>,
        op_name: Option<&str>,
        n: usize,
        dest: PointerValue<'ctx>,
        arr: PointerValue<'ctx>,
        elems: &[PointerValue<'ctx>],
    ) -> Option<BasicBlock<'ctx>> {
        let sym = match (op_name, n) {
            (Some("assoc"), 3) => "rt_bc_assoc_own3",
            (Some("conj"), 2) => "rt_bc_conj_own2",
            _ => return None,
        };
        if !self.use_bitcode {
            return None;
        }
        let hit = self
            .call(sym, Some(self.i8t), &[arr.into()])
            .expect("lean status");
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "lean_hit")
            .expect("cmp");
        let fast = self.ctx.append_basic_block(f.func, "lean_hit");
        let slow = self.ctx.append_basic_block(f.func, "lean_slow");
        let done = self.ctx.append_basic_block(f.func, "lean_done");
        self.builder
            .build_conditional_branch(hit, fast, slow)
            .expect("br");
        self.builder.position_at_end(fast);
        self.move_v(f.func, dest, elems[0]);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(slow);
        Some(done)
    }

    /// [`lower_direct`](Self::lower_direct) for a program that may rebind
    /// core vars: owned args through the var's current root.
    fn lower_direct_owned(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let k = self.var_of(&call.var);
        let n = call.args.len();
        let arr = match assoc_local(call).and_then(|a| self.moved_local_slot(f, a)) {
            Some(src) => {
                let (arr, elems) = self.slot_array(f, n);
                for (arg, &slot) in call.args.iter().zip(&elems).skip(1) {
                    self.lower(f, arg, slot)?;
                }
                self.move_v(f.func, elems[0], src);
                arr
            }
            None => self.lower_args(f, &call.args)?,
        };
        let aref = self.slots_ref(f, arr, n);
        let st = self
            .call(
                "rt_n_native_mv",
                Some(self.i32t),
                &[dest.into(), self.u64c(k), aref.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    /// Each argument as a slot the call may borrow: a plain local's own
    /// slot (no clone; never `dest`, which the call writes), else a
    /// fresh slot holding the lowered argument. Returns the pointers,
    /// the fresh slots (`temps`), and any borrowed local slots at their
    /// last use (`moved`) to release right after the call completes.
    #[allow(clippy::type_complexity)]
    fn arg_refs<'arg>(
        &mut self,
        f: &mut FnCtx<'ctx>,
        mut args: impl ExactSizeIterator<Item = &'arg Expr> + Clone,
        dest: PointerValue<'ctx>,
    ) -> Result<
        (
            Vec<PointerValue<'ctx>>,
            Vec<PointerValue<'ctx>>,
            Vec<PointerValue<'ctx>>,
        ),
        Unsupported,
    > {
        let mut refs = Vec::with_capacity(args.len());
        let mut temps = Vec::new();
        let mut moved = Vec::new();
        while let Some(a) = args.next() {
            let local = match a {
                Expr::Local(idx) => self.borrowable_before(f, *idx, args.clone()),
                _ => None,
            };
            if let Some(p) = local.filter(|p| *p != dest) {
                refs.push(p);
                if is_move(f, a) {
                    moved.push(p);
                }
            } else if let Some((p, fallback)) = self.borrowed(f, a)? {
                refs.push(p);
                temps.extend(fallback);
            } else {
                let t = self.slot(f);
                self.lower(f, a, t)?;
                refs.push(t);
                temps.push(t);
            }
        }
        Ok((refs, temps, moved))
    }

    /// [`arg_refs`](Self::arg_refs) for a direct core call, borrowing a
    /// read op's collection argument through a read chain (#271): in
    /// `(nth (nth grid r) c)` or `(count (get g :adj))` the inner read
    /// yields a pointer into its collection's storage instead of a clone
    /// the outer read drops right after. The flag is whether the first
    /// pointer is such a borrow (a callee must not take it).
    #[allow(clippy::type_complexity)]
    fn direct_arg_refs(
        &mut self,
        f: &mut FnCtx<'ctx>,
        core_name: Option<&str>,
        args: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<
        (
            Vec<PointerValue<'ctx>>,
            Vec<PointerValue<'ctx>>,
            Vec<PointerValue<'ctx>>,
            bool,
        ),
        Unsupported,
    > {
        let reads = matches!(
            (core_name, args.len()),
            (Some("nth" | "get"), 2 | 3)
                | (Some("count" | "first" | "peek"), 1)
                | (Some("contains?"), 2)
        );
        let rest: Vec<&Expr> = args.iter().skip(1).collect();
        if !(reads
            && self.use_bitcode
            && rest.iter().all(|a| is_trivial_arg(a))
            && self.chain_ok(f, &args[0], &rest))
        {
            let (refs, temps, moved) = self.arg_refs(f, args.iter(), dest)?;
            return Ok((refs, temps, moved, false));
        }
        let (p, mut temps, mut moved) = self.borrow_read(f, &args[0], &rest)?;
        let (mut refs, rest_temps, rest_moved) = self.arg_refs(f, args[1..].iter(), dest)?;
        refs.insert(0, p);
        temps.extend(rest_temps);
        moved.extend(rest_moved);
        Ok((refs, temps, moved, true))
    }

    /// Whether `e` is a borrowable read chain link evaluated before
    /// `rest`: `(nth|get coll key)` with a trivial key over a local no
    /// later argument moves, a pooled constant or stable global, or
    /// another such link (so nothing runs between the borrow and the
    /// consuming call that could free or update the collection).
    fn chain_ok(&self, f: &FnCtx<'ctx>, e: &Expr, rest: &[&Expr]) -> bool {
        let Some((_, c, k)) = chain_link(e) else {
            return false;
        };
        let later = chain_tail(k, rest);
        is_trivial_arg(k)
            && match c {
                Expr::Local(idx) => self
                    .borrowable_before(f, *idx, later.iter().copied())
                    .is_some(),
                Expr::Literal(v) | Expr::Quote(v) => is_pooled(v),
                Expr::Global(var) => self.stable_of(var).is_some(),
                _ => self.chain_ok(f, c, &later),
            }
    }

    /// Emit a [`chain_ok`](Self::chain_ok) link: the element's address
    /// from `rt_bc_ref_nth`/`rt_bc_ref_get`, or, when the element is not
    /// stored as a value (packed items, large maps, any miss or error),
    /// the read computed the general way into a temporary. Returns the
    /// pointer, the temporaries to drop after the consuming call, and
    /// the locals it borrowed at their last use.
    #[allow(clippy::type_complexity)]
    fn borrow_read(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &Expr,
        rest: &[&Expr],
    ) -> Result<
        (
            PointerValue<'ctx>,
            Vec<PointerValue<'ctx>>,
            Vec<PointerValue<'ctx>>,
        ),
        Unsupported,
    > {
        let (name, c, k) = chain_link(e).expect("chain_ok checked the link");
        let (base, mut temps, mut moved) = match c {
            Expr::Local(idx) => {
                let p = self.slot_of(f, *idx).expect("chain_ok: a borrowable local");
                (
                    p,
                    Vec::new(),
                    if is_move(f, c) { vec![p] } else { Vec::new() },
                )
            }
            Expr::Literal(_) | Expr::Quote(_) | Expr::Global(_) => {
                let (p, fallback) = self.borrowed(f, c)?.expect("chain_ok: pooled or stable");
                (p, fallback.into_iter().collect(), Vec::new())
            }
            _ => self.borrow_read(f, c, &chain_tail(k, rest))?,
        };
        let (keys, key_temps, key_moved) =
            self.arg_refs(f, std::iter::once(k), self.ptr.const_null())?;
        temps.extend(key_temps);
        moved.extend(key_moved);
        let sym = if name == "nth" {
            "rt_bc_ref_nth"
        } else {
            "rt_bc_ref_get"
        };
        let p = self.call_ptr(sym, &[base.into(), keys[0].into()]);
        let t = self.slot(f);
        let fast_end = self.builder.get_insert_block().expect("positioned");
        let null = self.builder.build_is_null(p, "ref_miss").expect("is_null");
        let slow = self.ctx.append_basic_block(f.func, "ref_slow");
        let join = self.ctx.append_basic_block(f.func, "ref_join");
        self.builder
            .build_conditional_branch(null, slow, join)
            .expect("br");
        self.builder.position_at_end(slow);
        self.lower(f, e, t)?;
        let slow_end = self.builder.get_insert_block().expect("positioned");
        self.builder.build_unconditional_branch(join).expect("br");
        self.builder.position_at_end(join);
        let phi = self.builder.build_phi(self.ptr, "ref").expect("phi");
        phi.add_incoming(&[(&p, fast_end), (&t, slow_end)]);
        temps.push(t);
        Ok((phi.as_basic_value().into_pointer_value(), temps, moved))
    }

    /// A clone-free reference to `e`'s value for a call that only reads
    /// it (#271): a pooled constant in place in the frozen table, or a
    /// stable var's cached root (with the temporary a not-yet-filled
    /// cache derefs into, for the caller to drop after the call). `None`
    /// for anything else.
    #[allow(clippy::type_complexity)]
    fn borrowed(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &Expr,
    ) -> Result<Option<(PointerValue<'ctx>, Option<PointerValue<'ctx>>)>, Unsupported> {
        match e {
            Expr::Literal(v) | Expr::Quote(v) if is_pooled(v) => {
                let k = self.value_const(v)?;
                Ok(Some((self.const_ref(k), None)))
            }
            Expr::Global(var) => Ok(self.stable_of(var).map(|sr| {
                let k = self.var_of(var);
                self.stable_ref(f, sr, k)
            })),
            _ => Ok(None),
        }
    }

    /// Pooled constant `k` in place: the frozen table's base plus `k`
    /// values.
    fn const_ref(&self, k: u64) -> PointerValue<'ctx> {
        let base = self
            .builder
            .build_load(self.ptr, self.consts_base, "consts")
            .expect("load")
            .into_pointer_value();
        let addr = self
            .builder
            .build_ptr_to_int(base, self.i64t, "cbase")
            .expect("p2i");
        let off = self
            .builder
            .build_int_mul(
                self.slot_ty.size_of().expect("sized"),
                self.i64t.const_int(k, false),
                "coff",
            )
            .expect("mul");
        let at = self.builder.build_int_add(addr, off, "caddr").expect("add");
        self.builder
            .build_int_to_ptr(at, self.ptr, "cref")
            .expect("i2p")
    }

    /// The stable root cache entry of `var`, if it has one.
    fn stable_of(&self, var: &clj_value::Var) -> Option<StableRoot<'ctx>> {
        let key = (
            var.sym.namespace().unwrap_or("user").to_owned(),
            var.sym.name().to_owned(),
        );
        self.stable.get(&key).copied()
    }

    /// Whether `sr`'s cache must be checked here: only code in the
    /// `def`'s own unit or an earlier one can run before the `def`.
    fn stable_unchecked(&self, sr: StableRoot<'ctx>) -> bool {
        self.unit > sr.unit
    }

    fn publish_root(&self, sr: StableRoot<'ctx>) {
        self.builder
            .build_store(sr.set, self.i8t.const_int(1, false))
            .expect("store")
            .set_atomic_ordering(AtomicOrdering::Release)
            .expect("release");
    }

    /// `sr`'s set flag (acquire: the root's bytes are visible once set).
    fn stable_is_set(&self, sr: StableRoot<'ctx>) -> IntValue<'ctx> {
        let flag = self
            .builder
            .build_load(self.i8t, sr.set, "rset")
            .expect("load");
        flag.as_instruction_value()
            .expect("load instr")
            .set_atomic_ordering(AtomicOrdering::Acquire)
            .expect("acquire");
        flag.as_instruction_value()
            .expect("load instr")
            .set_alignment(1)
            .expect("align");
        self.builder
            .build_int_compare(
                IntPredicate::NE,
                flag.into_int_value(),
                self.i8t.const_zero(),
                "is_set",
            )
            .expect("cmp")
    }

    /// A reference to stable var `k`'s root: the cache itself where it is
    /// surely filled, else the cache once set and a fresh deref
    /// (returned for dropping) before.
    fn stable_ref(
        &mut self,
        f: &mut FnCtx<'ctx>,
        sr: StableRoot<'ctx>,
        k: u64,
    ) -> (PointerValue<'ctx>, Option<PointerValue<'ctx>>) {
        if self.stable_unchecked(sr) {
            return (sr.root, None);
        }
        let t = self.slot(f);
        let set = self.stable_is_set(sr);
        let here = self.builder.get_insert_block().expect("positioned");
        let slow = self.ctx.append_basic_block(f.func, "stable_slow");
        let done = self.ctx.append_basic_block(f.func, "stable_done");
        self.builder
            .build_conditional_branch(set, done, slow)
            .expect("br");
        self.builder.position_at_end(slow);
        self.emit_deref(f.func, t, k);
        let slow_end = self.builder.get_insert_block().expect("positioned");
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
        let phi = self.builder.build_phi(self.ptr, "sref").expect("phi");
        phi.add_incoming(&[(&sr.root, here), (&t, slow_end)]);
        (phi.as_basic_value().into_pointer_value(), Some(t))
    }

    /// `dest =` a clone of stable var `k`'s root (the var itself only
    /// while the cache may still be unfilled).
    fn clone_stable(
        &mut self,
        f: &mut FnCtx<'ctx>,
        sr: StableRoot<'ctx>,
        k: u64,
        dest: PointerValue<'ctx>,
    ) {
        if self.stable_unchecked(sr) {
            self.clone_v(f.func, dest, sr.root);
            return;
        }
        let set = self.stable_is_set(sr);
        let hit = self.ctx.append_basic_block(f.func, "stable_hit");
        let miss = self.ctx.append_basic_block(f.func, "stable_miss");
        let done = self.ctx.append_basic_block(f.func, "stable_done");
        self.builder
            .build_conditional_branch(set, hit, miss)
            .expect("br");
        self.builder.position_at_end(hit);
        self.clone_v(f.func, dest, sr.root);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(miss);
        self.emit_deref(f.func, dest, k);
        self.builder.build_unconditional_branch(done).expect("br");
        self.builder.position_at_end(done);
    }

    /// The slot holding local `idx`'s value, when it can be borrowed
    /// safely across subsequent call arguments `rest`.
    fn borrowable_before<'arg>(
        &self,
        f: &FnCtx<'ctx>,
        idx: usize,
        rest: impl IntoIterator<Item = &'arg Expr>,
    ) -> Option<PointerValue<'ctx>> {
        // A local some occurrence in the remaining arguments of the same
        // call moves is copied instead: moving later in arg evaluation
        // would overwrite or invalidate this borrowed slot.
        if rest.into_iter().any(|e| expr_moves_local(e, idx, &f.moves)) {
            return None;
        }
        self.slot_of(f, idx)
    }

    /// The slot holding local `idx`'s value (not a `letfn` cell).
    fn slot_of(&self, f: &FnCtx<'ctx>, idx: usize) -> Option<PointerValue<'ctx>> {
        match f.env.get(idx).copied().flatten()? {
            LocalRef::Slot(p) => Some(p),
            LocalRef::Captured(i) => Some(self.elem(f.captured, i)),
            LocalRef::Cell(_) | LocalRef::CapturedCell(_) => None,
        }
    }

    /// A `CSlice<&Value>` header over `refs` (the pointer array lives in
    /// the entry block; the pointers are stored here, at the call).
    fn refs_slice(&mut self, f: &FnCtx<'ctx>, refs: &[PointerValue<'ctx>]) -> PointerValue<'ctx> {
        let fields: Vec<BasicTypeEnum<'ctx>> = vec![self.ptr.into(); refs.len()];
        let ty = self.ctx.struct_type(&fields, false);
        let here = self.builder.get_insert_block().expect("positioned");
        self.builder.position_at_end(f.entry);
        let base = self.builder.build_alloca(ty, "refs").expect("alloca");
        self.builder.position_at_end(here);
        for (i, r) in refs.iter().enumerate() {
            let p = self
                .builder
                .build_struct_gep(ty, base, i as u32, "ref")
                .expect("gep");
            self.builder.build_store(p, *r).expect("store");
        }
        self.slots_ref(f, base, refs.len())
    }

    /// The analyzer's `FastArith` op inline: variadic folds over 2..=8 args
    /// step pairwise through a scratch POD slot so mixed int/double or late
    /// overflow falls back cleanly to `slow` with original `elems` intact.
    fn lower_fast_arith(
        &mut self,
        f: &mut FnCtx<'ctx>,
        op: clj_eval::ext::FastArith,
        elems: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        use clj_eval::ext::FastArith;
        if matches!(
            op,
            FastArith::Lt | FastArith::Lte | FastArith::Gt | FastArith::Gte
        ) {
            self.lower_cmp_arith(f, op, elems, &BoolSink::Slot { dest, done }, slow);
            return;
        }
        if elems.len() <= 2 {
            self.lower_fast_arith_step(f, op, elems[0], elems.get(1).copied(), dest, slow, done);
            return;
        }
        let acc = self.slot(f);
        for i in 1..elems.len() {
            let lhs = if i == 1 { elems[0] } else { acc };
            let last = i + 1 == elems.len();
            let out = if last { dest } else { acc };
            let step_done = if last {
                done
            } else {
                self.ctx.append_basic_block(f.func, "arith_step")
            };
            self.lower_fast_arith_step(f, op, lhs, Some(elems[i]), out, slow, step_done);
            if !last {
                self.builder.position_at_end(step_done);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_fast_arith_step(
        &self,
        f: &FnCtx<'ctx>,
        op: clj_eval::ext::FastArith,
        lhs: PointerValue<'ctx>,
        rhs: Option<PointerValue<'ctx>>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        use clj_eval::ext::FastArith;
        let ints = self.both_ints(lhs, rhs);
        let fastb = self.ctx.append_basic_block(f.func, "native_fast");
        let dbl_check = self.ctx.append_basic_block(f.func, "native_dbl_check");
        self.builder
            .build_conditional_branch(ints, fastb, dbl_check)
            .expect("br");
        // Doubles (and int/double mixes): f64 math like the native.
        self.builder.position_at_end(dbl_check);
        self.lower_double_arith(f, op, lhs, rhs, dest, slow, done);
        self.builder.position_at_end(fastb);
        let a = self.int_payload(lhs);
        let b = match rhs {
            Some(r) => self.int_payload(r),
            None => self.i64t.const_int(1, false),
        };
        if op == FastArith::Div {
            self.lower_int_div_exact(f, a, b, dest, slow, done);
            return;
        }
        let name = match op {
            FastArith::Add | FastArith::Inc => "llvm.sadd.with.overflow",
            FastArith::Sub | FastArith::Dec => "llvm.ssub.with.overflow",
            _ => "llvm.smul.with.overflow",
        };
        let intr = inkwell::intrinsics::Intrinsic::find(name).expect("intrinsic");
        let decl = intr
            .get_declaration(&self.module, &[self.i64t.into()])
            .expect("decl");
        let pair = self
            .builder
            .build_call(decl, &[a.into(), b.into()], "ov")
            .expect("call")
            .try_as_basic_value()
            .expect_basic("pair")
            .into_struct_value();
        let r = self
            .builder
            .build_extract_value(pair, 0, "r")
            .expect("ext")
            .into_int_value();
        let o = self
            .builder
            .build_extract_value(pair, 1, "o")
            .expect("ext")
            .into_int_value();
        let okb = self.ctx.append_basic_block(f.func, "native_ok");
        self.builder
            .build_conditional_branch(o, slow, okb)
            .expect("br");
        self.builder.position_at_end(okb);
        self.write_int(f.func, dest, r);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn lower_int_div_exact(
        &self,
        f: &FnCtx<'ctx>,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let bb = &self.builder;
        let y0 = bb
            .build_int_compare(IntPredicate::EQ, y, self.i64t.const_zero(), "y0")
            .expect("cmp");
        let min_v = self.i64t.const_int(i64::MIN as u64, true);
        let xmin = bb
            .build_int_compare(IntPredicate::EQ, x, min_v, "xmin")
            .expect("cmp");
        let ymin = bb
            .build_int_compare(IntPredicate::EQ, y, min_v, "ymin")
            .expect("cmp");
        let edge = bb
            .build_or(
                y0,
                bb.build_or(xmin, ymin, "anymin").expect("or"),
                "div_edge",
            )
            .expect("or");
        let safe_bb = self.ctx.append_basic_block(f.func, "div_safe");
        bb.build_conditional_branch(edge, slow, safe_bb)
            .expect("br");
        self.builder.position_at_end(safe_bb);
        let bb = &self.builder;
        let rem = bb.build_int_signed_rem(x, y, "rem").expect("rem");
        let exact = bb
            .build_int_compare(IntPredicate::EQ, rem, self.i64t.const_zero(), "exact")
            .expect("cmp");
        let exact_bb = self.ctx.append_basic_block(f.func, "div_exact");
        bb.build_conditional_branch(exact, exact_bb, slow)
            .expect("br");
        self.builder.position_at_end(exact_bb);
        let q = self.builder.build_int_signed_div(x, y, "q").expect("div");
        self.write_int(f.func, dest, q);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn emit_int_cmp(
        &self,
        f: &FnCtx<'ctx>,
        op: clj_eval::ext::FastArith,
        a: IntValue<'ctx>,
        b: IntValue<'ctx>,
        sink: &BoolSink<'ctx>,
    ) {
        use clj_eval::ext::FastArith;
        let pred = match op {
            FastArith::Lt => IntPredicate::SLT,
            FastArith::Lte => IntPredicate::SLE,
            FastArith::Gt => IntPredicate::SGT,
            _ => IntPredicate::SGE,
        };
        let r = self
            .builder
            .build_int_compare(pred, a, b, "cmp")
            .expect("cmp");
        self.finish_bool(f.func, sink, r);
    }

    /// The slow block (the var's native, args moved in) and the join.
    #[allow(clippy::too_many_arguments)]
    /// `nil?`/`some?`/`not` of any value (no fallback needed).
    fn any_pred(&self, name: &str, v: PointerValue<'ctx>) -> IntValue<'ctx> {
        if name == "not" {
            let t = self.truthy(v);
            return self.builder.build_not(t, "not").expect("not");
        }
        let pred = if name == "nil?" {
            IntPredicate::EQ
        } else {
            IntPredicate::NE
        };
        self.builder
            .build_int_compare(pred, self.tag(v), self.i8t.const_zero(), "nil")
            .expect("cmp")
    }

    /// `zero?`/`pos?`/`neg?`/`even?`/`odd?` of an `Int` payload.
    fn int_pred(&self, name: &str, x: IntValue<'ctx>) -> IntValue<'ctx> {
        let zero = self.i64t.const_zero();
        let bb = &self.builder;
        match name {
            "zero?" => bb.build_int_compare(IntPredicate::EQ, x, zero, "p"),
            "pos?" => bb.build_int_compare(IntPredicate::SGT, x, zero, "p"),
            "neg?" => bb.build_int_compare(IntPredicate::SLT, x, zero, "p"),
            _ => {
                let low = bb
                    .build_and(x, self.i64t.const_int(1, false), "low")
                    .expect("and");
                let pred = if name == "even?" {
                    IntPredicate::EQ
                } else {
                    IntPredicate::NE
                };
                bb.build_int_compare(pred, low, zero, "p")
            }
        }
        .expect("cmp")
    }

    /// An int-only binary core op over checked `Int` payloads
    /// (division by zero and `MIN/-1` branch to `slow`).
    fn int_binop(
        &self,
        f: &FnCtx<'ctx>,
        name: &str,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
        slow: BasicBlock<'ctx>,
    ) -> IntValue<'ctx> {
        match name {
            "quot" | "rem" | "mod" => self.int_div(f, name, x, y, slow),
            "urem" => {
                let nz = self
                    .builder
                    .build_int_compare(IntPredicate::NE, y, self.i64t.const_zero(), "nz")
                    .expect("cmp");
                let go = self.ctx.append_basic_block(f.func, "urem_ok");
                self.builder
                    .build_conditional_branch(nz, go, slow)
                    .expect("br");
                self.builder.position_at_end(go);
                self.builder
                    .build_int_unsigned_rem(x, y, "urem")
                    .expect("urem")
            }
            "unchecked-add" => self.builder.build_int_add(x, y, "uadd").expect("add"),
            "unchecked-subtract" => self.builder.build_int_sub(x, y, "usub").expect("sub"),
            "unchecked-multiply" => self.builder.build_int_mul(x, y, "umul").expect("mul"),
            "max" | "min" => {
                let pred = if name == "max" {
                    IntPredicate::SGE
                } else {
                    IntPredicate::SLE
                };
                let pick = self
                    .builder
                    .build_int_compare(pred, x, y, "pick")
                    .expect("cmp");
                self.builder
                    .build_select(pick, x, y, "mm")
                    .expect("sel")
                    .into_int_value()
            }
            _ => {
                let bb = &self.builder;
                let sh = bb
                    .build_and(y, self.i64t.const_int(63, false), "sh")
                    .expect("and");
                match name {
                    "bit-and" => bb.build_and(x, y, "r"),
                    "bit-or" => bb.build_or(x, y, "r"),
                    "bit-xor" => bb.build_xor(x, y, "r"),
                    "bit-shift-left" => bb.build_left_shift(x, sh, "r"),
                    "bit-shift-right" => bb.build_right_shift(x, sh, true, "r"),
                    _ => bb.build_right_shift(x, sh, false, "r"),
                }
                .expect("bit")
            }
        }
    }

    /// `quot`/`rem`/`mod` on ints; the native handles zero and overflow.
    fn int_div(
        &self,
        f: &FnCtx<'ctx>,
        name: &str,
        x: IntValue<'ctx>,
        y: IntValue<'ctx>,
        slow: BasicBlock<'ctx>,
    ) -> IntValue<'ctx> {
        let bb = &self.builder;
        let zero = self.i64t.const_zero();
        let y0 = bb
            .build_int_compare(IntPredicate::EQ, y, zero, "y0")
            .expect("cmp");
        let ym1 = bb
            .build_int_compare(IntPredicate::EQ, y, self.i64t.const_all_ones(), "ym1")
            .expect("cmp");
        let xmin = bb
            .build_int_compare(
                IntPredicate::EQ,
                x,
                self.i64t.const_int(i64::MIN as u64, true),
                "xmin",
            )
            .expect("cmp");
        let ovf = bb.build_and(ym1, xmin, "ovf").expect("and");
        let bad = bb.build_or(y0, ovf, "bad").expect("or");
        let ok = self.ctx.append_basic_block(f.func, "div_ok");
        bb.build_conditional_branch(bad, slow, ok).expect("br");
        self.builder.position_at_end(ok);
        let bb = &self.builder;
        match name {
            "quot" => bb.build_int_signed_div(x, y, "q").expect("div"),
            "rem" => bb.build_int_signed_rem(x, y, "r").expect("rem"),
            _ => {
                // Clojure `mod`: the remainder takes the divisor's sign.
                let m = bb.build_int_signed_rem(x, y, "m").expect("rem");
                let xor = bb.build_xor(m, y, "x").expect("xor");
                let diff = bb
                    .build_int_compare(IntPredicate::SLT, xor, zero, "diff")
                    .expect("cmp");
                let nz = bb
                    .build_int_compare(IntPredicate::NE, m, zero, "nz")
                    .expect("cmp");
                let fix = bb.build_and(diff, nz, "fix").expect("and");
                let adj = bb.build_int_add(m, y, "adj").expect("add");
                bb.build_select(fix, adj, m, "mod")
                    .expect("sel")
                    .into_int_value()
            }
        }
    }

    /// Branch to `fast` when every slot holds an `Int`, else `slow`.
    fn when_ints(&self, f: &FnCtx<'ctx>, slots: &[PointerValue<'ctx>], slow: BasicBlock<'ctx>) {
        self.when_tag(f, slots, TAG_INT, slow);
    }

    /// Continue in a fresh block when every slot has tag `tag`, else
    /// branch to `slow`.
    fn when_tag(
        &self,
        f: &FnCtx<'ctx>,
        slots: &[PointerValue<'ctx>],
        tag: u64,
        slow: BasicBlock<'ctx>,
    ) {
        let want = self.i8t.const_int(tag, false);
        let mut all = self.ctx.bool_type().const_int(1, false);
        for s in slots {
            let is = self
                .builder
                .build_int_compare(IntPredicate::EQ, self.tag(*s), want, "is_tag")
                .expect("cmp");
            all = self.builder.build_and(all, is, "ints").expect("and");
        }
        let fast = self.ctx.append_basic_block(f.func, "intr_fast");
        self.builder
            .build_conditional_branch(all, fast, slow)
            .expect("br");
        self.builder.position_at_end(fast);
    }

    /// Inline a core fn by name when it has an intrinsic: returns
    /// `false` (nothing emitted) when it does not. Int-only ops guard
    /// on `Int` args and branch to `slow` otherwise; every emitted
    /// fast path ends by branching to `done`, and the caller positions
    /// at `slow` next.
    fn finish_bool(&self, func: FunctionValue<'ctx>, sink: &BoolSink<'ctx>, bit: IntValue<'ctx>) {
        let cur = self.builder.get_insert_block().expect("bb");
        match sink {
            BoolSink::Slot { dest, done } => {
                self.write_bool(func, *dest, bit);
                self.builder.build_unconditional_branch(*done).expect("br");
            }
            BoolSink::Jump { join, phi } => {
                phi.add_incoming(&[(&bit, cur)]);
                self.builder.build_unconditional_branch(*join).expect("br");
            }
        }
    }

    /// Inline predicate intrinsics (`nil?`, `some?`, `not`, `=`, `not=`, `==`,
    /// `zero?`, `pos?`, `neg?`, `even?`, `odd?`), emitting directly into `sink`.
    fn lower_pred_intrinsic(
        &self,
        f: &FnCtx<'ctx>,
        name: &str,
        a: &[PointerValue<'ctx>],
        sink: &BoolSink<'ctx>,
        slow: BasicBlock<'ctx>,
    ) -> bool {
        match (name, a.len()) {
            ("nil?" | "some?" | "not", 1) => {
                let r = self.any_pred(name, a[0]);
                self.finish_bool(f.func, sink, r);
                true
            }
            ("=" | "not=", 2) => {
                let other = self.ctx.append_basic_block(f.func, "eq_other");
                self.when_ints(f, a, other);
                let (x, y) = (self.int_payload(a[0]), self.int_payload(a[1]));
                let pred = if name == "not=" {
                    IntPredicate::NE
                } else {
                    IntPredicate::EQ
                };
                let r = self
                    .builder
                    .build_int_compare(pred, x, y, "eq")
                    .expect("cmp");
                self.finish_bool(f.func, sink, r);
                self.builder.position_at_end(other);
                self.when_tag(f, a, TAG_CHAR, slow);
                let (x, y) = (self.char_payload(a[0]), self.char_payload(a[1]));
                let r = self
                    .builder
                    .build_int_compare(pred, x, y, "ceq")
                    .expect("cmp");
                self.finish_bool(f.func, sink, r);
                true
            }
            ("==", 2) => {
                self.when_ints(f, a, slow);
                let (x, y) = (self.int_payload(a[0]), self.int_payload(a[1]));
                let r = self
                    .builder
                    .build_int_compare(IntPredicate::EQ, x, y, "eq")
                    .expect("cmp");
                self.finish_bool(f.func, sink, r);
                true
            }
            ("zero?" | "pos?" | "neg?" | "even?" | "odd?", 1) => {
                self.when_ints(f, a, slow);
                let r = self.int_pred(name, self.int_payload(a[0]));
                self.finish_bool(f.func, sink, r);
                true
            }
            _ => false,
        }
    }

    /// Lower a scalar-result comparison (`<`, `<=`, `>`, `>=`) into `sink` without
    /// boxing intermediate booleans when `sink` is a branch jump.
    fn lower_cmp_arith(
        &self,
        f: &FnCtx<'ctx>,
        op: clj_eval::ext::FastArith,
        elems: &[PointerValue<'ctx>],
        sink: &BoolSink<'ctx>,
        slow: BasicBlock<'ctx>,
    ) {
        if elems.len() == 2 {
            self.lower_cmp_pair(f, op, elems[0], elems[1], sink, slow);
            return;
        }
        let false_bb = self.ctx.append_basic_block(f.func, "cmp_false");
        for i in 0..elems.len() - 1 {
            if i + 2 == elems.len() {
                self.lower_cmp_pair(f, op, elems[i], elems[i + 1], sink, slow);
                break;
            }
            let here = self.builder.get_insert_block().expect("bb");
            let step_join = self.ctx.append_basic_block(f.func, "cmp_step");
            self.builder.position_at_end(step_join);
            let phi = self
                .builder
                .build_phi(self.ctx.bool_type(), "step_cmp")
                .expect("phi");
            self.builder.position_at_end(here);
            let next_bb = self.ctx.append_basic_block(f.func, "cmp_next");
            let step_sink = BoolSink::Jump {
                join: step_join,
                phi,
            };
            self.lower_cmp_pair(f, op, elems[i], elems[i + 1], &step_sink, slow);
            self.builder.position_at_end(step_join);
            self.builder
                .build_conditional_branch(phi.as_basic_value().into_int_value(), next_bb, false_bb)
                .expect("br");
            self.builder.position_at_end(next_bb);
        }
        let saved = self.builder.get_insert_block().expect("chain block");
        self.builder.position_at_end(false_bb);
        self.finish_bool(f.func, sink, self.ctx.bool_type().const_zero());
        self.builder.position_at_end(saved);
    }

    fn lower_cmp_pair(
        &self,
        f: &FnCtx<'ctx>,
        op: clj_eval::ext::FastArith,
        lhs: PointerValue<'ctx>,
        rhs: PointerValue<'ctx>,
        sink: &BoolSink<'ctx>,
        slow: BasicBlock<'ctx>,
    ) {
        let ints = self.both_ints(lhs, Some(rhs));
        let fastb = self.ctx.append_basic_block(f.func, "cmp_fast");
        let dbl_check = self.ctx.append_basic_block(f.func, "cmp_dbl_check");
        self.builder
            .build_conditional_branch(ints, fastb, dbl_check)
            .expect("br");
        // Doubles (and int/double mixes): f64 math like the native.
        self.builder.position_at_end(dbl_check);
        self.lower_double_cmp(f, op, lhs, rhs, sink, slow);
        self.builder.position_at_end(fastb);
        self.emit_int_cmp(f, op, self.int_payload(lhs), self.int_payload(rhs), sink);
    }

    fn lower_intrinsic(
        &mut self,
        f: &mut FnCtx<'ctx>,
        name: &str,
        a: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) -> bool {
        let sink = BoolSink::Slot { dest, done };
        if self.lower_pred_intrinsic(f, name, a, &sink, slow) {
            return true;
        }
        let n = a.len();
        match (name, n) {
            ("double", 1) => {
                self.when_numeric(f, a, slow);
                let d = self.num_as_f64(a[0]);
                self.write_double(f.func, dest, d);
            }
            ("int" | "long", 1) => {
                self.lower_int_long_cast(f, name == "long", a[0], dest, slow, done);
                return true;
            }
            ("char", 1) => {
                self.lower_char_cast(f, a[0], dest, slow, done);
                return true;
            }
            ("bit-not" | "unchecked-inc" | "unchecked-dec" | "unchecked-negate", 1) => {
                self.when_ints(f, a, slow);
                let x = self.int_payload(a[0]);
                let r = self.int_unop(name, x);
                self.write_int(f.func, dest, r);
            }
            ("max" | "min", 2..=8) => {
                self.lower_minmax(f, name == "max", a, dest, slow, done);
                return true;
            }
            (
                "quot" | "rem" | "mod" | "unchecked-add" | "unchecked-subtract"
                | "unchecked-multiply",
                2,
            )
            | (
                "bit-and"
                | "bit-or"
                | "bit-xor"
                | "bit-shift-left"
                | "bit-shift-right"
                | "unsigned-bit-shift-right",
                2,
            ) => {
                self.when_ints(f, a, slow);
                let (x, y) = (self.int_payload(a[0]), self.int_payload(a[1]));
                let r = self.int_binop(f, name, x, y, slow);
                self.write_int(f.func, dest, r);
            }
            _ => return false,
        }
        self.builder.build_unconditional_branch(done).expect("br");
        true
    }

    fn int_unop(&self, name: &str, x: IntValue<'ctx>) -> IntValue<'ctx> {
        let one = self.i64t.const_int(1, false);
        match name {
            "bit-not" => self.builder.build_not(x, "bnot").expect("not"),
            "unchecked-inc" => self.builder.build_int_add(x, one, "uinc").expect("add"),
            "unchecked-dec" => self.builder.build_int_sub(x, one, "udec").expect("sub"),
            _ => self
                .builder
                .build_int_sub(self.i64t.const_zero(), x, "uneg")
                .expect("sub"),
        }
    }

    fn lower_int_long_cast(
        &self,
        f: &FnCtx<'ctx>,
        long: bool,
        arg: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let tag = self.tag(arg);
        let int_bb = self.ctx.append_basic_block(f.func, "cast_i");
        let dbl_bb = self.ctx.append_basic_block(f.func, "cast_d");
        let chr_bb = self.ctx.append_basic_block(f.func, "cast_c");
        self.builder
            .build_switch(
                tag,
                slow,
                &[
                    (self.i8t.const_int(TAG_INT, false), int_bb),
                    (self.i8t.const_int(3, false), dbl_bb),
                    (self.i8t.const_int(TAG_CHAR, false), chr_bb),
                ],
            )
            .expect("switch");
        self.builder.position_at_end(int_bb);
        let iv = self.int_payload(arg);
        if !long {
            let t32 = self
                .builder
                .build_int_truncate(iv, self.i32t, "t32")
                .expect("trunc");
            let s64 = self
                .builder
                .build_int_s_extend(t32, self.i64t, "s64")
                .expect("sext");
            let fits = self
                .builder
                .build_int_compare(IntPredicate::EQ, s64, iv, "fits")
                .expect("cmp");
            let ok_bb = self.ctx.append_basic_block(f.func, "cast_i_ok");
            self.builder
                .build_conditional_branch(fits, ok_bb, slow)
                .expect("br");
            self.builder.position_at_end(ok_bb);
        }
        self.write_int(f.func, dest, iv);
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(dbl_bb);
        let d = self.double_payload(arg);
        let f64t = self.ctx.f64_type();
        let (lo, hi, hi_pred) = if long {
            (
                f64t.const_float(-9223372036854775808.0),
                f64t.const_float(9223372036854775808.0),
                inkwell::FloatPredicate::OLT,
            )
        } else {
            (
                f64t.const_float(f64::from(i32::MIN)),
                f64t.const_float(f64::from(i32::MAX)),
                inkwell::FloatPredicate::OLE,
            )
        };
        let ge = self
            .builder
            .build_float_compare(inkwell::FloatPredicate::OGE, d, lo, "dlo")
            .expect("fcmp");
        let lt = self
            .builder
            .build_float_compare(hi_pred, d, hi, "dhi")
            .expect("fcmp");
        let ok = self.builder.build_and(ge, lt, "dok").expect("and");
        let d_ok = self.ctx.append_basic_block(f.func, "cast_d_ok");
        self.builder
            .build_conditional_branch(ok, d_ok, slow)
            .expect("br");
        self.builder.position_at_end(d_ok);
        let cv = self
            .builder
            .build_float_to_signed_int(d, self.i64t, "f2i")
            .expect("fptosi");
        self.write_int(f.func, dest, cv);
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(chr_bb);
        let c = self.char_payload(arg);
        let cp = self
            .builder
            .build_int_z_extend(c, self.i64t, "cp")
            .expect("zext");
        self.write_int(f.func, dest, cp);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn lower_char_cast(
        &self,
        f: &FnCtx<'ctx>,
        arg: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        let tag = self.tag(arg);
        let int_bb = self.ctx.append_basic_block(f.func, "ch_i");
        let chr_bb = self.ctx.append_basic_block(f.func, "ch_c");
        self.builder
            .build_switch(
                tag,
                slow,
                &[
                    (self.i8t.const_int(TAG_INT, false), int_bb),
                    (self.i8t.const_int(TAG_CHAR, false), chr_bb),
                ],
            )
            .expect("switch");
        self.builder.position_at_end(int_bb);
        let cp = self.char_offset(f, arg, 0, slow);
        self.write_char(f.func, dest, cp);
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(chr_bb);
        let c = self.char_payload(arg);
        self.write_char(f.func, dest, c);
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn lower_minmax(
        &mut self,
        f: &mut FnCtx<'ctx>,
        is_max: bool,
        elems: &[PointerValue<'ctx>],
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        if elems.len() == 2 {
            self.lower_minmax_step(f, is_max, elems[0], elems[1], dest, slow, done);
            return;
        }
        let acc = self.slot(f);
        for i in 1..elems.len() {
            let lhs = if i == 1 { elems[0] } else { acc };
            let last = i + 1 == elems.len();
            let out = if last { dest } else { acc };
            let step_done = if last {
                done
            } else {
                self.ctx.append_basic_block(f.func, "mm_step")
            };
            self.lower_minmax_step(f, is_max, lhs, elems[i], out, slow, step_done);
            if !last {
                self.builder.position_at_end(step_done);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_minmax_step(
        &self,
        f: &FnCtx<'ctx>,
        is_max: bool,
        lhs: PointerValue<'ctx>,
        rhs: PointerValue<'ctx>,
        dest: PointerValue<'ctx>,
        slow: BasicBlock<'ctx>,
        done: BasicBlock<'ctx>,
    ) {
        use inkwell::FloatPredicate;
        self.when_numeric(f, &[lhs, rhs], slow);
        let ints = self.both_ints(lhs, Some(rhs));
        let int_bb = self.ctx.append_basic_block(f.func, "mm_int");
        let dbl_bb = self.ctx.append_basic_block(f.func, "mm_dbl");
        self.builder
            .build_conditional_branch(ints, int_bb, dbl_bb)
            .expect("br");

        self.builder.position_at_end(int_bb);
        let (ix, iy) = (self.int_payload(lhs), self.int_payload(rhs));
        let pred = if is_max {
            IntPredicate::SGT
        } else {
            IntPredicate::SLT
        };
        let ipick = self
            .builder
            .build_int_compare(pred, ix, iy, "ipick")
            .expect("cmp");
        let iwin = self
            .builder
            .build_select(ipick, ix, iy, "iwin")
            .expect("sel")
            .into_int_value();
        self.write_int(f.func, dest, iwin);
        self.builder.build_unconditional_branch(done).expect("br");

        self.builder.position_at_end(dbl_bb);
        let (fx, fy) = (self.num_as_f64(lhs), self.num_as_f64(rhs));
        // Mirror core::minmax: strict winner keeps incumbent, NaN incumbent wins.
        let x_nan = self
            .builder
            .build_float_compare(FloatPredicate::UNO, fx, fx, "xnan")
            .expect("fcmp");
        let fpred = if is_max {
            FloatPredicate::OGT
        } else {
            FloatPredicate::OLT
        };
        let fcmp = self
            .builder
            .build_float_compare(fpred, fx, fy, "fcmp")
            .expect("fcmp");
        let fpick = self.builder.build_or(x_nan, fcmp, "fpick").expect("or");
        let win_ptr = self
            .builder
            .build_select(fpick, lhs, rhs, "winp")
            .expect("sel")
            .into_pointer_value();
        let win_bits = self
            .builder
            .build_load(self.slot_ty, win_ptr, "winv")
            .expect("load");
        self.drop_v(f.func, dest);
        self.builder.build_store(dest, win_bits).expect("store");
        self.builder.build_unconditional_branch(done).expect("br");
    }

    fn lower_const(
        &mut self,
        func: FunctionValue<'ctx>,
        v: &Value,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        match v {
            Value::Nil => self.write_nil(func, dest),
            Value::Int(n) => self.write_int(func, dest, self.i64t.const_int(*n as u64, true)),
            Value::Bool(b) => {
                let bit = self.ctx.bool_type().const_int(u64::from(*b), false);
                self.write_bool(func, dest, bit);
            }
            Value::Double(d) => {
                let fv = self.ctx.f64_type().const_float(*d);
                self.write_double(func, dest, fv);
            }
            Value::Char(c) => {
                self.drop_v(func, dest);
                self.write_tag(dest, TAG_CHAR);
                let cp = self.i32t.const_int(u64::from(u32::from(*c)), false);
                self.builder
                    .build_store(self.byte_at(dest, 4), cp)
                    .expect("store");
            }
            Value::Var(var) => {
                let k = self.var_of(var);
                self.call("rt_n_varref", None, &[dest.into(), self.u64c(k)]);
            }
            other => {
                let k = self.value_const(other)?;
                self.call("rt_n_const", None, &[dest.into(), self.u64c(k)]);
            }
        }
        Ok(())
    }

    fn meta_const(&mut self, meta: Option<&Map>) -> Result<u64, Unsupported> {
        match meta {
            Some(m) => self.value_const(&Value::Map(m.clone())),
            None => Ok(NONE),
        }
    }

    fn lower_coll(
        &mut self,
        f: &mut FnCtx<'ctx>,
        helper: &'static str,
        items: &[Expr],
        meta: Option<&Map>,
        dest: PointerValue<'ctx>,
        fallible: bool,
    ) -> Result<(), Unsupported> {
        if items.is_empty() && meta.is_none() {
            // One value per form (no allocation per evaluation). (A
            // literal with reader metadata stays per evaluation: its
            // metadata is a pool constant the init cannot read yet.)
            let site = self.consts.len();
            let k = self.constant(Const::EmptyColl { helper, site });
            self.call("rt_n_const", None, &[dest.into(), self.u64c(k)]);
            return Ok(());
        }
        let mk = self.meta_const(meta)?;
        let arr = self.lower_args(f, items)?;
        let aref = self.slots_ref(f, arr, items.len());
        let args = [dest.into(), aref.into(), self.u64c(mk)];
        if fallible {
            let st = self.call(helper, Some(self.i32t), &args).expect("st");
            self.check(f, st);
        } else {
            self.call(helper, None, &args);
        }
        Ok(())
    }

    /// A map literal. Distinct constant keyword keys (at most 8) build
    /// through a shaped `{k nil …}` template constant (#271:
    /// `rt_n_kw_map`; only the values evaluate, in order, as before);
    /// any other literal pairs up its keys and values (`rt_n_map_lit`).
    fn lower_map_lit(
        &mut self,
        f: &mut FnCtx<'ctx>,
        pairs: &[(Expr, Expr)],
        meta: Option<&Map>,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if let Some(template) = keyword_template(pairs, meta) {
            let k = self.value_const(&template)?;
            let tref = self.const_ref(k);
            let vals: Vec<Expr> = pairs.iter().map(|(_, v)| v.clone()).collect();
            let arr = self.lower_args(f, &vals)?;
            let vref = self.slots_ref(f, arr, vals.len());
            self.call(
                "rt_n_kw_map",
                None,
                &[dest.into(), tref.into(), vref.into()],
            );
            return Ok(());
        }
        let flat: Vec<Expr> = pairs
            .iter()
            .flat_map(|(k, v)| [k.clone(), v.clone()])
            .collect();
        self.lower_coll(f, "rt_n_map_lit", &flat, meta, dest, true)
    }

    fn truthy(&self, v: PointerValue<'ctx>) -> IntValue<'ctx> {
        let t = self.tag(v);
        let non_nil = self
            .builder
            .build_int_compare(IntPredicate::NE, t, self.i8t.const_zero(), "nn")
            .expect("cmp");
        let not_bool = self
            .builder
            .build_int_compare(IntPredicate::NE, t, self.i8t.const_int(1, false), "nb")
            .expect("cmp");
        let b = self
            .builder
            .build_load(self.i8t, self.byte_at(v, 1), "b")
            .expect("load")
            .into_int_value();
        let true_bool = self
            .builder
            .build_int_compare(IntPredicate::NE, b, self.i8t.const_zero(), "tb")
            .expect("cmp");
        let ok = self
            .builder
            .build_or(not_bool, true_bool, "ok")
            .expect("or");
        self.builder.build_and(non_nil, ok, "truthy").expect("and")
    }

    fn lower_cond_short_circuit(
        &mut self,
        f: &mut FnCtx<'ctx>,
        a: &Expr,
        b: &Expr,
        is_and: bool,
        then_b: BasicBlock<'ctx>,
        else_b: BasicBlock<'ctx>,
    ) -> Result<(), Unsupported> {
        let next_b = self.ctx.append_basic_block(f.func, "cond.next");
        if is_and {
            self.lower_cond(f, a, next_b, else_b)?;
        } else {
            self.lower_cond(f, a, then_b, next_b)?;
        }
        self.builder.position_at_end(next_b);
        let mark = f.env.len();
        f.env.push(None);
        let r = self.lower_cond(f, b, then_b, else_b);
        f.env.truncate(mark);
        r
    }

    fn lower_cond_if(
        &mut self,
        f: &mut FnCtx<'ctx>,
        test: &Expr,
        then: &Expr,
        els: &Expr,
        then_b: BasicBlock<'ctx>,
        else_b: BasicBlock<'ctx>,
    ) -> Result<(), Unsupported> {
        let tb = self.ctx.append_basic_block(f.func, "cond.then");
        let eb = self.ctx.append_basic_block(f.func, "cond.else");
        self.lower_cond(f, test, tb, eb)?;
        self.builder.position_at_end(tb);
        self.lower_cond(f, then, then_b, else_b)?;
        self.builder.position_at_end(eb);
        self.lower_cond(f, els, then_b, else_b)
    }

    /// Branch to `then_b` when `test` is truthy, else `else_b`, lowering
    /// short-circuit `and`/`or`, `not`, `if`, and inline predicates without
    /// boxing intermediate booleans.
    fn lower_cond(
        &mut self,
        f: &mut FnCtx<'ctx>,
        test: &Expr,
        then_b: BasicBlock<'ctx>,
        else_b: BasicBlock<'ctx>,
    ) -> Result<(), Unsupported> {
        if let Some((a, b, is_and)) = clj_eval::and_or_test(test, f.env.len()) {
            return self.lower_cond_short_circuit(f, a, b, is_and, then_b, else_b);
        }
        match test {
            Expr::Literal(v) => {
                let target = if matches!(v, Value::Nil | Value::Bool(false)) {
                    else_b
                } else {
                    then_b
                };
                self.builder.build_unconditional_branch(target).expect("br");
                return Ok(());
            }
            Expr::If {
                test: itest,
                then,
                els,
            } => {
                return self.lower_cond_if(f, itest, then, els, then_b, else_b);
            }
            Expr::DirectNative(call)
                if self.inline_arith && self.try_lower_cond_call(f, call, then_b, else_b)? =>
            {
                return Ok(());
            }
            // A local test that is not its last use reads the local's own
            // slot (#271 Slice 6i): no copy (a refcount bump for a heap
            // value) to test and then drop.
            Expr::Local(i) if !is_move(f, test) => {
                if let Some(p) = self.slot_of(f, *i) {
                    let cond = self.truthy(p);
                    self.builder
                        .build_conditional_branch(cond, then_b, else_b)
                        .expect("br");
                    return Ok(());
                }
            }
            _ => {}
        }
        let t = self.slot(f);
        self.lower(f, test, t)?;
        let cond = self.truthy(t);
        self.free_slots(f, &[t]);
        self.builder
            .build_conditional_branch(cond, then_b, else_b)
            .expect("br");
        Ok(())
    }

    fn lower_seq_test(
        &mut self,
        f: &mut FnCtx<'ctx>,
        arg: &Expr,
        then_b: BasicBlock<'ctx>,
        else_b: BasicBlock<'ctx>,
    ) -> Result<(), Unsupported> {
        let t = self.slot(f);
        let (refs, temps, moved) = self.arg_refs(f, std::iter::once(arg), t)?;
        let status = self
            .call(
                "rt_n_seq_nonempty",
                Some(self.i32t),
                &[t.into(), refs[0].into()],
            )
            .expect("seq status");
        self.check(f, status);
        let present = self.truthy(t);
        self.free_slots(f, &temps);
        self.free_slots(f, &[t]);
        self.drop_and_nil_slots(f.func, &moved);
        self.builder
            .build_conditional_branch(present, then_b, else_b)
            .expect("br");
        Ok(())
    }

    fn try_lower_cond_call(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        then_b: BasicBlock<'ctx>,
        else_b: BasicBlock<'ctx>,
    ) -> Result<bool, Unsupported> {
        use clj_eval::ext::FastArith;
        if call.var.sym.namespace() != Some("clojure.core") {
            return Ok(false);
        }
        let name = call.var.sym.name();
        let n = call.args.len();
        match (name, call.args.as_slice()) {
            ("not", [arg]) => {
                self.lower_cond(f, arg, else_b, then_b)?;
                return Ok(true);
            }
            ("seq", [arg]) => {
                self.lower_seq_test(f, arg, then_b, else_b)?;
                return Ok(true);
            }
            _ => {}
        }
        let fast = fast_op(call.fast, n);
        let is_cmp = matches!(
            fast,
            Some(FastArith::Lt | FastArith::Lte | FastArith::Gt | FastArith::Gte)
        );
        let is_pred = matches!(
            (name, n),
            (
                "nil?" | "some?" | "zero?" | "pos?" | "neg?" | "even?" | "odd?",
                1
            ) | ("=" | "not=" | "==", 2)
        );
        if !is_cmp && !is_pred {
            return Ok(false);
        }
        let slow_t = self.slot(f);
        let (refs, temps, moved) = self.arg_refs(f, call.args.iter(), slow_t)?;
        let join = self.ctx.append_basic_block(f.func, "cond.join");
        let here = self.builder.get_insert_block().expect("bb");
        self.builder.position_at_end(join);
        let phi = self
            .builder
            .build_phi(self.ctx.bool_type(), "cond")
            .expect("phi");
        self.builder.position_at_end(here);
        let sink = BoolSink::Jump { join, phi };
        let slow = self.ctx.append_basic_block(f.func, "cond.slow");
        let slow_done = self.ctx.append_basic_block(f.func, "cond.slow_done");
        let bc_sym = (fast.is_none() && self.use_bitcode)
            .then(|| clj_bc::bc_op_symbol(name, n))
            .flatten();
        let bc_block = bc_sym.map(|_| self.ctx.append_basic_block(f.func, "cond.bc"));
        let miss = bc_block.unwrap_or(slow);
        if is_cmp {
            self.lower_cmp_arith(f, fast.expect("cmp"), &refs, &sink, miss);
        } else {
            self.lower_pred_intrinsic(f, name, &refs, &sink, miss);
        }
        if let (Some(sym), Some(bb)) = (bc_sym, bc_block) {
            self.emit_bc_op(f.func, bb, sym, &refs, slow_t, slow, slow_done);
        }
        let k = self.var_of(&call.var);
        self.emit_direct_slow(f, &refs, k, n, Some(name), slow_t, slow, slow_done);
        self.builder.position_at_end(slow_done);
        let sc = self.truthy(slow_t);
        self.drop_v(f.func, slow_t);
        self.write_tag(slow_t, 0);
        self.finish_bool(f.func, &sink, sc);
        self.builder.position_at_end(join);
        self.free_slots(f, &temps);
        f.free_slots.push(slow_t);
        self.drop_and_nil_slots(f.func, &moved);
        let bit = phi.as_basic_value().into_int_value();
        self.builder
            .build_conditional_branch(bit, then_b, else_b)
            .expect("br");
        Ok(true)
    }

    fn try_lower_parse_ascii_long_if(
        &mut self,
        f: &mut FnCtx<'ctx>,
        test: &Expr,
        then: &Expr,
        els: &Expr,
        in_tail: bool,
        dest: PointerValue<'ctx>,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith {
            return Ok(false);
        }
        let Some((tok, mode)) = parse_ascii_long_if(test, then, els) else {
            return Ok(false);
        };
        if !matches!(
            f.env.get(tok),
            Some(Some(LocalRef::Slot(_) | LocalRef::Captured(_)))
        ) {
            return Ok(false);
        }
        let slot = self.local_slot(f, tok).expect("checked local slot");
        let hit = self
            .call(
                "rt_n_mapv_parse_num",
                Some(self.i8t),
                &[
                    dest.into(),
                    slot.into(),
                    self.i8t.const_int(u64::from(mode), false).into(),
                ],
            )
            .expect("hit");
        if mode != 5 {
            return Ok(true);
        }
        let else_b = self.ctx.append_basic_block(f.func, "pl_else");
        let merge = self.ctx.append_basic_block(f.func, "pl_done");
        let ok = self
            .builder
            .build_int_compare(IntPredicate::NE, hit, self.i8t.const_zero(), "pl_ok")
            .expect("cmp");
        self.builder
            .build_conditional_branch(ok, merge, else_b)
            .expect("br");
        self.builder.position_at_end(else_b);
        f.in_tail = in_tail;
        self.lower(f, els, dest)?;
        self.builder.build_unconditional_branch(merge).expect("br");
        self.builder.position_at_end(merge);
        Ok(true)
    }

    fn lower_if(
        &mut self,
        f: &mut FnCtx<'ctx>,
        test: &Expr,
        then: &Expr,
        els: &Expr,
        in_tail: bool,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if self.try_lower_parse_ascii_long_if(f, test, then, els, in_tail, dest)? {
            return Ok(());
        }
        let then_b = self.ctx.append_basic_block(f.func, "then");
        let else_b = self.ctx.append_basic_block(f.func, "else");
        let merge = self.ctx.append_basic_block(f.func, "merge");
        self.lower_cond(f, test, then_b, else_b)?;
        self.builder.position_at_end(then_b);
        f.in_tail = in_tail;
        self.lower(f, then, dest)?;
        self.builder.build_unconditional_branch(merge).expect("br");
        self.builder.position_at_end(else_b);
        f.in_tail = in_tail;
        self.lower(f, els, dest)?;
        self.builder.build_unconditional_branch(merge).expect("br");
        self.builder.position_at_end(merge);
        Ok(())
    }

    fn lower_loop(
        &mut self,
        f: &mut FnCtx<'ctx>,
        bindings: &[(Pattern, Expr)],
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        if self.try_lower_scalar_loop(f, bindings, body, dest)? {
            return Ok(());
        }
        let depth = f.env.len();
        let mut bound = Vec::new();
        let mut targets = Vec::new();
        for (pat, init) in bindings {
            let t = self.slot(f);
            self.lower(f, init, t)?;
            let before = bound.len();
            self.bind_owned_slot(f, pat, t, &mut bound)?;
            targets.push((pat.clone(), bound[before..].to_vec()));
        }
        let header = self.ctx.append_basic_block(f.func, "loop");
        self.builder.build_unconditional_branch(header).expect("br");
        self.builder.position_at_end(header);
        f.recur.push(RecurTarget {
            header,
            let_depth: f.let_slots.len(),
            patterns: targets,
        });
        let result = self.lower_body(f, body, dest);
        f.recur.pop();
        f.env.truncate(depth);
        if result.is_ok() {
            self.drop_slots(f.func, &bound);
        }
        result
    }

    fn lower_recur(&mut self, f: &mut FnCtx<'ctx>, args: &[Expr]) -> Result<(), Unsupported> {
        let target = f.recur.last().expect("recur has a target");
        let retained: Vec<_> = args
            .iter()
            .zip(&target.patterns)
            .map(|(arg, (pat, slots))| match (arg, pat, slots.as_slice()) {
                (Expr::Local(i), Pattern::Symbol(_), [dst])
                    if matches!(f.env[*i], Some(LocalRef::Slot(src)) if src == *dst) =>
                {
                    Some(*i)
                }
                _ => None,
            })
            .collect();
        let dead = Self::dead_recur_slots(f, target, args);
        let direct: Vec<_> = target
            .patterns
            .iter()
            .map(|(pat, slots)| match (pat, slots.as_slice()) {
                (Pattern::Symbol(_), [slot]) if dead.contains(slot) => Some(*slot),
                _ => None,
            })
            .collect();
        self.drop_and_nil_slots(f.func, &dead);
        let fresh = self.lower_recur_changes(f, args, &retained, &direct)?;
        // The analyzer only emits `recur` in tail position of a target.
        let target = f.recur.pop().expect("recur has a target");
        let depth = f.env.len();
        // Rebinding pushes env entries per pattern position: rebuild
        // the env so later patterns see earlier ones like a fresh bind.
        for &s in &f.let_slots[target.let_depth..] {
            self.drop_v(f.func, s);
        }
        for ((pat, slots), src) in target.patterns.iter().zip(&fresh) {
            if let Some(src) = *src {
                self.rebind_pattern(f, pat, src, slots)?;
            }
        }
        f.env.truncate(depth);
        let fresh: Vec<_> = fresh.into_iter().flatten().collect();
        self.free_slots(f, &fresh);
        self.builder
            .build_unconditional_branch(target.header)
            .expect("br");
        f.recur.push(target);
        self.dead_end(f);
        Ok(())
    }

    /// A replaced binding that none of the operands or pattern defaults
    /// read can release its old value before evaluating the new values.
    fn dead_recur_slots(
        f: &FnCtx<'ctx>,
        target: &RecurTarget<'ctx>,
        args: &[Expr],
    ) -> Vec<PointerValue<'ctx>> {
        let mut used = BTreeSet::new();
        for arg in args {
            reads(arg, &mut used);
        }
        for (pat, _) in &target.patterns {
            pattern_children(pat, &mut |e| reads(e, &mut used));
        }
        let live: Vec<_> = used
            .into_iter()
            .filter_map(|i| match f.env.get(i) {
                Some(Some(LocalRef::Slot(slot))) => Some(*slot),
                _ => None,
            })
            .collect();
        target
            .patterns
            .iter()
            .flat_map(|(_, slots)| slots.iter().copied())
            .filter(|slot| !live.contains(slot))
            .collect()
    }

    fn lower_recur_changes(
        &mut self,
        f: &mut FnCtx<'ctx>,
        args: &[Expr],
        retained: &[Option<usize>],
        direct: &[Option<PointerValue<'ctx>>],
    ) -> Result<Vec<Option<PointerValue<'ctx>>>, Unsupported> {
        // The unchanged slots remain live at the back edge, even when
        // another operand references them at its own last use.
        let moves = f.moves.clone();
        f.moves.retain(|m| !retained.contains(&Some(m.1)));
        let fresh = args
            .iter()
            .zip(retained)
            .zip(direct)
            .map(|((expr, keep), slot)| {
                if keep.is_some() {
                    return Ok(None);
                }
                let dst = slot.unwrap_or_else(|| self.slot(f));
                self.lower(f, expr, dst)?;
                // A simple dead binding receives its operand directly.
                Ok(slot.is_none().then_some(dst))
            })
            .collect();
        f.moves = moves;
        fresh
    }

    /// Build the captured array for a fn created at `base` and make the
    /// closure value in `dest`.
    fn make_closure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        fun: &FunExpr,
        base: usize,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let (k, captured) = self.lower_fun(fun, base, f)?;
        let (arr, elems) = self.slot_array(f, captured.len());
        for (idx, e) in captured.iter().zip(&elems) {
            let src = self.local_slot(f, *idx).expect("analyzed local is visible");
            self.clone_v(f.func, *e, src);
        }
        let cref = self.slots_ref(f, arr, captured.len());
        self.call(
            "rt_n_make_fn",
            None,
            &[dest.into(), self.u64c(k), cref.into()],
        );
        // The closure owns copies; release ours now.
        self.drop_slots(f.func, &elems);
        Ok(())
    }

    fn lower_letfn(
        &mut self,
        f: &mut FnCtx<'ctx>,
        fns: &[(String, FunExpr)],
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let depth = f.env.len();
        let mut cells = Vec::with_capacity(fns.len());
        for _ in fns {
            let c = self.slot(f);
            self.call("rt_n_cell_new", None, &[c.into()]);
            f.env.push(Some(LocalRef::Cell(c)));
            cells.push(c);
        }
        let base = f.env.len();
        for ((_, fun), cell) in fns.iter().zip(&cells) {
            let t = self.slot(f);
            self.make_closure(f, fun, base, t)?;
            self.call("rt_n_cell_set", None, &[(*cell).into(), t.into()]);
            self.drop_v(f.func, t);
        }
        let r = self.lower_body(f, body, dest);
        f.env.truncate(depth);
        r
    }

    /// A body run under a dynamic extent: compiled as a zero-argument
    /// closure (or a one-argument handler binding at the current
    /// frame length) whose value lands in `dest`.
    fn body_closure(
        &mut self,
        f: &mut FnCtx<'ctx>,
        params: usize,
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let fun = FunExpr {
            display: "clojure.core/fn".to_owned(),
            arities: std::sync::Arc::from([Arity {
                fixed: (0..params)
                    .map(|i| Pattern::Symbol(format!("p{i}")))
                    .collect(),
                rest: None,
                body: body.to_vec(),
            }]),
        };
        let base = f.env.len();
        self.make_closure(f, &fun, base, dest)
    }

    fn lower_try(
        &mut self,
        f: &mut FnCtx<'ctx>,
        body: &[Expr],
        catches: &[clj_eval::expr::Catch],
        fin: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let b = self.slot(f);
        self.body_closure(f, 0, body, b)?;
        let (harr, hs) = self.slot_array(f, catches.len());
        let mut classes = Vec::new();
        for (c, h) in catches.iter().zip(&hs) {
            assert_eq!(c.slot, f.env.len(), "a catch binds the next local slot");
            self.body_closure(f, 1, &c.body, *h)?;
            classes.push(Value::Str(std::sync::Arc::from(c.class.as_str())));
        }
        let ck = self.value_const(&Value::Vector(Vector::from_vec(classes)))?;
        let fin_ptr = if fin.is_empty() {
            self.ptr.const_null()
        } else {
            let s = self.slot(f);
            self.body_closure(f, 0, fin, s)?;
            s
        };
        let href = self.slots_ref(f, harr, catches.len());
        let st = self
            .call(
                "rt_n_try",
                Some(self.i32t),
                &[
                    dest.into(),
                    b.into(),
                    self.u64c(ck),
                    href.into(),
                    fin_ptr.into(),
                ],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    fn lower_binding(
        &mut self,
        f: &mut FnCtx<'ctx>,
        pairs: &[(clj_value::Var, Expr)],
        body: &[Expr],
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let exprs: Vec<Expr> = pairs.iter().map(|(_, e)| e.clone()).collect();
        let vals = self.lower_args(f, &exprs)?;
        let ks: Vec<u64> = pairs.iter().map(|(v, _)| self.var_of(v)).collect();
        let karr = self.u64_array(&ks);
        let b = self.slot(f);
        self.body_closure(f, 0, body, b)?;
        let vref = self.slots_ref(f, vals, pairs.len());
        let st = self
            .call(
                "rt_n_binding",
                Some(self.i32t),
                &[dest.into(), karr.into(), vref.into(), b.into()],
            )
            .expect("st");
        self.check(f, st);
        Ok(())
    }

    /// A constant `CSlice<u64>` header over `values`.
    fn u64_array(&mut self, values: &[u64]) -> PointerValue<'ctx> {
        if values.is_empty() {
            return self.const_slice(self.ptr.const_null(), 0);
        }
        let consts: Vec<IntValue> = values
            .iter()
            .map(|v| self.i64t.const_int(*v, false))
            .collect();
        let arr = self.i64t.const_array(&consts);
        let g = self.const_global(&arr, "cljk");
        self.const_slice(g, values.len() as u64)
    }

    /// `t = init` built from the longs a build-time fold computed (#271
    /// Slice 6g, [`fold`]): `(mapv F (range …))` over literal bounds, or
    /// `(mapv F table)` over an earlier folded `def` whose var is stable
    /// here, with `F` a literal one-arg `fn` or a fn by name. Only when the
    /// program cannot rebind core vars (the fold calls their roots).
    fn try_fold_init(
        &mut self,
        f: &FnCtx<'ctx>,
        sym: &Symbol,
        init: &Expr,
        t: PointerValue<'ctx>,
    ) -> bool {
        let Some(table) = self.inline_arith.then(|| self.fold_init(f, init)).flatten() else {
            return false;
        };
        let bits: Vec<u64> = table.items.iter().map(|&n| n as u64).collect();
        let items = self.u64_array(&bits);
        let ends = self.u64_array(&table.ends);
        self.call(
            "rt_n_int_table",
            None,
            &[t.into(), items.into(), ends.into()],
        );
        let ns = sym.namespace().unwrap_or("user").to_owned();
        self.folded.insert((ns, sym.name().to_owned()), table);
        true
    }

    /// A `def`'s value slot: its init lowered (or folded), else null.
    fn lower_def_init(
        &mut self,
        f: &mut FnCtx<'ctx>,
        sym: &Symbol,
        init: Option<&Expr>,
    ) -> Result<PointerValue<'ctx>, Unsupported> {
        let Some(e) = init else {
            return Ok(self.ptr.const_null());
        };
        let t = self.slot(f);
        if !self.try_fold_init(f, sym, e, t) {
            self.lower(f, e, t)?;
        }
        Ok(t)
    }

    fn fold_init(&self, f: &FnCtx<'ctx>, init: &Expr) -> Option<fold::Table> {
        let Expr::DirectNative(call) = init else {
            return None;
        };
        let ("mapv", [fe, coll]) = core_call(init)? else {
            return None;
        };
        let base = f.env.len();
        let fun = match inline_fn(fe, 1) {
            Some((_, arity)) => arity,
            None => &self.named_fn(fe, 1, base, call.span)?.arities[0],
        };
        let source = match (core_call(coll), coll) {
            (Some(("range", args)), _) => fold::Source::Range(args),
            (_, Expr::Global(var)) if self.stable_of(var).is_some_and(|sr| self.unit > sr.unit) => {
                let ns = var.sym.namespace().unwrap_or("user").to_owned();
                let key = (ns, var.sym.name().to_owned());
                fold::Source::Table(self.folded.get(&key)?)
            }
            _ => return None,
        };
        fold::fold(fun, base, source)
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_def(
        &mut self,
        f: &mut FnCtx<'ctx>,
        sym: &Symbol,
        doc: Option<&str>,
        init: Option<&Expr>,
        meta: Option<&[(Expr, Expr)]>,
        span: clj_reader::Span,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let inert_free;
        let (sym, meta) = if self.var_meta {
            (sym, meta)
        } else {
            inert_free = without_inert_def_meta(sym, meta);
            (&inert_free.0, inert_free.1.as_deref())
        };
        // A plain qualified name targets its declared var slot (no
        // symbol constant, no second intern); a name with metadata keeps
        // its symbol (`:dynamic`, `:private`, … live on it).
        let (begin, finish, key) = match (sym.namespace(), sym.meta()) {
            (Some(ns), None) => (
                "rt_n_def_begin_var",
                "rt_n_def_finish_var",
                self.var(ns, sym.name()),
            ),
            _ => (
                "rt_n_def_begin",
                "rt_n_def_finish",
                self.value_const(&Value::Symbol(sym.clone()))?,
            ),
        };
        let dk = match doc {
            Some(d) => self.constant(Const::Str(d.to_owned())),
            None => NONE,
        };
        let id = self
            .call(begin, Some(self.i64t), &[self.u64c(key)])
            .expect("id");
        let value = self.lower_def_init(f, sym, init)?;
        let mref = match meta {
            Some(pairs) => {
                let flat: Vec<Expr> = pairs
                    .iter()
                    .flat_map(|(k, v)| [k.clone(), v.clone()])
                    .collect();
                let marr = self.lower_args(f, &flat)?;
                self.slots_ref(f, marr, flat.len())
            }
            None => self.ptr.const_null(),
        };
        let st = self
            .call(
                finish,
                Some(self.i32t),
                &[
                    dest.into(),
                    id.into(),
                    self.u64c(key),
                    self.u64c(dk),
                    value.into(),
                    mref.into(),
                    self.i32t.const_int(u64::from(span.line), false).into(),
                    self.i32t.const_int(u64::from(span.col), false).into(),
                ],
            )
            .expect("st");
        self.check(f, st);
        let ns = sym.namespace().unwrap_or("user").to_owned();
        // A bare `(def name)` leaves an existing root untouched. Its
        // null init is not a value to clone into a stable slot.
        if init.is_some()
            && let Some(sr) = self.stable.get(&(ns, sym.name().to_owned())).copied()
        {
            // The root is the init value itself (`def_finish` stores a
            // clone of it): fill the cache from the slot, no var lookup.
            self.clone_v(f.func, sr.root, value);
            self.publish_root(sr);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_case(
        &mut self,
        f: &mut FnCtx<'ctx>,
        expr: &Expr,
        shift: i32,
        mask: i32,
        default: &Expr,
        cases: &[(i32, Expr, Expr)],
        skip: &[i32],
        test: CaseTest,
        dest: PointerValue<'ctx>,
    ) -> Result<(), Unsupported> {
        let v = self.slot(f);
        self.lower(f, expr, v)?;
        let desc = Value::Vector(Vector::from_vec(vec![
            Value::Int(i64::from(shift)),
            Value::Int(i64::from(mask)),
            Value::Int(match test {
                CaseTest::Int => 0,
                CaseTest::HashEquiv => 1,
                CaseTest::HashIdentity => 2,
            }),
            Value::Vector(Vector::from_vec(
                cases
                    .iter()
                    .map(|(k, _, _)| Value::Int(i64::from(*k)))
                    .collect(),
            )),
            Value::Vector(Vector::from_vec(
                skip.iter().map(|k| Value::Int(i64::from(*k))).collect(),
            )),
        ]));
        let ck = self.value_const(&desc)?;
        let sel = {
            let here = self.builder.get_insert_block().expect("positioned");
            self.builder.position_at_end(f.entry);
            let p = self.builder.build_alloca(self.i64t, "sel").expect("alloca");
            self.builder.position_at_end(here);
            p
        };
        let realized = self.slot(f);
        let st = self
            .call(
                "rt_n_case",
                Some(self.i32t),
                &[sel.into(), realized.into(), v.into(), self.u64c(ck)],
            )
            .expect("st");
        self.check(f, st);
        let selv = self
            .builder
            .build_load(self.i64t, sel, "sel")
            .expect("load")
            .into_int_value();
        let idx = self
            .builder
            .build_and(selv, self.i64t.const_int(0xffff_ffff, false), "idx")
            .expect("and");
        let checked = self
            .builder
            .build_right_shift(selv, self.i64t.const_int(32, false), false, "chk")
            .expect("shr");
        let default_b = self.ctx.append_basic_block(f.func, "case_default");
        let merge = self.ctx.append_basic_block(f.func, "case_end");
        let is_default = self
            .builder
            .build_int_compare(IntPredicate::EQ, selv, self.i64t.const_all_ones(), "dflt")
            .expect("cmp");
        let dispatch = self.ctx.append_basic_block(f.func, "case_dispatch");
        self.builder
            .build_conditional_branch(is_default, default_b, dispatch)
            .expect("br");
        self.builder.position_at_end(dispatch);
        let mut arms = Vec::new();
        let mut blocks = Vec::new();
        for i in 0..cases.len() {
            let b = self.ctx.append_basic_block(f.func, "case_arm");
            arms.push((self.i64t.const_int(i as u64, false), b));
            blocks.push(b);
        }
        self.builder
            .build_switch(idx, default_b, &arms)
            .expect("switch");
        for ((_, t, then), b) in cases.iter().zip(blocks) {
            self.builder.position_at_end(b);
            let do_check = self
                .builder
                .build_int_compare(IntPredicate::NE, checked, self.i64t.const_zero(), "c")
                .expect("cmp");
            let check_b = self.ctx.append_basic_block(f.func, "case_check");
            let then_b = self.ctx.append_basic_block(f.func, "case_then");
            self.builder
                .build_conditional_branch(do_check, check_b, then_b)
                .expect("br");
            self.builder.position_at_end(check_b);
            let tv = self.slot(f);
            self.lower(f, t, tv)?;
            let eq = {
                let here = self.builder.get_insert_block().expect("positioned");
                self.builder.position_at_end(f.entry);
                let p = self.builder.build_alloca(self.i8t, "eq").expect("alloca");
                self.builder.position_at_end(here);
                p
            };
            let st = self
                .call(
                    "rt_n_equiv",
                    Some(self.i32t),
                    &[eq.into(), realized.into(), tv.into()],
                )
                .expect("st");
            self.check(f, st);
            let eqv = self
                .builder
                .build_load(self.i8t, eq, "eqv")
                .expect("load")
                .into_int_value();
            let hit = self
                .builder
                .build_int_compare(IntPredicate::NE, eqv, self.i8t.const_zero(), "hit")
                .expect("cmp");
            self.builder
                .build_conditional_branch(hit, then_b, default_b)
                .expect("br");
            self.builder.position_at_end(then_b);
            self.lower(f, then, dest)?;
            self.builder.build_unconditional_branch(merge).expect("br");
        }
        self.builder.position_at_end(default_b);
        self.lower(f, default, dest)?;
        self.builder.build_unconditional_branch(merge).expect("br");
        self.builder.position_at_end(merge);
        Ok(())
    }

    // ---- program wiring ------------------------------------------------------

    fn lower_const_init(&mut self) -> FunctionValue<'ctx> {
        let mut f = self.begin_fn("cljconst_init", Vec::new());
        let t = self.slot(&mut f);
        let consts = self.consts.clone();
        for (k, c) in consts.iter().enumerate() {
            match c {
                Const::Str(s) => {
                    let p = self.str_ptr(s);
                    self.call("rt_n_str", None, &[t.into(), p.into()]);
                }
                Const::Keyword(ns, name) | Const::Symbol(ns, name) => {
                    let np = match ns {
                        Some(ns) => self.str_ptr(ns),
                        None => self.ptr.const_null(),
                    };
                    let p = self.str_ptr(name);
                    let h = if matches!(c, Const::Keyword(..)) {
                        "rt_n_kw"
                    } else {
                        "rt_n_sym"
                    };
                    self.call(h, None, &[t.into(), np.into(), p.into()]);
                }
                Const::Regex(text) => {
                    let p = self.str_ptr(text);
                    self.call("rt_n_regex", None, &[t.into(), p.into()]);
                }
                Const::StaticField(class, field) => {
                    let cp = self.str_ptr(class);
                    let fp = self.str_ptr(field);
                    self.call("rt_n_static_field", None, &[t.into(), cp.into(), fp.into()]);
                }
                Const::Class(name) => {
                    let p = self.str_ptr(name);
                    self.call("rt_n_class", None, &[t.into(), p.into()]);
                }
                Const::Read(text) => {
                    let p = self.str_ptr(text);
                    self.call("rt_n_read", None, &[t.into(), p.into()]);
                }
                Const::MetaSymbol { ns, name, meta } => {
                    self.init_meta_symbol(&mut f, t, ns.as_deref(), name, meta);
                }
                Const::Coll(kind, items) => self.init_coll(&mut f, t, *kind, items),
                Const::EmptyColl { helper, .. } => {
                    let empty = self.const_slice(self.ptr.const_null(), 0);
                    let args = [t.into(), empty.into(), self.u64c(NONE)];
                    if *helper == "rt_n_vec_lit" {
                        self.call(helper, None, &args);
                    } else {
                        let st = self.call(helper, Some(self.i32t), &args).expect("st");
                        self.check(&f, st);
                    }
                }
            }
            self.call("rt_n_set_const", None, &[self.u64c(k as u64), t.into()]);
        }
        let result = self.slot(&mut f);
        self.end_fn(f, result)
    }

    /// Build a [`Const::MetaSymbol`] into `t`: its metadata pairs into a
    /// slot array, then `rt_n_meta_sym`.
    fn init_meta_symbol(
        &mut self,
        f: &mut FnCtx<'ctx>,
        t: PointerValue<'ctx>,
        ns: Option<&str>,
        name: &str,
        meta: &[(MetaVal, MetaVal)],
    ) {
        let n = meta.len() * 2;
        let (arr, elems) = self.slot_array(f, n);
        for ((key, val), pair) in meta.iter().zip(elems.chunks(2)) {
            self.init_meta_val(f.func, key, pair[0]);
            self.init_meta_val(f.func, val, pair[1]);
        }
        let kvs = self.slots_ref(f, arr, n);
        let np = self.opt_str_ptr(ns);
        let p = self.str_ptr(name);
        self.call(
            "rt_n_meta_sym",
            None,
            &[t.into(), np.into(), p.into(), kvs.into()],
        );
        self.drop_slots(f.func, &elems);
    }

    /// Build a [`Const::Coll`] (or a nested collection) into `t`: its
    /// items into a slot array, then `rt_n_coll`.
    fn init_coll(
        &mut self,
        f: &mut FnCtx<'ctx>,
        t: PointerValue<'ctx>,
        kind: u64,
        items: &[ConstForm],
    ) {
        let (arr, elems) = self.slot_array(f, items.len());
        for (item, slot) in items.iter().zip(&elems) {
            match item {
                ConstForm::Simple(v) => self.init_meta_val(f.func, v, *slot),
                ConstForm::MetaSym(ns, name, meta) => {
                    self.init_meta_symbol(f, *slot, ns.as_deref(), name, meta);
                }
                ConstForm::Coll(k, nested) => self.init_coll(f, *slot, *k, nested),
            }
        }
        let r = self.slots_ref(f, arr, items.len());
        self.call("rt_n_coll", None, &[t.into(), self.u64c(kind), r.into()]);
        self.drop_slots(f.func, &elems);
    }

    /// Write one [`MetaVal`] into `slot`.
    fn init_meta_val(&mut self, func: FunctionValue<'ctx>, v: &MetaVal, slot: PointerValue<'ctx>) {
        match v {
            MetaVal::Inline(v) => self
                .lower_const(func, v, slot)
                .expect("inline scalars lower"),
            MetaVal::Keyword(ns, name) | MetaVal::Symbol(ns, name) => {
                let np = self.opt_str_ptr(ns.as_deref());
                let p = self.str_ptr(name);
                let h = if matches!(v, MetaVal::Keyword(..)) {
                    "rt_n_kw"
                } else {
                    "rt_n_sym"
                };
                self.call(h, None, &[slot.into(), np.into(), p.into()]);
            }
            MetaVal::Str(s) => {
                let p = self.str_ptr(s);
                self.call("rt_n_str", None, &[slot.into(), p.into()]);
            }
        }
    }

    /// A string constant pointer, or null for `None`.
    fn opt_str_ptr(&mut self, s: Option<&str>) -> PointerValue<'ctx> {
        match s {
            Some(s) => self.str_ptr(s),
            None => self.ptr.const_null(),
        }
    }

    /// No-op targets for the Linux static link's `--wrap` of crtbeginT's
    /// `.eh_frame` registration (#271): GCC 13+'s `__register_frame_info`
    /// classifies every FDE eagerly (hundreds of thousands of instructions
    /// and the whole `.eh_frame` faulted in at startup), while unwinding
    /// finds FDEs through `--eh-frame-hdr` + `dl_iterate_phdr` without it.
    /// Unreferenced (and dead-stripped) everywhere else.
    fn lower_frame_registry_wraps(&self) {
        let ptr = self.ptr;
        let register = self.module.add_function(
            "__wrap___register_frame_info",
            self.ctx
                .void_type()
                .fn_type(&[ptr.into(), ptr.into()], false),
            None,
        );
        self.builder
            .position_at_end(self.ctx.append_basic_block(register, "entry"));
        self.builder.build_return(None).expect("ret");
        let deregister = self.module.add_function(
            "__wrap___deregister_frame_info",
            ptr.fn_type(&[ptr.into()], false),
            None,
        );
        self.builder
            .position_at_end(self.ctx.append_basic_block(deregister, "entry"));
        self.builder
            .build_return(Some(&ptr.const_null()))
            .expect("ret");
    }

    /// One names text (each namespace once, then every var name) and
    /// one `clj_rt::nabi::VarRow` per var, in index order: its spans in
    /// the text and its Lite native hint (#271: the runtime validates and
    /// copies the text once, no allocation per var).
    fn declare_vars(&mut self) {
        let row_ty = self.ctx.struct_type(&[self.i32t.into(); 5], false);
        let vars = self.vars.clone();
        let mut text = String::new();
        let mut homes: Vec<(&str, u64)> = Vec::new();
        let mut rows = Vec::with_capacity(vars.len());
        for (ns, name) in &vars {
            let ns_at = match homes.iter().find(|(home, _)| *home == ns.as_str()) {
                Some(&(_, at)) => at,
                None => {
                    let at = text.len() as u64;
                    text.push_str(ns);
                    homes.push((ns, at));
                    at
                }
            };
            let at = text.len() as u64;
            text.push_str(name);
            let hint = u64::from(clj_eval::aot_boot::lite_native_hint(ns, name));
            let fields = [ns_at, ns.len() as u64, at, name.len() as u64, hint]
                .map(|v| self.i32t.const_int(v, false).into());
            rows.push(row_ty.const_named_struct(&fields));
        }
        let names = self.str_bytes(&text);
        let names_ref = self.const_slice(names, text.len() as u64);
        let table = self.const_global(&row_ty.const_array(&rows), "cljv");
        let rows_ref = self.const_slice(table, vars.len() as u64);
        self.call(
            "rt_n_declare_vars",
            None,
            &[names_ref.into(), rows_ref.into()],
        );
    }

    /// One names text, one `clj_rt::nabi::FnRow` per compiled fn, and one
    /// flat arities table, plus the constant count so `b.consts` sizes once
    /// (#271: replaces per-fn `rt_n_declare_fn` calls and allocations).
    fn declare_fns(&mut self) {
        let row_ty = self.ctx.struct_type(&[self.i32t.into(); 4], false);
        let arity_ty = self.ctx.struct_type(
            &[self.i64t.into(), self.i64t.into(), self.ptr.into()],
            false,
        );
        let fns: Vec<(String, Vec<ArityCode>)> = self
            .fns
            .iter()
            .map(|i| (i.display.clone(), i.arities.clone()))
            .collect();
        let mut text = String::new();
        let mut rows = Vec::with_capacity(fns.len());
        let mut arities = Vec::new();
        for (display, fn_arities) in &fns {
            let name_at = text.len() as u64;
            text.push_str(display);
            let arity_at = arities.len() as u64;
            for a in fn_arities {
                arities.push(arity_ty.const_named_struct(&[
                    self.i64t.const_int(a.0 as u64, false).into(),
                    self.i64t.const_int(u64::from(a.1), false).into(),
                    a.2.as_global_value().as_pointer_value().into(),
                ]));
            }
            let fields = [
                name_at,
                display.len() as u64,
                arity_at,
                fn_arities.len() as u64,
            ]
            .map(|v| self.i32t.const_int(v, false).into());
            rows.push(row_ty.const_named_struct(&fields));
        }
        let names = self.str_bytes(&text);
        let names_ref = self.const_slice(names, text.len() as u64);
        let rows_g = self.const_global(&row_ty.const_array(&rows), "cljfnr");
        let rows_ref = self.const_slice(rows_g, rows.len() as u64);
        let arities_g = self.const_global(&arity_ty.const_array(&arities), "cljfna");
        let arities_ref = self.const_slice(arities_g, arities.len() as u64);
        let n_consts = self.u64c(self.consts.len() as u64);
        self.call(
            "rt_n_declare_fns",
            None,
            &[
                names_ref.into(),
                rows_ref.into(),
                arities_ref.into(),
                n_consts,
            ],
        );
    }

    fn lower_main(&mut self, path: &str, init: FunctionValue<'ctx>, tops: &[FunctionValue<'ctx>]) {
        let ty = self
            .i32t
            .fn_type(&[self.i32t.into(), self.ptr.into()], false);
        let main = self.module.add_function("main", ty, None);
        let entry = self.ctx.append_basic_block(main, "entry");
        self.builder.position_at_end(entry);
        self.declare_vars();
        self.declare_fns();
        let top_ptrs: Vec<PointerValue> = tops
            .iter()
            .map(|t| t.as_global_value().as_pointer_value())
            .collect();
        let tops_arr = self.ptr.const_array(&top_ptrs);
        let tops_g = self.const_global(&tops_arr, "cljtops");
        let tops_ref = self.const_slice(tops_g, tops.len() as u64);
        let pp = self.str_ptr(path);
        let argc = main.get_nth_param(0).expect("argc").into_int_value();
        let argv = main.get_nth_param(1).expect("argv");
        let ty = self.slice_ty();
        let argv_ref = self.builder.build_alloca(ty, "argv").expect("alloca");
        let p0 = self
            .builder
            .build_struct_gep(ty, argv_ref, 0, "ap")
            .expect("gep");
        self.builder.build_store(p0, argv).expect("store");
        let n = self
            .builder
            .build_int_z_extend(argc, self.i64t, "argc")
            .expect("zext");
        let p1 = self
            .builder
            .build_struct_gep(ty, argv_ref, 1, "an")
            .expect("gep");
        self.builder.build_store(p1, n).expect("store");
        let code = if self.lite {
            let var_refs: Vec<(&str, &str)> = self
                .vars
                .iter()
                .map(|(ns, n)| (ns.as_str(), n.as_str()))
                .collect();
            let caps = clj_eval::aot_boot::lite_caps_for(&var_refs);
            if self.var_meta {
                self.call("rt_n_cap_var_meta", None, &[]);
            }
            for (cap, sym) in [
                (clj_eval::aot_boot::LiteCaps::IO, "rt_n_cap_io"),
                (clj_eval::aot_boot::LiteCaps::CORE, "rt_n_cap_core"),
                (clj_eval::aot_boot::LiteCaps::SEQ, "rt_n_cap_seq"),
                (clj_eval::aot_boot::LiteCaps::RE, "rt_n_cap_re"),
                (clj_eval::aot_boot::LiteCaps::HOST, "rt_n_cap_host"),
                (clj_eval::aot_boot::LiteCaps::KERNELS, "rt_n_cap_kernels"),
                (
                    clj_eval::aot_boot::LiteCaps::KERNEL_CONJDISJ,
                    "rt_n_cap_kernel_conjdisj",
                ),
                (
                    clj_eval::aot_boot::LiteCaps::KERNEL_VCONCAT,
                    "rt_n_cap_kernel_vconcat",
                ),
                (
                    clj_eval::aot_boot::LiteCaps::KERNEL_MAPVSTR,
                    "rt_n_cap_kernel_mapvstr",
                ),
                (
                    clj_eval::aot_boot::LiteCaps::KERNEL_SOMEKV,
                    "rt_n_cap_kernel_somekv",
                ),
                (
                    clj_eval::aot_boot::LiteCaps::KERNEL_KD,
                    "rt_n_cap_kernel_kd",
                ),
                (
                    clj_eval::aot_boot::LiteCaps::KERNEL_REDGW,
                    "rt_n_cap_kernel_redgw",
                ),
                (clj_eval::aot_boot::LiteCaps::STRING, "rt_n_cap_string"),
            ] {
                if caps.contains(cap) {
                    self.call(sym, None, &[]);
                }
            }
            let need_stdin = var_refs
                .iter()
                .any(|&(ns, n)| clj_eval::aot_boot::is_lite_stdin_var(ns, n));
            let stdin_flag = self.i8t.const_int(u64::from(need_stdin), false);
            self.call(
                "rt_n_main_lite",
                Some(self.i32t),
                &[
                    pp.into(),
                    argv_ref.into(),
                    init.as_global_value().as_pointer_value().into(),
                    tops_ref.into(),
                    stdin_flag.into(),
                ],
            )
            .expect("code")
        } else {
            self.call(
                "rt_n_main",
                Some(self.i32t),
                &[
                    pp.into(),
                    argv_ref.into(),
                    init.as_global_value().as_pointer_value().into(),
                    tops_ref.into(),
                ],
            )
            .expect("code")
        };
        self.builder.build_return(Some(&code)).expect("ret");
    }
}

#[derive(Clone, Copy)]
enum StaticOp {
    Parse(&'static str),
    RemUnsigned,
    CharDigit,
    MathAbs,
    MathSqrt,
    MathUnary(&'static str),
    MathBinary(&'static str),
}

/// The inline fast path of a literal `(__static* "Cls" "member" args…)`
/// call plus its tail args (`None`: the generic `__static*` invoke).
fn static_call_op(args: &[Expr]) -> Option<(StaticOp, &[Expr])> {
    let ([fqn, mem], rest) = args.split_first_chunk::<2>()?;
    let op = static_op_spec(expr_str_lit(fqn)?, expr_str_lit(mem)?, rest.len())?;
    Some((op, rest))
}

fn expr_str_lit(e: &Expr) -> Option<&str> {
    match e {
        Expr::Quote(Value::Str(s)) | Expr::Literal(Value::Str(s)) => Some(s.as_ref()),
        _ => None,
    }
}

fn static_op_spec(fqn: &str, member: &str, n_args: usize) -> Option<StaticOp> {
    const TABLE: &[(&str, &str, usize, StaticOp)] = &[
        (
            "java.lang.Long",
            "parseLong",
            1,
            StaticOp::Parse("rt_n_parse_long"),
        ),
        (
            "java.lang.Integer",
            "parseInt",
            1,
            StaticOp::Parse("rt_n_parse_int"),
        ),
        (
            "java.lang.Double",
            "parseDouble",
            1,
            StaticOp::Parse("rt_n_parse_double"),
        ),
        (
            "java.lang.Long",
            "remainderUnsigned",
            2,
            StaticOp::RemUnsigned,
        ),
        ("java.lang.Character", "digit", 2, StaticOp::CharDigit),
        ("java.lang.Math", "abs", 1, StaticOp::MathAbs),
        ("java.lang.Math", "sqrt", 1, StaticOp::MathSqrt),
        (
            "java.lang.Math",
            "exp",
            1,
            StaticOp::MathUnary("rt_n_math_exp"),
        ),
        (
            "java.lang.Math",
            "log",
            1,
            StaticOp::MathUnary("rt_n_math_log"),
        ),
        (
            "java.lang.Math",
            "log10",
            1,
            StaticOp::MathUnary("rt_n_math_log10"),
        ),
        (
            "java.lang.Math",
            "ceil",
            1,
            StaticOp::MathUnary("rt_n_math_ceil"),
        ),
        (
            "java.lang.Math",
            "floor",
            1,
            StaticOp::MathUnary("rt_n_math_floor"),
        ),
        (
            "java.lang.Math",
            "sin",
            1,
            StaticOp::MathUnary("rt_n_math_sin"),
        ),
        (
            "java.lang.Math",
            "cos",
            1,
            StaticOp::MathUnary("rt_n_math_cos"),
        ),
        (
            "java.lang.Math",
            "tan",
            1,
            StaticOp::MathUnary("rt_n_math_tan"),
        ),
        (
            "java.lang.Math",
            "asin",
            1,
            StaticOp::MathUnary("rt_n_math_asin"),
        ),
        (
            "java.lang.Math",
            "acos",
            1,
            StaticOp::MathUnary("rt_n_math_acos"),
        ),
        (
            "java.lang.Math",
            "atan",
            1,
            StaticOp::MathUnary("rt_n_math_atan"),
        ),
        (
            "java.lang.Math",
            "sinh",
            1,
            StaticOp::MathUnary("rt_n_math_sinh"),
        ),
        (
            "java.lang.Math",
            "cosh",
            1,
            StaticOp::MathUnary("rt_n_math_cosh"),
        ),
        (
            "java.lang.Math",
            "tanh",
            1,
            StaticOp::MathUnary("rt_n_math_tanh"),
        ),
        (
            "java.lang.Math",
            "cbrt",
            1,
            StaticOp::MathUnary("rt_n_math_cbrt"),
        ),
        (
            "java.lang.Math",
            "pow",
            2,
            StaticOp::MathBinary("rt_n_math_pow"),
        ),
        (
            "java.lang.Math",
            "atan2",
            2,
            StaticOp::MathBinary("rt_n_math_atan2"),
        ),
        (
            "java.lang.Math",
            "hypot",
            2,
            StaticOp::MathBinary("rt_n_math_hypot"),
        ),
    ];
    TABLE
        .iter()
        .find(|&&(c, m, n, _)| c == fqn && m == member && n == n_args)
        .map(|r| r.3)
}

/// The `FastArith` op a direct call inlines (`inc`/`dec` take one
/// arg, binary/variadic ops fold up to 8 args).
fn fast_op(fast: clj_eval::ext::FastArith, n: usize) -> Option<clj_eval::ext::FastArith> {
    use clj_eval::ext::FastArith;
    match (fast, n) {
        (FastArith::Inc | FastArith::Dec, 1) => Some(fast),
        (FastArith::None | FastArith::Inc | FastArith::Dec, _) => None,
        (other, 2..=8) => Some(other),
        _ => None,
    }
}

/// A value with a direct constant builder (`None`: the reader
/// fallback).
/// `v`'s printed form, checked to read back equal (the
/// `rt_n_read` constant path).
fn readable_text(v: &Value) -> Result<String, Unsupported> {
    let text = native_abi::print_constant(v);
    match native_abi::read_constant(&text) {
        Ok(back) if back == *v => Ok(text),
        _ => Err(Unsupported(format!(
            "constant without a readable form: {text}"
        ))),
    }
}

fn scalar_const(v: &Value) -> Option<Const> {
    Some(match v {
        Value::Str(s) => Const::Str(s.to_string()),
        Value::Keyword(k) => Const::Keyword(k.namespace().map(str::to_owned), k.name().to_owned()),
        Value::Symbol(s) if s.meta().is_none() => {
            Const::Symbol(s.namespace().map(str::to_owned), s.name().to_owned())
        }
        _ => return host_const(v),
    })
}

/// A symbol whose metadata maps keywords to simple values, built
/// without the reader (#271; `None`: anything else).
fn meta_symbol_const(v: &Value) -> Option<Const> {
    let Value::Symbol(s) = v else {
        return None;
    };
    let mut meta = Vec::new();
    for (k, val) in s.meta()?.iter() {
        let key = matches!(k, Value::Keyword(_)).then(|| meta_val(k))??;
        meta.push((key, meta_val(val)?));
    }
    Some(Const::MetaSymbol {
        ns: s.namespace().map(str::to_owned),
        name: s.name().to_owned(),
        meta,
    })
}

/// A metadata-free collection of simple forms as a [`Const::Coll`],
/// kept only when building it prints exactly as `v` does (#271).
fn coll_const(v: &Value) -> Option<Const> {
    let mut budget = COLL_FORMS_MAX;
    let (kind, items) = coll_parts(v, &mut budget)?;
    let built =
        clj_eval::native_abi::const_coll(kind, &items.iter().map(form_value).collect::<Vec<_>>());
    let same = native_abi::print_constant(&built) == native_abi::print_constant(v);
    same.then_some(Const::Coll(kind, items))
}

/// `v`'s [`ConstForm`] collection kind and items (within `budget` forms).
fn coll_parts(v: &Value, budget: &mut usize) -> Option<(u64, Vec<ConstForm>)> {
    let (kind, items) = coll_items(v)?;
    *budget = budget.checked_sub(items.len() + 1)?;
    let forms = items
        .iter()
        .map(|item| item_form(item, budget))
        .collect::<Option<_>>()?;
    Some((kind, forms))
}

/// A metadata-free unsorted collection's kind (`rt_n_coll`'s code) and
/// items (a map's keys and values interleaved).
fn coll_items(v: &Value) -> Option<(u64, Vec<Value>)> {
    Some(match v {
        Value::List(l) if l.meta().is_none() => (0, l.iter().cloned().collect()),
        Value::Vector(x) if x.meta().is_none() => (1, x.iter().collect()),
        Value::Map(m) if m.meta().is_none() && !m.is_sorted() => (
            2,
            m.iter()
                .flat_map(|(k, val)| [k.clone(), val.clone()])
                .collect(),
        ),
        Value::Set(s) if s.meta().is_none() && !s.is_sorted() => (3, s.iter().cloned().collect()),
        _ => return None,
    })
}

/// One collection item as a [`ConstForm`].
fn item_form(v: &Value, budget: &mut usize) -> Option<ConstForm> {
    if let Some(item) = meta_val(v) {
        return Some(ConstForm::Simple(item));
    }
    if let Some(Const::MetaSymbol { ns, name, meta }) = meta_symbol_const(v) {
        return Some(ConstForm::MetaSym(ns, name, meta));
    }
    coll_parts(v, budget).map(|(kind, items)| ConstForm::Coll(kind, items))
}

/// The value a [`ConstForm`] builds (the compiler-side twin of the
/// constant init, for [`coll_const`]'s check).
fn form_value(form: &ConstForm) -> Value {
    match form {
        ConstForm::Simple(v) => meta_val_value(v),
        ConstForm::MetaSym(ns, name, meta) => {
            let kvs: Vec<Value> = meta
                .iter()
                .flat_map(|(k, v)| [meta_val_value(k), meta_val_value(v)])
                .collect();
            native_abi::meta_symbol(ns.as_deref(), name, &kvs)
        }
        ConstForm::Coll(kind, items) => {
            native_abi::const_coll(*kind, &items.iter().map(form_value).collect::<Vec<_>>())
        }
    }
}

/// The value a [`MetaVal`] builds.
fn meta_val_value(v: &MetaVal) -> Value {
    match v {
        MetaVal::Inline(v) => v.clone(),
        MetaVal::Keyword(ns, name) => Value::Keyword(clj_value::Keyword::new(ns.as_deref(), name)),
        MetaVal::Symbol(ns, name) => Value::Symbol(Symbol::new(ns.as_deref(), name)),
        MetaVal::Str(s) => Value::Str(std::sync::Arc::from(s.as_str())),
    }
}

/// Host-derived constants rebuilt by name at startup (regexes,
/// classes, folded static fields).
fn host_const(v: &Value) -> Option<Const> {
    match v {
        Value::Regex(p) => Some(Const::Regex(p.to_string())),
        Value::Class(_) => Some(Const::Class(
            native_abi::class_name_of(v).unwrap_or_default(),
        )),
        other => native_abi::static_field_origin(other)
            .map(|(class, field)| Const::StaticField(class.to_owned(), field.to_owned())),
    }
}

/// Whether an arity body `recur`s to the arity itself (a `recur` outside
/// any nested `loop` or `fn`, which have their own targets).
fn self_recurs(body: &[Expr]) -> bool {
    fn walk(e: &Expr) -> bool {
        match e {
            Expr::Recur(_) => true,
            Expr::Loop { bindings, .. } => bindings.iter().any(|(_, init)| walk(init)),
            Expr::Fn(_) => false,
            _ => {
                let mut found = false;
                for_each_child(e, &mut |c| found = found || walk(c));
                found
            }
        }
    }
    body.iter().any(walk)
}

/// Whether a direct call has an owned-args entry that can reuse moved
/// (`Arc::strong_count == 1`) collections or release consumed inputs early.
/// Which eager traversal a [`HofLoop`] runs: a `doseq` (`dorun` of a
/// `map`), a vector build (`mapv`, `vec` / `into []` of a `map`), or a
/// `reduce`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum HofKind {
    Each,
    Collect,
    FilterCollect,
    CountFilter,
    Some,
    Every,
    Sum,
    Reduce,
}

/// A core traversal over a literal `fn` that a compiled loop can run
/// inline (#271 Slice 4c/5g/5h), with the calls the general path makes: the
/// inner one (`map`, `mapv`, `filter`, `filterv`, `some`, `every?`, or `reduce`)
/// and, for `dorun` / `vec` / `into []` / `count` / `reduce +`, the outer one.
pub(super) struct HofLoop<'a> {
    pub(super) kind: HofKind,
    fun: &'a FunExpr,
    pub(super) arity: &'a Arity,
    /// The `clojure.core` fn the traversal names when [`fun`](Self::fun)
    /// is its eta expansion (#271): the general path passes it as is.
    eta: Option<&'a Expr>,
    pub(super) init: Option<&'a Expr>,
    coll: &'a Expr,
    pub(super) coll2: Option<&'a Expr>,
    inner: &'a clj_eval::expr::DirectCall,
    outer: Option<(&'a clj_eval::expr::DirectCall, Option<&'a Expr>)>,
}

/// A compiled loop's runtime state: the accumulator and collection
/// slots, the [`rt_n_iter_plan`] kind, and the plan's count, start, step.
pub(super) struct LoopState<'ctx> {
    acc: PointerValue<'ctx>,
    pub(super) coll: PointerValue<'ctx>,
    pub(super) kind: IntValue<'ctx>,
    pub(super) n: IntValue<'ctx>,
    pub(super) start: IntValue<'ctx>,
    pub(super) step: IntValue<'ctx>,
}

/// `(range a0 [a1 [a2]])` as a direct `clojure.core` call a fused loop
/// classifies by its long bounds without building the range value
/// (#271 Slice 5l): 1-3 arguments (arity 0 is the infinite range; the
/// general path materializes the call over the lowered arg slots).
fn range_plan_call(e: &Expr) -> Option<&clj_eval::expr::DirectCall> {
    let Expr::DirectNative(c) = e else {
        return None;
    };
    (c.var.sym.namespace() == Some("clojure.core")
        && c.var.sym.name() == "range"
        && matches!(c.args.len(), 1..=3))
    .then_some(c)
}

fn reverse_scale_add_call(args: &[Expr], base: usize) -> Option<(f64, usize, &Expr)> {
    let [
        Expr::Fn(fun),
        Expr::Literal(Value::Double(initial)),
        reversed,
    ] = args
    else {
        return None;
    };
    let Some(("reverse", [source])) = core_call(reversed) else {
        return None;
    };
    let [arity] = fun.arities.as_ref() else {
        return None;
    };
    if arity.rest.is_some()
        || !matches!(
            arity.fixed.as_slice(),
            [Pattern::Symbol(_), Pattern::Symbol(_)]
        )
    {
        return None;
    }
    let [body] = arity.body.as_slice() else {
        return None;
    };
    let Some(("+", [product, Expr::Local(item)])) = core_call(body) else {
        return None;
    };
    let Some(("*", [Expr::Local(acc), Expr::Local(factor)])) = core_call(product) else {
        return None;
    };
    (*acc == base && *item == base + 1 && *factor < base).then_some((*initial, *factor, source))
}

/// A fused-loop collection that came from a [`range_plan_call`]: the
/// lowered argument slots (classification reads them in place; the
/// general path moves them into the range call).
struct RangeSrc<'a, 'ctx> {
    call: &'a clj_eval::expr::DirectCall,
    args: Vec<PointerValue<'ctx>>,
}

/// Whether a sort-by keyfn literal is safe to call once per item
/// instead of per comparison: a single-symbol-param arity whose body
/// is observably pure (#277; mirrors the interpreter fallback, which
/// finds the same arity through `fixed_target`).
fn sort_keyfn_pure(fun: &FunExpr) -> bool {
    fun.arities
        .iter()
        .find(|a| matches!(a.fixed.as_slice(), [Pattern::Symbol(_)]) && a.rest.is_none())
        .is_some_and(|a| clj_eval::seqs::is_pure_sort_key(&a.body))
}

fn is_direct_moving(
    f: &FnCtx<'_>,
    call: &clj_eval::expr::DirectCall,
    core_name: Option<&str>,
) -> bool {
    let n = call.args.len();
    // `(next s)` of a local read again later: a copy would share the seq
    // anyway, so the in-place step could never apply; the borrowing call
    // skips the copy and its drop (#271 Slice 6i). (`rest`'s general
    // native costs more than the owned step's copy.)
    let shared_step = core_name == Some("next")
        && matches!(call.args.as_slice(), [a @ Expr::Local(_)] if !is_move(f, a));
    (!shared_step
        && core_name
            .and_then(|cname| native_abi::own_op(cname, n))
            .is_some())
        || matches!(
            (core_name, call.args.as_slice()),
            (Some("swap!"), [_, fe, Expr::VecLit(ks, None), _])
                if ks.len() == 2 && is_core_global(fe, "assoc-in")
        )
        || (is_owned_move_op(call.var.sym.namespace(), call.var.sym.name(), n)
            && call.args.iter().any(|a| is_move(f, a) || is_temporary(a)))
}

fn is_core_global(e: &Expr, name: &str) -> bool {
    matches!(e, Expr::Global(v) if v.sym.namespace() == Some("clojure.core") && v.sym.name() == name)
}

struct PairLinearMatrixUpdate<'a> {
    column1: &'a Expr,
    column2: &'a Expr,
    coefficients: [PairCoefficient; 4],
    subtract: [bool; 2],
}

/// A validated pair-linear coefficient: a literal `Double`, or a stable local
/// below the fn's base.
#[derive(Clone, Copy)]
enum PairCoefficient {
    Literal(f64),
    Local(usize),
}

/// Where a fused pair-linear reduce writes its result.
struct PairLinearTarget<'ctx> {
    acc: PointerValue<'ctx>,
    dest: PointerValue<'ctx>,
    done: BasicBlock<'ctx>,
}

/// One fused paired `assoc-in`: its two `(value, paired Double form)`
/// operands, the slot array that holds the matrix and boxed keys, the key
/// indexes and the join block.
struct PairAssoc<'e, 'ctx, 'p> {
    values: [(&'e Expr, &'e PairDouble); 2],
    dest: PointerValue<'ctx>,
    pair_arr: PointerValue<'ctx>,
    pair_slots: &'p [PointerValue<'ctx>],
    indices: [IntValue<'ctx>; 3],
    done: BasicBlock<'ctx>,
}

/// Whether a reduce has the pair-linear shape: a plain `reduce` over one
/// `range` with a two-symbol fn, no second collection and no rest arguments.
fn pair_linear_reduce_shape(hl: &HofLoop<'_>) -> bool {
    hl.kind == HofKind::Reduce
        && hl.init.is_some()
        && hl.coll2.is_none()
        && hl.outer.is_none()
        && range_plan_call(hl.coll).is_some()
        && hl.arity.rest.is_none()
        && matches!(
            hl.arity.fixed.as_slice(),
            [Pattern::Symbol(_), Pattern::Symbol(_)]
        )
}

/// The two `get-in` reads of a pair-linear reduce, as `[matrix row column1
/// column2]`, when they read the matrix and row bound at `base` and `base + 1`.
fn pair_linear_reads(bindings: &[(Pattern, Expr)], base: usize) -> Option<[&Expr; 4]> {
    if bindings.len() != 2
        || !matches!(bindings[0].0, Pattern::Symbol(_))
        || !matches!(bindings[1].0, Pattern::Symbol(_))
    {
        return None;
    }
    let [matrix, row, column1, column2] = get_in2_pair_syntax(&bindings[0].1, &bindings[1].1)?;
    (matches!(matrix, Expr::Local(i) if *i == base)
        && matches!(row, Expr::Local(i) if *i == base + 1))
    .then_some([matrix, row, column1, column2])
}

/// Whether a pair-linear write `[matrix row column1 column2]` updates the same
/// matrix, row and columns that the reads used.
fn pair_linear_write_matches(write: [&Expr; 4], base: usize, reads: [&Expr; 3]) -> bool {
    let [assoc_matrix, assoc_row, column1, column2] = write;
    let [row, read_column1, read_column2] = reads;
    matches!(assoc_matrix, Expr::Local(i) if *i == base)
        && same_stable_pair_expr(row, assoc_row)
        && same_stable_pair_expr(read_column1, column1)
        && same_stable_pair_expr(read_column2, column2)
}

fn pair_linear_matrix_transform<'a>(
    f: &FnCtx<'_>,
    hl: &HofLoop<'a>,
    base: usize,
) -> Option<PairLinearMatrixUpdate<'a>> {
    if !pair_linear_reduce_shape(hl) {
        return None;
    }

    let [Expr::Let { bindings, body }] = hl.arity.body.as_slice() else {
        return None;
    };
    let [_, row, read_column1, read_column2] = pair_linear_reads(bindings, base)?;

    let [Expr::DirectNative(assoc)] = body.as_slice() else {
        return None;
    };
    let [assoc_matrix, assoc_row, column1, value1, column2, value2] = assoc_in2_pair_syntax(assoc)?;
    if !pair_linear_write_matches(
        [assoc_matrix, assoc_row, column1, column2],
        base,
        [row, read_column1, read_column2],
    ) {
        return None;
    }

    let cell1 = base + 2;
    let cell2 = base + 3;
    let (value1_coefficients, subtract1) = pair_linear_double_value(value1, cell1, cell2)?;
    let (value2_coefficients, subtract2) = pair_linear_double_value(value2, cell1, cell2)?;
    let coefficient = |e: &Expr| pair_linear_coefficient(f, e, base);
    Some(PairLinearMatrixUpdate {
        column1,
        column2,
        coefficients: [
            coefficient(value1_coefficients[0])?,
            coefficient(value1_coefficients[1])?,
            coefficient(value2_coefficients[0])?,
            coefficient(value2_coefficients[1])?,
        ],
        subtract: [subtract1, subtract2],
    })
}

/// One `(* cell coefficient)` factor of a pair-linear value: the cell it
/// scales (`cell1` or `cell2`) and its coefficient.
fn pair_linear_product(expr: &Expr, cell1: usize, cell2: usize) -> Option<(usize, &Expr)> {
    let is_cell = |index: usize| index == cell1 || index == cell2;
    let ("*", [left, right]) = core_call(expr)? else {
        return None;
    };
    let (index, coefficient) = match (left, right) {
        (Expr::Local(index), coefficient) if is_cell(*index) => (*index, coefficient),
        (coefficient, Expr::Local(index)) if is_cell(*index) => (*index, coefficient),
        _ => return None,
    };
    if matches!(coefficient, Expr::Local(i) if is_cell(*i)) {
        return None;
    }
    Some((index, coefficient))
}

fn pair_linear_double_value(expr: &Expr, cell1: usize, cell2: usize) -> Option<([&Expr; 2], bool)> {
    let (operator, terms) = core_call(expr)?;
    let [left, right] = terms else {
        return None;
    };
    let subtract = match operator {
        "+" => false,
        "-" => true,
        _ => return None,
    };
    let (left_cell, left_coefficient) = pair_linear_product(left, cell1, cell2)?;
    let (right_cell, right_coefficient) = pair_linear_product(right, cell1, cell2)?;
    match (left_cell, right_cell) {
        (a, b) if a == cell1 && b == cell2 => {
            Some(([left_coefficient, right_coefficient], subtract))
        }
        (a, b) if a == cell2 && b == cell1 => {
            Some(([right_coefficient, left_coefficient], subtract))
        }
        _ => None,
    }
}

/// A paired `Double` value, validated from the syntax once. Lowering matches
/// it exhaustively, so no fallback arm is needed.
enum PairDouble {
    Literal(f64),
    Local(usize),
    Unary(PairUnary, Box<PairDouble>),
    Fold(PairFold, Box<PairDouble>, Vec<PairDouble>),
}

/// The unary paired `Double` operators: `inc`, `dec`, one-argument `-` and `/`.
#[derive(Clone, Copy)]
enum PairUnary {
    Inc,
    Dec,
    Neg,
    Recip,
}

/// The left-folded paired `Double` operators over two or more operands (or
/// one, for `+` and `*`).
#[derive(Clone, Copy)]
enum PairFold {
    Add,
    Sub,
    Mul,
    Div,
}

/// The paired `Double` shape of a `clojure.core` call with `arity` arguments.
enum PairCall {
    Unary(PairUnary),
    Fold(PairFold),
}

fn pair_call(name: &str, arity: usize) -> Option<PairCall> {
    match (name, arity) {
        ("inc", 1) => Some(PairCall::Unary(PairUnary::Inc)),
        ("dec", 1) => Some(PairCall::Unary(PairUnary::Dec)),
        ("-", 1) => Some(PairCall::Unary(PairUnary::Neg)),
        ("/", 1) => Some(PairCall::Unary(PairUnary::Recip)),
        ("+", 1..) => Some(PairCall::Fold(PairFold::Add)),
        ("*", 1..) => Some(PairCall::Fold(PairFold::Mul)),
        ("-", 2..) => Some(PairCall::Fold(PairFold::Sub)),
        ("/", 2..) => Some(PairCall::Fold(PairFold::Div)),
        _ => None,
    }
}

/// The paired `Double` form of `e`, or `None` when it must be boxed. Literal
/// `Double`s, locals and the arithmetic in [`pair_call`] qualify.
fn pair_double_tree(e: &Expr) -> Option<PairDouble> {
    match e {
        Expr::Literal(Value::Double(value)) | Expr::Quote(Value::Double(value)) => {
            Some(PairDouble::Literal(*value))
        }
        Expr::Local(index) => Some(PairDouble::Local(*index)),
        Expr::DirectNative(call) if call.var.sym.namespace() == Some("clojure.core") => {
            let shape = pair_call(call.var.sym.name(), call.args.len())?;
            let mut args = call
                .args
                .iter()
                .map(pair_double_tree)
                .collect::<Option<Vec<_>>>()?
                .into_iter();
            let first = Box::new(args.next()?);
            Some(match shape {
                PairCall::Unary(op) => PairDouble::Unary(op, first),
                PairCall::Fold(op) => PairDouble::Fold(op, first, args.collect()),
            })
        }
        _ => None,
    }
}

/// Whether a pair-linear key (a row or column index) is a literal or a
/// stable local below `base`.
fn pair_linear_key_supported(f: &FnCtx<'_>, e: &Expr, base: usize) -> bool {
    match e {
        Expr::Literal(Value::Int(_)) | Expr::Quote(Value::Int(_)) => true,
        Expr::Local(i) => *i < base && is_stable_pair_local(f, e),
        _ => false,
    }
}

/// The validated pair-linear coefficient for `e`: a literal `Double`, or a
/// stable local below `base`.
fn pair_linear_coefficient(f: &FnCtx<'_>, e: &Expr, base: usize) -> Option<PairCoefficient> {
    match e {
        Expr::Literal(Value::Double(value)) | Expr::Quote(Value::Double(value)) => {
            Some(PairCoefficient::Literal(*value))
        }
        Expr::Local(i) if *i < base && is_stable_pair_local(f, e) => {
            Some(PairCoefficient::Local(*i))
        }
        _ => None,
    }
}

fn get_in2_pair_syntax<'a>(first: &'a Expr, second: &'a Expr) -> Option<[&'a Expr; 4]> {
    let (Expr::DirectNative(first), Expr::DirectNative(second)) = (first, second) else {
        return None;
    };
    if first.var.id != second.var.id
        || first.var.sym.namespace() != Some("clojure.core")
        || first.var.sym.name() != "get-in"
    {
        return None;
    }
    let [m1, Expr::VecLit(path1, None)] = first.args.as_slice() else {
        return None;
    };
    let [m2, Expr::VecLit(path2, None)] = second.args.as_slice() else {
        return None;
    };
    let [row1, col1] = path1.as_slice() else {
        return None;
    };
    let [row2, col2] = path2.as_slice() else {
        return None;
    };
    (matches!((m1, m2), (Expr::Local(a), Expr::Local(b)) if a == b)
        && same_stable_pair_expr(row1, row2))
    .then_some([m1, row1, col1, col2])
}

fn assoc_in2_pair_syntax(call: &clj_eval::expr::DirectCall) -> Option<[&Expr; 6]> {
    if call.var.sym.namespace() != Some("clojure.core") || call.var.sym.name() != "assoc-in" {
        return None;
    }
    let [Expr::DirectNative(inner), Expr::VecLit(path2, None), value2] = call.args.as_slice()
    else {
        return None;
    };
    if inner.var.id != call.var.id
        || inner.var.sym.namespace() != Some("clojure.core")
        || inner.var.sym.name() != "assoc-in"
    {
        return None;
    }
    let [coll, Expr::VecLit(path1, None), value1] = inner.args.as_slice() else {
        return None;
    };
    let [row1, column1] = path1.as_slice() else {
        return None;
    };
    let [row2, column2] = path2.as_slice() else {
        return None;
    };
    (same_stable_pair_expr(row1, row2)).then_some([coll, row1, column1, value1, column2, value2])
}

fn assoc_in2_pair_args<'a>(
    f: &FnCtx<'_>,
    call: &'a clj_eval::expr::DirectCall,
    core_name: Option<&str>,
) -> Option<[&'a Expr; 6]> {
    if core_name != Some("assoc-in") {
        return None;
    }
    let [coll, row1, column1, value1, column2, value2] = assoc_in2_pair_syntax(call)?;
    ([row1, column1, column2]
        .into_iter()
        .all(|e| is_stable_pair_key(f, e))
        && is_pure_assoc_pair_value(f, value1)
        && is_pure_assoc_pair_value(f, value2))
    .then_some([coll, row1, column1, value1, column2, value2])
}

fn get_in2_pair_args<'a>(
    f: &FnCtx<'_>,
    first: &'a Expr,
    second: &'a Expr,
) -> Option<[&'a Expr; 4]> {
    let [matrix, row, col1, col2] = get_in2_pair_syntax(first, second)?;
    (is_stable_pair_local(f, matrix)
        && [row, col1, col2]
            .into_iter()
            .all(|e| is_stable_pair_key(f, e)))
    .then_some([matrix, row, col1, col2])
}

fn same_stable_pair_expr(a: &Expr, b: &Expr) -> bool {
    match (a, b) {
        (Expr::Local(a), Expr::Local(b)) => a == b,
        (Expr::Literal(Value::Int(a)), Expr::Literal(Value::Int(b))) => a == b,
        (Expr::Quote(a), Expr::Quote(b)) => a == b,
        _ => false,
    }
}

fn is_stable_pair_key(f: &FnCtx<'_>, e: &Expr) -> bool {
    is_stable_pair_local(f, e) || matches!(e, Expr::Literal(_) | Expr::Quote(_))
}

fn is_stable_pair_local(f: &FnCtx<'_>, e: &Expr) -> bool {
    matches!(
        e,
        Expr::Local(i)
            if matches!(
                f.env.get(*i),
                Some(Some(LocalRef::Slot(_) | LocalRef::Captured(_)))
            )
    )
}

/// Values may be moved across the unobservable intermediate update only
/// for locals/literals and direct, side-effect-free core arithmetic.
fn is_pure_assoc_pair_value(f: &FnCtx<'_>, e: &Expr) -> bool {
    match e {
        Expr::Literal(_) | Expr::Quote(_) => true,
        Expr::Local(_) => is_stable_pair_local(f, e),
        Expr::DirectNative(call)
            if call.var.sym.namespace() == Some("clojure.core")
                && matches!(call.var.sym.name(), "+" | "-" | "*" | "/" | "inc" | "dec") =>
        {
            call.args.iter().all(|arg| is_pure_assoc_pair_value(f, arg))
        }
        _ => false,
    }
}

#[allow(clippy::type_complexity)]
fn dot_product_call(
    call: &clj_eval::expr::DirectCall,
) -> Option<(
    &Expr,
    &Expr,
    &clj_eval::expr::DirectCall,
    &Expr,
    &Expr,
    &Expr,
)> {
    let [plus, init, Expr::DirectNative(m)] = call.args.as_slice() else {
        return None;
    };
    if !is_core_global(plus, "+")
        || m.var.sym.namespace() != Some("clojure.core")
        || m.var.sym.name() != "map"
    {
        return None;
    }
    let [star, c1, c2] = m.args.as_slice() else {
        return None;
    };
    is_core_global(star, "*").then_some((plus, init, m, star, c1, c2))
}

struct PrintJoin<'a> {
    join: &'a clj_eval::expr::DirectCall,
    str_call: Option<(&'a clj_eval::expr::DirectCall, &'a Expr)>,
    sep: &'a Expr,
    coll: &'a Expr,
    flags: u8,
}

fn is_str_join(e: &Expr) -> Option<(&clj_eval::expr::DirectCall, &Expr, &Expr)> {
    let Expr::DirectNative(j) = e else {
        return None;
    };
    if j.var.sym.namespace() != Some("clojure.string") || j.var.sym.name() != "join" {
        return None;
    }
    let [sep, coll] = j.args.as_slice() else {
        return None;
    };
    Some((j, sep, coll))
}

fn print_str_join_nl(arg: &Expr) -> Option<PrintJoin<'_>> {
    let Expr::DirectNative(s) = arg else {
        return None;
    };
    if s.var.sym.namespace() != Some("clojure.core") || s.var.sym.name() != "str" {
        return None;
    }
    let [inner, nl @ Expr::Literal(Value::Str(nl_s))] = s.args.as_slice() else {
        return None;
    };
    if nl_s.as_ref() != "\n" {
        return None;
    }
    let (join, sep, coll) = is_str_join(inner)?;
    Some(PrintJoin {
        join,
        str_call: Some((s, nl)),
        sep,
        coll,
        flags: 1,
    })
}

fn print_join_call(call: &clj_eval::expr::DirectCall) -> Option<PrintJoin<'_>> {
    let [arg] = call.args.as_slice() else {
        return None;
    };
    let name = call.var.sym.name();
    if let Some((join, sep, coll)) = is_str_join(arg) {
        return Some(PrintJoin {
            join,
            str_call: None,
            sep,
            coll,
            flags: if name == "println" { 3 } else { 0 },
        });
    }
    (name == "print").then(|| print_str_join_nl(arg)).flatten()
}

fn unwrap_single_do(e: &Expr) -> &Expr {
    match e {
        Expr::Do(xs) if xs.len() == 1 => &xs[0],
        _ => e,
    }
}

/// Match `(and (string? tok) (re-matches #"<pat>" tok))` returning `(tok, pat)`.
fn match_str_re_matches_and(test: &Expr) -> Option<(usize, &str)> {
    let Expr::Let { bindings, body } = test else {
        return None;
    };
    let [(Pattern::Symbol(_), a)] = bindings.as_slice() else {
        return None;
    };
    let [Expr::If { test, then: b, els }] = body.as_slice() else {
        return None;
    };
    let (Expr::Local(g1), Expr::Local(g2)) = (test.as_ref(), els.as_ref()) else {
        return None;
    };
    if g1 != g2 {
        return None;
    }
    let ("string?", [Expr::Local(tok)]) = core_call(a)? else {
        return None;
    };
    let ("re-matches", [Expr::Literal(Value::Regex(pat)), Expr::Local(tok2)]) = core_call(b)?
    else {
        return None;
    };
    (tok == tok2 && tok != g1).then_some((*tok, pat.as_ref()))
}

/// Match `(if (and (string? tok) (re-matches #"<pat>" tok)) (parse-long tok) els)`
/// returning `(tok, mode)` (`4` `[+-]?[0-9]+` with nil `els`, `7` `-?[0-9]+` with
/// nil `els`, `5` `[+-]?[0-9]{1,18}` with any `els`).
fn parse_ascii_long_if(test: &Expr, then: &Expr, els: &Expr) -> Option<(usize, u8)> {
    let (tok, pat) = match_str_re_matches_and(test)?;
    let ("parse-long", [Expr::Local(tok3)]) = core_call(unwrap_single_do(then))? else {
        return None;
    };
    if *tok3 != tok {
        return None;
    }
    let nil_els = matches!(els, Expr::Literal(Value::Nil));
    match pat {
        "[+-]?[0-9]+" if nil_els => Some((tok, 4)),
        "-?[0-9]+" if nil_els => Some((tok, 7)),
        "[+-]?[0-9]{1,18}" => Some((tok, 5)),
        _ => None,
    }
}

fn parse_static_num_arity(body: &Expr, base: usize) -> Option<u8> {
    let Expr::Invoke { head, args, .. } = body else {
        return None;
    };
    if !is_core_global(head, "__static*") {
        return None;
    }
    match static_call_op(args)? {
        (StaticOp::Parse("rt_n_parse_long"), [Expr::Local(i)]) if *i == base => Some(0),
        (StaticOp::Parse("rt_n_parse_int"), [Expr::Local(i)]) if *i == base => Some(1),
        (StaticOp::Parse("rt_n_parse_double"), [Expr::Local(i)]) if *i == base => Some(2),
        _ => None,
    }
}

fn parse_num_arity(arity: &Arity, base: usize) -> Option<u8> {
    // The probe reads local `base` as the whole item: a symbol param.
    let ([Pattern::Symbol(_)], [body]) = (&arity.fixed[..], arity.body.as_slice()) else {
        return None;
    };
    if let Expr::If { test, then, els } = body
        && let Some((tok, mode)) = parse_ascii_long_if(test, then, els)
        && tok == base
    {
        return match mode {
            4 => Some(3),
            7 => Some(6),
            _ => None,
        };
    }
    parse_static_num_arity(body, base)
}

/// A traversal's per-item `fn`: a literal `fn`'s one arity, or the eta
/// expansion of a `clojure.core` fn passed by name (#271).
#[derive(Clone, Copy)]
struct LoopFn<'a> {
    fun: &'a FunExpr,
    arity: &'a Arity,
    eta: Option<&'a Expr>,
}

/// How a runtime ABI fn takes one param, by its Rust type (#271 Slice 6f).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AbiParam {
    /// `&T` / `Option<&T>`.
    Shared,
    /// `&mut T` / `Option<&mut T>`.
    Exclusive,
    /// A scalar, or a raw or fn pointer.
    Plain,
}

/// Every runtime ABI fn's params by name, parsed once from the runtime's
/// own source so the declarations follow its signatures.
fn runtime_abi() -> &'static HashMap<String, Vec<AbiParam>> {
    static ABI: std::sync::OnceLock<HashMap<String, Vec<AbiParam>>> = std::sync::OnceLock::new();
    ABI.get_or_init(|| parse_abi(include_str!("../../clj-rt/src/nabi.rs")))
}

/// The `extern "C" fn name(params…)` signatures in `src`.
fn parse_abi(src: &str) -> HashMap<String, Vec<AbiParam>> {
    src.split("extern \"C\" fn ")
        .skip(1)
        .filter_map(|sig| {
            let (name, rest) = sig.split_once('(')?;
            let params = top_level(rest, ')').next()?;
            let kinds = top_level(params, ',')
                .filter(|p| !p.trim().is_empty())
                .map(abi_param)
                .collect();
            Some((name.trim().to_owned(), kinds))
        })
        .collect()
}

/// `text` cut at each `sep` outside brackets.
fn top_level(text: &str, sep: char) -> impl Iterator<Item = &str> {
    let mut depth = 0i32;
    text.split(move |c: char| {
        depth += i32::from(matches!(c, '(' | '<' | '[')) - i32::from(matches!(c, ')' | '>' | ']'));
        depth < 0 || (depth == 0 && c == sep)
    })
}

/// A `name: Type` param's [`AbiParam`].
fn abi_param(param: &str) -> AbiParam {
    let ty = param.split_once(':').map_or("", |(_, ty)| ty.trim());
    let ty = ty.strip_prefix("Option<").unwrap_or(ty);
    if ty.starts_with("&mut") {
        AbiParam::Exclusive
    } else if ty.starts_with('&') {
        AbiParam::Shared
    } else {
        AbiParam::Plain
    }
}

/// The one-arity `fn` of `n` params (`eta0`…) whose body is `body`, kept for
/// the whole build (a loop borrows its arity as it does a literal `fn`'s).
fn eta_wrap(display: String, n: usize, body: Expr) -> &'static FunExpr {
    let arity = Arity {
        fixed: (0..n).map(|i| Pattern::Symbol(format!("eta{i}"))).collect(),
        rest: None,
        body: vec![body],
    };
    Box::leak(Box::new(FunExpr {
        display,
        arities: std::sync::Arc::from(vec![arity]),
    }))
}

/// Resolves a traversal's fn argument to its [`LoopFn`] at one param base.
struct LoopFns<'r, 'ctx> {
    lowerer: &'r Lowerer<'ctx>,
    base: usize,
    span: clj_reader::Span,
}

impl LoopFns<'_, '_> {
    /// `fe` taking `params` args per item: a literal `fn`, or a fn by name
    /// ([`Lowerer::named_fn`]).
    fn of<'a>(&self, fe: &'a Expr, params: usize) -> Option<LoopFn<'a>> {
        // Params may destructure: each binds per item like a `let`.
        if let Some((fun, arity)) = fixed_inline_fn(fe, params) {
            return Some(LoopFn {
                fun,
                arity,
                eta: None,
            });
        }
        let fun = self.lowerer.named_fn(fe, params, self.base, self.span)?;
        Some(LoopFn {
            fun,
            arity: &fun.arities[0],
            eta: Some(fe),
        })
    }

    /// The identity `fn` `(fn [x] x)` the items of `(reduce + xs)` fold
    /// through as a sum (#271), standing for `plus` on the general path.
    fn identity<'a>(&self, plus: &'a Expr) -> Option<LoopFn<'a>> {
        let fun = self.lowerer.eta_fn("", 1, self.base, self.span)?;
        Some(LoopFn {
            fun,
            arity: &fun.arities[0],
            eta: Some(plus),
        })
    }
}

/// `call` as a [`HofLoop`]: `(mapv F xs [ys])`, `(filterv F xs)`, `(some F xs)`,
/// `(every? F xs)`, `(reduce F [init] xs)`, `(reduce + [init] (map F xs [ys]))`,
/// `(dorun (map F xs [ys]))`, `(vec (map|filter F xs [ys]))`,
/// `(into [] (map|filter F xs [ys]))`, or `(count (filter|filterv F xs))`,
/// all `clojure.core`, with `F` a literal `fn` or a `clojure.core` fn by name.
fn hof_loop<'a>(
    call: &'a clj_eval::expr::DirectCall,
    fns: &LoopFns<'_, '_>,
) -> Option<HofLoop<'a>> {
    let one = |kind, fe, coll, coll2| one_hof_loop(call, kind, fe, None, coll, coll2, fns);
    match (call.var.sym.name(), call.args.as_slice()) {
        ("mapv", [fe, coll]) => one(HofKind::Collect, fe, coll, None),
        ("mapv", [fe, c1, c2]) => one(HofKind::Collect, fe, c1, Some(c2)),
        ("filterv", [fe, coll]) => one(HofKind::FilterCollect, fe, coll, None),
        ("some", [fe, coll]) => one(HofKind::Some, fe, coll, None),
        ("every?", [fe, coll]) => one(HofKind::Every, fe, coll, None),
        ("reduce", [fe, init, coll]) => reduce_hof_loop(call, fe, Some(init), coll, fns),
        ("reduce", [fe, coll]) => reduce_hof_loop(call, fe, None, coll, fns),
        _ => outer_hof_loop(call, fns),
    }
}

/// `(reduce F [init] xs)`: a sum ([`sum_hof_loop`]) or a fold.
fn reduce_hof_loop<'a>(
    call: &'a clj_eval::expr::DirectCall,
    fe: &'a Expr,
    init: Option<&'a Expr>,
    coll: &'a Expr,
    fns: &LoopFns<'_, '_>,
) -> Option<HofLoop<'a>> {
    sum_hof_loop(fe, init, coll, call, fns)
        .or_else(|| one_hof_loop(call, HofKind::Reduce, fe, init, coll, None, fns))
}

/// The traversal `call` itself of `fe` over `coll` (and `coll2`).
fn one_hof_loop<'a>(
    call: &'a clj_eval::expr::DirectCall,
    kind: HofKind,
    fe: &'a Expr,
    init: Option<&'a Expr>,
    coll: &'a Expr,
    coll2: Option<&'a Expr>,
    fns: &LoopFns<'_, '_>,
) -> Option<HofLoop<'a>> {
    if runtime_traversal(call.var.sym.name(), fe) {
        return None;
    }
    let n_params = if kind == HofKind::Reduce || coll2.is_some() {
        2
    } else {
        1
    };
    let lf = fns.of(fe, n_params)?;
    if lf.eta.is_some() && lazy_colls(coll, coll2) {
        return None;
    }
    Some(HofLoop {
        kind,
        fun: lf.fun,
        arity: lf.arity,
        eta: lf.eta,
        init,
        coll,
        coll2,
        inner: call,
        outer: None,
    })
}

/// Whether a traversal's collection is a lazy sequence a core call makes
/// (`(map …)`, `(filter …)`, `(concat …)`, …): the runtime walks such a
/// sequence fused with its consumer, so a traversal of a core fn by name
/// over it keeps the plain call (#271) — the inline loop would take its
/// general path over the realized sequence instead.
fn lazy_colls(coll: &Expr, coll2: Option<&Expr>) -> bool {
    let lazy = |e: &Expr| {
        matches!(
            core_call(e),
            Some((
                "map"
                    | "filter"
                    | "remove"
                    | "mapcat"
                    | "keep"
                    | "map-indexed"
                    | "keep-indexed"
                    | "take"
                    | "drop"
                    | "take-while"
                    | "drop-while"
                    | "concat"
                    | "distinct"
                    | "interleave"
                    | "interpose"
                    | "partition"
                    | "partition-all"
                    | "rest"
                    | "next"
                    | "seq"
                    | "cons"
                    | "reverse"
                    | "sort"
                    | "sort-by"
                    | "keys"
                    | "vals"
                    | "repeat"
                    | "iterate"
                    | "cycle"
                    | "__for-keep*",
                _
            ))
        )
    };
    lazy(coll) || coll2.is_some_and(lazy)
}

/// `(reduce + [init] (map F xs [ys]))`, or (#271) `(reduce + [init] xs)` as
/// the sum of the items through an identity `fn`.
fn sum_hof_loop<'a>(
    plus: &'a Expr,
    init: Option<&'a Expr>,
    inner: &'a Expr,
    outer: &'a clj_eval::expr::DirectCall,
    fns: &LoopFns<'_, '_>,
) -> Option<HofLoop<'a>> {
    if !is_core_global(plus, "+") {
        return None;
    }
    if let Some(mut hl) = inner_hof_loop(inner, &["map"], HofKind::Sum, outer, Some(plus), fns) {
        hl.init = init;
        return Some(hl);
    }
    if lazy_colls(inner, None) {
        return None;
    }
    let lf = fns.identity(plus)?;
    Some(HofLoop {
        kind: HofKind::Sum,
        fun: lf.fun,
        arity: lf.arity,
        eta: lf.eta,
        init,
        coll: inner,
        coll2: None,
        inner: outer,
        outer: None,
    })
}

fn outer_hof_loop<'a>(
    call: &'a clj_eval::expr::DirectCall,
    fns: &LoopFns<'_, '_>,
) -> Option<HofLoop<'a>> {
    match (call.var.sym.name(), call.args.as_slice()) {
        ("dorun", [inner]) => inner_hof_loop(inner, &["map"], HofKind::Each, call, None, fns),
        ("vec", [inner]) => inner_hof_loop(inner, &["map"], HofKind::Collect, call, None, fns)
            .or_else(|| {
                inner_hof_loop(inner, &["filter"], HofKind::FilterCollect, call, None, fns)
            }),
        ("into", [to @ Expr::VecLit(items, None), inner]) if items.is_empty() => {
            inner_hof_loop(inner, &["map"], HofKind::Collect, call, Some(to), fns).or_else(|| {
                inner_hof_loop(
                    inner,
                    &["filter"],
                    HofKind::FilterCollect,
                    call,
                    Some(to),
                    fns,
                )
            })
        }
        ("count", [inner]) => inner_hof_loop(
            inner,
            &["filter", "filterv"],
            HofKind::CountFilter,
            call,
            None,
            fns,
        ),
        _ => None,
    }
}

/// `(map|filter|filterv F xs [ys])` (a `clojure.core` traversal of a literal
/// `fn` or a `clojure.core` fn by name) under the outer call `outer`.
fn inner_hof_loop<'a>(
    inner: &'a Expr,
    names: &[&str],
    kind: HofKind,
    outer: &'a clj_eval::expr::DirectCall,
    prefix: Option<&'a Expr>,
    fns: &LoopFns<'_, '_>,
) -> Option<HofLoop<'a>> {
    let Expr::DirectNative(m) = inner else {
        return None;
    };
    if m.var.sym.namespace() != Some("clojure.core") || !names.contains(&m.var.sym.name()) {
        return None;
    }
    let (fe, coll, coll2, n_params) = match m.args.as_slice() {
        [fe, coll] => (fe, coll, None, 1),
        [fe, c1, c2] if m.var.sym.name() == "map" => (fe, c1, Some(c2), 2),
        _ => return None,
    };
    if runtime_traversal(m.var.sym.name(), fe) {
        return None;
    }
    let lf = fns.of(fe, n_params)?;
    if lf.eta.is_some() && lazy_colls(coll, coll2) {
        return None;
    }
    Some(HofLoop {
        kind,
        fun: lf.fun,
        arity: lf.arity,
        eta: lf.eta,
        init: None,
        coll,
        coll2,
        inner: m,
        outer: Some((outer, prefix)),
    })
}

/// Traversals of a `clojure.core` fn by name the runtime answers better
/// than an inline loop over the items (#271): `(filter|filterv seq xs)`
/// tests emptiness without building seqs (a split string's tokens stay
/// unmaterialized), `(some nil? xs)` answers a packed vector without a
/// walk, and `(mapv parse-long xs)` parses in one native loop.
fn runtime_traversal(hof: &str, fe: &Expr) -> bool {
    let Expr::Global(v) = fe else {
        return false;
    };
    v.sym.namespace() == Some("clojure.core")
        && matches!(
            (hof, v.sym.name()),
            ("filter" | "filterv", "seq") | ("some", "nil?") | ("mapv", "parse-long")
        )
}

/// The item param a loop binds straight from an indexed map's entry: a
/// `[k v]` of two symbols, unless the loop needs the whole item (a filter
/// collects it, `(reduce f xs)` seeds from it) or walks two collections.
fn kv_item(hl: &HofLoop<'_>) -> Option<usize> {
    let at = match hl.kind {
        HofKind::FilterCollect => return None,
        HofKind::Reduce if hl.init.is_none() => return None,
        HofKind::Reduce => 1,
        _ => 0,
    };
    let Some(Pattern::Vec(v)) = hl.arity.fixed.get(at).filter(|_| hl.coll2.is_none()) else {
        return None;
    };
    let pair = v.fixed.len() == 2 && v.fixed.iter().all(|p| matches!(p, Pattern::Symbol(_)));
    (pair && v.rest.is_none() && v.as_sym.is_none()).then_some(at)
}

/// A literal `fn` whose one arity takes exactly `params` symbol params
/// and never `recur`s to itself: its body can run inline per item (a
/// named `fn` arrives as a `letfn`, so it never refers to itself here).
fn inline_fn(e: &Expr, params: usize) -> Option<(&FunExpr, &Arity)> {
    let (fun, arity) = fixed_inline_fn(e, params)?;
    arity
        .fixed
        .iter()
        .all(|p| matches!(p, Pattern::Symbol(_)))
        .then_some((fun, arity))
}

fn fixed_inline_fn(e: &Expr, params: usize) -> Option<(&FunExpr, &Arity)> {
    let Expr::Fn(fun) = e else {
        return None;
    };
    let [arity] = &fun.arities[..] else {
        return None;
    };
    (arity.rest.is_none() && arity.fixed.len() == params && !self_recurs(&arity.body))
        .then_some((fun, arity))
}

/// Whether every use of local `i` in `body` is a read-only call operand
/// (#271): an argument of a core call outside the owned-move ops, or of
/// an invoke. A param used only so keeps reading the caller's argument
/// array: an owned copy at entry buys no in-place update.
fn borrow_only(body: &[Expr], i: usize) -> bool {
    fn walk(e: &Expr, i: usize) -> bool {
        let operand = |a: &Expr| matches!(a, Expr::Local(j) if *j == i) || walk(a, i);
        match e {
            Expr::Local(j) => *j != i,
            Expr::DirectNative(c)
                if !is_owned_move_op(c.var.sym.namespace(), c.var.sym.name(), c.args.len()) =>
            {
                c.args.iter().all(operand)
            }
            Expr::Invoke { head, args, .. } => walk(head, i) && args.iter().all(operand),
            _ => {
                let mut ok = true;
                for_each_child(e, &mut |c| ok = ok && walk(c, i));
                ok
            }
        }
    }
    body.iter().all(|e| walk(e, i))
}

/// A map literal's `{k nil …}` template (#271) when it carries no
/// metadata and its keys are 1 to 8 distinct constant keywords: an
/// array map either way, whose interned shape every evaluation shares.
fn keyword_template(pairs: &[(Expr, Expr)], meta: Option<&Map>) -> Option<Value> {
    if meta.is_some() || pairs.is_empty() || pairs.len() > 8 {
        return None;
    }
    let mut keys: Vec<Value> = Vec::with_capacity(pairs.len());
    for (k, _) in pairs {
        let Expr::Literal(key @ Value::Keyword(_)) = k else {
            return None;
        };
        if keys.contains(key) {
            return None;
        }
        keys.push(key.clone());
    }
    let kvs = keys.into_iter().map(|k| (k, Value::Nil)).collect();
    Some(Value::Map(Map::from_kvs_last_wins(kvs)))
}

/// Whether a map pattern binds by direct lookups (#271): no required
/// (`!`) keys, no `&` key list and no 1.13 outlets, which need the
/// interpreter's whole destructure. Nested patterns decide for
/// themselves (a plain map forces no outlets on them).
fn plain_map(m: &clj_eval::expr::MapPattern) -> bool {
    m.extra_keys.is_empty()
        && m.select.is_none()
        && m.all.is_none()
        && m.excess.is_none()
        && m.missing.is_none()
        && m.keys.iter().all(|k| !k.required)
        && m.entries.iter().all(|(_, _, _, required)| !required)
}

/// The `:or` default a map binding takes when its key is absent: the
/// one keyed by the binding's local symbol, else by its key form as
/// written (the interpreter's `map_binding` order; #158).
fn or_default(
    m: &clj_eval::expr::MapPattern,
    local: Option<&Value>,
    or_key: &Value,
) -> Option<usize> {
    local
        .and_then(|l| m.or.iter().position(|(k, _)| k == l))
        .or_else(|| m.or.iter().position(|(k, _)| k == or_key))
}

fn is_owned_move_op(ns: Option<&str>, name: &str, argc: usize) -> bool {
    match (ns, name) {
        (Some("clojure.string"), "join") => argc == 2,
        (Some("clojure.core"), "assoc") => argc >= 3 && argc % 2 == 1,
        (Some("clojure.core"), "conj" | "into" | "merge" | "dissoc" | "disj") => argc >= 2,
        (Some("clojure.core"), "pop" | "next" | "rest" | "transient" | "persistent!") => argc == 1,
        (Some("clojure.core"), "assoc-in" | "__k-conjdisj") => argc == 3,
        (Some("clojure.core"), "__k-vconcat") => argc >= 1,
        (Some("clojure.core"), "update" | "update-in") => argc >= 3,
        (
            Some("clojure.core"),
            "str" | "vec" | "set" | "butlast" | "doall" | "dorun" | "drop-last" | "take-last"
            | "frequencies" | "reverse" | "sort" | "sort-by" | "group-by" | "some" | "every?"
            | "not-every?" | "not-any?" | "mapv" | "filterv" | "reduce" | "reduce-kv" | "run!"
            | "transduce",
        ) => argc >= 1,
        _ => false,
    }
}

/// Whether `e` evaluates into a slot of its own (a call, a constructed
/// collection — not a local, constant, or var): an owned call takes that
/// slot over instead of cloning it (#271), so e.g. `reduce` sees a fresh
/// `(map …)` seq as its only holder.
fn is_temporary(e: &Expr) -> bool {
    !matches!(
        e,
        Expr::Local(_) | Expr::Literal(_) | Expr::Quote(_) | Expr::Global(_) | Expr::VarRef(_)
    )
}

/// Whether `e` is an occurrence the current `recur` args move.
fn is_move(f: &FnCtx<'_>, e: &Expr) -> bool {
    f.moves.iter().any(|m| m.0 == expr_addr(e))
}

/// A node's address (identifies one occurrence).
fn expr_addr(e: &Expr) -> usize {
    std::ptr::from_ref(e) as usize
}

/// Collects `reads(e)` into `later` without emitting moves.
fn reads(e: &Expr, later: &mut BTreeSet<usize>) {
    if let Expr::Local(i) = e {
        later.insert(*i);
    }
    for_each_child(e, &mut |c| reads(c, later));
}

fn is_pure_expr(e: &Expr) -> bool {
    match e {
        Expr::Literal(_) | Expr::Quote(_) | Expr::Local(_) => true,
        Expr::VecLit(items, None) => items.iter().all(is_pure_expr),
        _ => false,
    }
}

fn same_pure_key<'a>(a: &'a Expr, b: &'a Expr) -> Option<&'a Expr> {
    match (a, b) {
        (Expr::Local(i), Expr::Local(j)) if i == j => Some(a),
        (Expr::Literal(Value::Int(x)), Expr::Literal(Value::Int(y))) if x == y => Some(a),
        _ => None,
    }
}

type AssocConjParts<'a> = (usize, usize, &'a Expr, &'a Expr);

fn match_assoc_conj(call: &clj_eval::expr::DirectCall) -> Option<AssocConjParts<'_>> {
    if call.var.sym.namespace() != Some("clojure.core") || call.var.sym.name() != "assoc!" {
        return None;
    }
    let [Expr::Local(ti1), k1, Expr::DirectNative(conj_c)] = call.args.as_slice() else {
        return None;
    };
    if conj_c.var.sym.namespace() != Some("clojure.core") || conj_c.var.sym.name() != "conj" {
        return None;
    }
    let [Expr::DirectNative(nth_c), x] = conj_c.args.as_slice() else {
        return None;
    };
    if nth_c.var.sym.namespace() != Some("clojure.core") || nth_c.var.sym.name() != "nth" {
        return None;
    }
    let [Expr::Local(ti2), k2] = nth_c.args.as_slice() else {
        return None;
    };
    let k_expr = same_pure_key(k1, k2)?;
    is_pure_expr(x).then_some((*ti1, *ti2, k_expr, x))
}

impl<'ctx> Lowerer<'ctx> {
    fn resolve_assoc_conj_operand(
        &mut self,
        f: &mut FnCtx<'ctx>,
        e: &Expr,
        allow_move: Option<&dyn Fn(usize) -> bool>,
    ) -> Result<(PointerValue<'ctx>, u8, Option<PointerValue<'ctx>>), Unsupported> {
        if let Expr::Local(idx) = e
            && let Some(p) = self.slot_of(f, *idx)
        {
            let can_take = allow_move.is_some_and(|pred| {
                is_move(f, e)
                    && matches!(f.env.get(*idx), Some(Some(LocalRef::Slot(_))))
                    && pred(*idx)
            });
            return Ok((p, u8::from(can_take), None));
        }
        let s = self.slot(f);
        let saved = std::mem::take(&mut f.moves);
        let res = self.lower(f, e, s);
        f.moves = saved;
        res?;
        Ok((s, 1, Some(s)))
    }

    fn assoc_conj_slots_ok(&self, f: &FnCtx<'ctx>, e: &Expr) -> bool {
        !matches!(e, Expr::Local(i) if self.slot_of(f, *i).is_none())
    }

    /// Fused `(assoc! t1 k (conj (nth t2 k) x))` in place: returns
    /// `Ok(true)` when matched and lowered, delegating misses to
    /// ordinary lowering.
    fn try_lower_assoc_conj(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: Option<PointerValue<'ctx>>,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith {
            return Ok(false);
        }
        let Some((ti1, ti2, k_expr, x)) = match_assoc_conj(call) else {
            return Ok(false);
        };
        let (Some(t1p), Some(t2p)) = (self.slot_of(f, ti1), self.slot_of(f, ti2)) else {
            return Ok(false);
        };
        if !self.assoc_conj_slots_ok(f, k_expr) || !self.assoc_conj_slots_ok(f, x) {
            return Ok(false);
        }
        let (kp, _, temp_k) = self.resolve_assoc_conj_operand(f, k_expr, None)?;
        let same_k = |xi: usize| matches!(k_expr, Expr::Local(ki) if *ki == xi);
        let pred = |xi: usize| xi != ti1 && xi != ti2 && !same_k(xi);
        let (xp, take_x, temp_x) = self.resolve_assoc_conj_operand(f, x, Some(&pred))?;
        let ok = self
            .call(
                "rt_n_assoc_conj",
                Some(self.i8t),
                &[
                    t1p.into(),
                    t2p.into(),
                    kp.into(),
                    xp.into(),
                    self.i8t.const_int(u64::from(take_x), false).into(),
                ],
            )
            .expect("ok");
        if let Some(sk) = temp_k {
            self.drop_v(f.func, sk);
        }
        self.emit_assoc_conj_branches(f, call, ok, t1p, temp_x, dest)?;
        Ok(true)
    }

    fn emit_assoc_conj_branches(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        ok: IntValue<'ctx>,
        t1p: PointerValue<'ctx>,
        temp_x: Option<PointerValue<'ctx>>,
        dest: Option<PointerValue<'ctx>>,
    ) -> Result<(), Unsupported> {
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "ac_hit")
            .expect("cmp");
        let fast_b = self.ctx.append_basic_block(f.func, "ac_hit");
        let slow_b = self.ctx.append_basic_block(f.func, "ac_miss");
        let done_b = self.ctx.append_basic_block(f.func, "ac_done");
        self.builder
            .build_conditional_branch(hit, fast_b, slow_b)
            .expect("br");
        self.builder.position_at_end(fast_b);
        if let Some(d) = dest {
            self.clone_v(f.func, d, t1p);
        }
        self.builder.build_unconditional_branch(done_b).expect("br");
        self.builder.position_at_end(slow_b);
        if let Some(s) = temp_x {
            self.drop_v(f.func, s);
        }
        self.lower_assoc_conj_miss(f, call, dest)?;
        self.builder.build_unconditional_branch(done_b).expect("br");
        self.builder.position_at_end(done_b);
        Ok(())
    }

    fn lower_assoc_conj_miss(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
        dest: Option<PointerValue<'ctx>>,
    ) -> Result<(), Unsupported> {
        let out = match dest {
            Some(d) => d,
            None => self.slot(f),
        };
        self.lower_direct_with(f, call, None, out)?;
        if dest.is_none() {
            self.drop_v(f.func, out);
        }
        Ok(())
    }

    /// Effect-only `(conj! coll x)` via inlined `rt_bc_2_conj_bang_fx` (when
    /// bitcode enabled) + `rt_n_conj_bang_fx` (no transient clone/drop), falling
    /// back to ordinary lowering on `0`.
    fn try_lower_conj_bang_fx(
        &mut self,
        f: &mut FnCtx<'ctx>,
        call: &clj_eval::expr::DirectCall,
    ) -> Result<bool, Unsupported> {
        if !self.inline_arith
            || !self.use_bitcode
            || call.var.sym.namespace() != Some("clojure.core")
            || call.var.sym.name() != "conj!"
            || call.args.len() != 2
        {
            return Ok(false);
        }
        let tmp = self.slot(f);
        let (refs, temps, moved) = self.arg_refs(f, call.args.iter(), tmp)?;
        let done = self.ctx.append_basic_block(f.func, "cb_done");
        let nfx = self.ctx.append_basic_block(f.func, "cb_nfx");
        let ok = self
            .call(
                "rt_bc_2_conj_bang_fx",
                Some(self.i8t),
                &[tmp.into(), refs[0].into(), refs[1].into()],
            )
            .expect("ok");
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "cb_bc")
            .expect("cmp");
        self.builder
            .build_conditional_branch(hit, done, nfx)
            .expect("br");
        self.builder.position_at_end(nfx);
        let ok = self
            .call(
                "rt_n_conj_bang_fx",
                Some(self.i8t),
                &[refs[0].into(), refs[1].into()],
            )
            .expect("ok");
        let hit = self
            .builder
            .build_int_compare(IntPredicate::NE, ok, self.i8t.const_zero(), "cb_hit")
            .expect("cmp");
        let slow = self.ctx.append_basic_block(f.func, "cb_miss");
        self.builder
            .build_conditional_branch(hit, done, slow)
            .expect("br");
        self.builder.position_at_end(slow);
        let k = self.var_of(&call.var);
        let fast = fast_op(call.fast, 2);
        let inner = self.ctx.append_basic_block(f.func, "cb_slow");
        self.emit_direct_inline(f, fast, Some("conj!"), None, &refs, tmp, inner, done);
        self.emit_direct_slow(f, &refs, k, 2, Some("conj!"), tmp, inner, done);
        self.drop_v(f.func, tmp);
        self.drop_and_nil_slots(f.func, &temps);
        self.drop_and_nil_slots(f.func, &moved);
        Ok(true)
    }
}

fn expr_moves_local(e: &Expr, idx: usize, moves: &[(usize, usize)]) -> bool {
    if let Expr::Local(_) = e
        && moves.iter().any(|&(a, l)| l == idx && a == expr_addr(e))
    {
        return true;
    }
    let mut hit = false;
    for_each_child(e, &mut |c| {
        if !hit && expr_moves_local(c, idx, moves) {
            hit = true;
        }
    });
    hit
}

fn collect_body_moves(
    body: &[Expr],
    min_slot: usize,
    env: &[Option<LocalRef<'_>>],
    owned_params: &[usize],
) -> Vec<(usize, usize)> {
    let mut slots = vec![false; env.len().max(min_slot)];
    for &i in owned_params {
        slots[i] = true;
    }
    let mut later = BTreeSet::new();
    let mut out = Vec::new();
    for e in body.iter().rev() {
        walk_moves(e, &mut slots, min_slot, &mut later, &mut out);
    }
    out
}

fn walk_moves(
    e: &Expr,
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    match e {
        Expr::Local(i) => {
            if !later.contains(i) && *i >= min_slot && slots.get(*i).copied().unwrap_or(false) {
                out.push((expr_addr(e), *i));
            }
            later.insert(*i);
        }
        Expr::If { test, then, els } => walk_if_moves(test, then, els, slots, min_slot, later, out),
        Expr::CaseStar(c) => {
            walk_case_moves(&c.expr, &c.default, &c.cases, slots, min_slot, later, out)
        }
        Expr::Let { bindings, body } => walk_let_moves(bindings, body, slots, min_slot, later, out),
        Expr::Loop { bindings, body } => {
            walk_loop_moves(bindings, body, slots, min_slot, later, out);
        }
        Expr::LetFn { fns, body } => walk_letfn_moves(fns, body, slots, min_slot, later, out),
        Expr::Recur(args) => walk_recur_moves(args, slots, min_slot, later, out),
        _ if walk_extent_moves(e, slots, min_slot, later, out) => {}
        _ => walk_children_moves(e, slots, min_slot, later, out),
    }
}

fn walk_if_moves(
    test: &Expr,
    then: &Expr,
    els: &Expr,
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    let mut other = later.clone();
    walk_moves(els, slots, min_slot, &mut other, out);
    walk_moves(then, slots, min_slot, later, out);
    later.extend(other);
    walk_moves(test, slots, min_slot, later, out);
}

fn walk_recur_moves(
    args: &[Expr],
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    later.retain(|&i| i < min_slot);
    for a in args.iter().rev() {
        walk_moves(a, slots, min_slot, later, out);
    }
}

fn walk_letfn_moves(
    fns: &[(String, FunExpr)],
    body: &[Expr],
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    let depth = slots.len();
    slots.resize(depth + fns.len(), false);
    for b in body.iter().rev() {
        walk_moves(b, slots, min_slot, later, out);
    }
    slots.truncate(depth);
    for (_, fun) in fns {
        for a in fun.arities.iter() {
            for b in &a.body {
                reads(b, later);
            }
        }
    }
    later.retain(|&i| i < depth);
}

fn walk_children_moves(
    e: &Expr,
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    if let Expr::DirectNative(call) = e
        && let Some(coll) = assoc_local(call)
    {
        // The RHS can still read the collection before the update takes it.
        walk_moves(coll, slots, min_slot, later, out);
        for arg in call.args[1..].iter().rev() {
            walk_moves(arg, slots, min_slot, later, out);
        }
        return;
    }
    let mut kids = Vec::new();
    for_each_child(e, &mut |c| kids.push(c));
    for c in kids.into_iter().rev() {
        walk_moves(c, slots, min_slot, later, out);
    }
}

fn assoc_local(call: &clj_eval::expr::DirectCall) -> Option<&Expr> {
    let [coll @ Expr::Local(_), _, _] = call.args.as_slice() else {
        return None;
    };
    (call.var.sym.namespace() == Some("clojure.core")
        && matches!(call.var.sym.name(), "assoc" | "assoc-in"))
    .then_some(coll)
}

fn walk_case_moves(
    expr: &Expr,
    default: &Expr,
    cases: &[(i32, Expr, Expr)],
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    let base_later = later.clone();
    let mut merged = later.clone();
    walk_moves(default, slots, min_slot, &mut merged, out);
    for (_, test, then) in cases {
        let mut br = base_later.clone();
        walk_moves(then, slots, min_slot, &mut br, out);
        reads(test, &mut br);
        merged.extend(br);
    }
    *later = merged;
    walk_moves(expr, slots, min_slot, later, out);
}

fn walk_bindings_rev(
    bindings: &[(Pattern, Expr)],
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    for (pat, init) in bindings.iter().rev() {
        pattern_children(pat, &mut |def_e| {
            reads(def_e, later);
        });
        let n = native_abi::pattern_local_count(pat);
        let new_len = slots.len() - n;
        slots.truncate(new_len);
        // Shadowed/inner locals at indices >= new_len are out of scope in `init`.
        later.retain(|&i| i < new_len);
        walk_moves(init, slots, min_slot, later, out);
    }
}

fn push_binding_slots(bindings: &[(Pattern, Expr)], slots: &mut Vec<bool>) {
    for (pat, _) in bindings {
        let n = native_abi::pattern_local_count(pat);
        slots.resize(slots.len() + n, true);
    }
}

fn walk_let_moves(
    bindings: &[(Pattern, Expr)],
    body: &[Expr],
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    let base = slots.len();
    push_binding_slots(bindings, slots);
    for b in body.iter().rev() {
        walk_moves(b, slots, min_slot, later, out);
    }
    walk_bindings_rev(bindings, slots, min_slot, later, out);
    later.retain(|&i| i < base);
}

fn walk_loop_moves(
    bindings: &[(Pattern, Expr)],
    body: &[Expr],
    slots: &mut Vec<bool>,
    outer_min: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) {
    let loop_base = slots.len();
    push_binding_slots(bindings, slots);
    let mut body_later = later.clone();
    body_later.retain(|&i| i < loop_base);
    for b in body.iter().rev() {
        walk_moves(b, slots, loop_base, &mut body_later, out);
    }
    later.extend(body_later);
    walk_bindings_rev(bindings, slots, outer_min, later, out);
    later.retain(|&i| i < loop_base);
}

fn walk_extent_moves(
    e: &Expr,
    slots: &mut Vec<bool>,
    min_slot: usize,
    later: &mut BTreeSet<usize>,
    out: &mut Vec<(usize, usize)>,
) -> bool {
    let depth = slots.len();
    match e {
        Expr::Fn(_)
        | Expr::BoundFn(_)
        | Expr::DefMacro(_)
        | Expr::LazySeqStar { .. }
        | Expr::DelayStar { .. }
        | Expr::Try(_)
        | Expr::Sync { .. }
        | Expr::Io { .. }
        | Expr::Time { .. }
        | Expr::WithOutStr { .. } => {
            reads(e, later);
            later.retain(|&i| i < depth);
            true
        }
        Expr::Binding { pairs, body } | Expr::WithRedefs { pairs, body } => {
            body.iter().for_each(|b| reads(b, later));
            later.retain(|&i| i < depth);
            pairs
                .iter()
                .rev()
                .for_each(|(_, v)| walk_moves(v, slots, min_slot, later, out));
            true
        }
        Expr::WithBindings { map: arg, body }
        | Expr::Locking { lockee: arg, body }
        | Expr::WithInStr { s: arg, body, .. } => {
            body.iter().for_each(|b| reads(b, later));
            later.retain(|&i| i < depth);
            walk_moves(arg, slots, min_slot, later, out);
            true
        }
        _ => false,
    }
}

/// The free locals (`< base`) an arity mentions, nested fns included
/// (absolute slot numbering makes nesting transparent).
fn arity_free(arity: &Arity, base: usize, out: &mut BTreeSet<usize>) {
    fn walk(e: &Expr, base: usize, out: &mut BTreeSet<usize>) {
        if let Expr::Local(i) = e
            && *i < base
        {
            out.insert(*i);
        }
        for_each_child(e, &mut |c| walk(c, base, out));
    }
    let probe = Expr::Fn(FunExpr {
        display: String::new(),
        arities: std::sync::Arc::from([arity.clone()]),
    });
    for_each_child(&probe, &mut |c| walk(c, base, out));
}

/// Data and fn vars whose root never changes after their one top-level
/// `def`, mapped to that `def`'s unit index (#271). Only a Lite program
/// has them: no unit of one can re-root an arbitrary var
/// ([`can_lite_program`] rejects [`mentions_rebinding`]'s
/// `alter-var-root`, `with-redefs`, var-resolving fns, …, and `eval` is
/// not Lite). A var qualifies when exactly one `def` with an init names
/// it anywhere in the program, that `def` is a whole unit (it runs once,
/// at its place in program order), it is not `^:dynamic`, and the
/// program never `set!`s it or takes it as a var object (`#'v`) outside
/// the inert units `defn` itself emits.
/// The var a top-level `def` or `defmacro` names (each counts toward
/// the var's definitions).
fn defined_sym(e: &Expr) -> Option<&Symbol> {
    match e {
        Expr::Def(d) => Some(&d.sym),
        Expr::DefMacro(d) => Some(&d.sym),
        _ => None,
    }
}

/// A top-level `(def name (fn …))`: the var and its fn.
fn def_fn(e: &Expr) -> Option<(&Symbol, &FunExpr)> {
    let Expr::Def(d) = e else {
        return None;
    };
    match d.init.as_deref()? {
        Expr::Fn(fun) => Some((&d.sym, fun)),
        _ => None,
    }
}

fn stable_vars(units: &[TopUnit]) -> HashMap<(String, String), (usize, StableKind)> {
    debug_assert!(!units.iter().any(|u| mentions_rebinding(&u.expr)));
    let key = |sym: &Symbol| {
        (
            sym.namespace().unwrap_or("user").to_owned(),
            sym.name().to_owned(),
        )
    };
    let mut defs: HashMap<(String, String), usize> = HashMap::new();
    let mut tainted: HashSet<(String, String)> = HashSet::new();
    for u in units {
        let inert = matches!(u.expr, Expr::VarRef(_)) || is_inert_meta_statement(&u.expr);
        visit_var_uses(&u.expr, inert, &mut |sym, defines| {
            if defines {
                *defs.entry(key(sym)).or_default() += 1;
            } else {
                tainted.insert(key(sym));
            }
        });
    }
    units
        .iter()
        .enumerate()
        .filter_map(|(i, u)| match &u.expr {
            Expr::Def(d) => match d.init.as_deref() {
                Some(init)
                    if !is_dynamic_def(&d.sym, d.meta.as_deref())
                        && defs.get(&key(&d.sym)) == Some(&1)
                        && !tainted.contains(&key(&d.sym)) =>
                {
                    Some((key(&d.sym), (i, stable_kind(init))))
                }
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// In a closed Lite program a stable top-level `fn` can be built straight
/// into its global slot. The unit's return value is discarded, all value
/// reads go through the slot, and even a recursive call runs only after
/// publication. Keep the registry for forward references (including
/// declared functions), explicit Var operations and evaluated metadata.
fn cache_only_fns(
    units: &[TopUnit],
    stable: &HashMap<(String, String), StableRoot<'_>>,
) -> HashSet<usize> {
    let mut cached = HashSet::new();
    if units.iter().any(|u| finds_vars_by_name(&u.expr)) {
        return cached;
    }
    for sr in stable.values() {
        if plain_user_fn(&units[sr.unit].expr) {
            cached.insert(sr.unit);
        }
    }
    for (i, u) in units.iter().enumerate() {
        if !drops_unit(&u.expr, false) {
            visit_var_reads(&u.expr, &mut |sym, explicit| {
                if let Some(sr) = stable.get(&var_key(sym))
                    && (explicit || i < sr.unit)
                {
                    cached.remove(&sr.unit);
                }
            });
        }
    }
    cached
}

fn plain_user_fn(expr: &Expr) -> bool {
    matches!(expr, Expr::Def(d)
    if d.sym.namespace() == Some("user")
        && matches!(d.init.as_deref(), Some(Expr::Fn(_)))
        && d.meta.as_deref().is_none_or(|pairs| {
            pairs.iter().all(|(k, v)| is_inert_meta_pair(k, v))
        }))
}

fn expr_has_loop(e: &Expr) -> bool {
    if matches!(e, Expr::Loop { .. }) {
        return true;
    }
    let mut hit = false;
    for_each_child(e, &mut |c| {
        if !hit && expr_has_loop(c) {
            hit = true;
        }
    });
    hit
}

fn expr_reads_local(e: &Expr, idx: usize) -> bool {
    if let Expr::Local(i) = e
        && *i == idx
    {
        return true;
    }
    let mut hit = false;
    for_each_child(e, &mut |c| {
        if !hit && expr_reads_local(c, idx) {
            hit = true;
        }
    });
    hit
}

fn pat_reads_local(pat: &Pattern, idx: usize) -> bool {
    let mut hit = false;
    pattern_children(pat, &mut |e| {
        if !hit && expr_reads_local(e, idx) {
            hit = true;
        }
    });
    hit
}

fn is_pod_expr(e: &Expr) -> bool {
    match e {
        Expr::Literal(
            Value::Nil | Value::Bool(_) | Value::Int(_) | Value::Double(_) | Value::Char(_),
        ) => true,
        Expr::DirectNative(call) => {
            call.var.sym.namespace() == Some("clojure.core")
                && matches!(
                    call.var.sym.name(),
                    "count"
                        | "+"
                        | "-"
                        | "*"
                        | "inc"
                        | "dec"
                        | "quot"
                        | "rem"
                        | "mod"
                        | "max"
                        | "min"
                        | "abs"
                        | "bit-and"
                        | "bit-or"
                        | "bit-xor"
                        | "bit-not"
                        | "bit-shift-left"
                        | "bit-shift-right"
                        | "unsigned-bit-shift-right"
                        | "="
                        | "=="
                        | "not="
                        | "<"
                        | "<="
                        | ">"
                        | ">="
                        | "not"
                        | "zero?"
                        | "pos?"
                        | "neg?"
                        | "nil?"
                        | "some?"
                        | "even?"
                        | "odd?"
                        | "int"
                        | "long"
                        | "double"
                        | "char"
                        | "boolean"
                        | "unchecked-add"
                        | "unchecked-subtract"
                        | "unchecked-multiply"
                        | "unchecked-inc"
                        | "unchecked-dec"
                        | "unchecked-negate"
                )
        }
        _ => false,
    }
}

fn drops_unit(e: &Expr, var_meta: bool) -> bool {
    matches!(e, Expr::VarRef(_) | Expr::Literal(_) | Expr::Quote(_))
        || (!var_meta && is_inert_meta_statement(e))
}

fn record_unit_var_reads(u: &TopUnit, reads: &mut HashSet<(String, String)>) {
    let own = match &u.expr {
        Expr::Def(d) if matches!(d.init.as_deref(), Some(Expr::Fn(_))) => Some(var_key(&d.sym)),
        _ => None,
    };
    visit_var_reads(&u.expr, &mut |sym, _| {
        let k = var_key(sym);
        if own.as_ref() != Some(&k) {
            reads.insert(k);
        }
    });
}

/// The top-level `def`s a Lite program can drop (#271): a stable var
/// nothing reads, whose init is pure and total ([`is_pure_total`]), in a
/// program that cannot find vars by name. The snippets' boilerplate
/// tables are mostly unused (an unread `digit-values` `zipmap` in 177 of
/// 220 scripts, `separators` sets, `max-long`, unused `defn`s), and each
/// cost startup work. A dropped def's own reads no longer count, so the
/// set grows to a fixpoint (`max-long` frees `min-long`).
fn dead_defs<V>(
    units: &[TopUnit],
    stable: &HashMap<(String, String), V>,
    var_meta: bool,
) -> HashSet<usize> {
    let mut dead = HashSet::new();
    if units.iter().any(|u| finds_vars_by_name(&u.expr)) {
        return dead;
    }
    let longs = long_vars(units);
    loop {
        let mut reads: HashSet<(String, String)> = HashSet::new();
        for (i, u) in units.iter().enumerate() {
            if !dead.contains(&i) && !drops_unit(&u.expr, var_meta) {
                record_unit_var_reads(u, &mut reads);
            }
        }
        let grown: Vec<usize> = (units.iter().enumerate())
            .filter(|&(i, u)| !dead.contains(&i) && is_dead_def(&u.expr, stable, &reads, &longs))
            .map(|(i, _)| i)
            .collect();
        if grown.is_empty() {
            return dead;
        }
        dead.extend(grown);
    }
}

/// `(ns, name)` of a var symbol (`user` when unqualified).
fn var_key(sym: &Symbol) -> (String, String) {
    (
        sym.namespace().unwrap_or("user").to_owned(),
        sym.name().to_owned(),
    )
}

/// Whether unit `e` is a droppable `def` (see [`dead_defs`]).
fn is_dead_def<V>(
    e: &Expr,
    stable: &HashMap<(String, String), V>,
    reads: &HashSet<(String, String)>,
    longs: &HashSet<(String, String)>,
) -> bool {
    matches!(e, Expr::Def(d)
    if stable.contains_key(&var_key(&d.sym))
        && !reads.contains(&var_key(&d.sym))
        && d.init.as_deref().is_some_and(|init| is_pure_total(init, longs))
        && d.meta.as_deref().is_none_or(|ps| {
            ps.iter()
                .all(|(k, v)| is_pure_total(k, longs) && is_pure_total(v, longs))
        }))
}

/// Report every var `e` reads, binds, sets, declares or takes as an
/// object, recursively. A plain value read (`false`) can use a cached
/// root; other operations (`true`) require the Var itself.
fn visit_var_reads(e: &Expr, report: &mut dyn FnMut(&Symbol, bool)) {
    match e {
        Expr::Global(v) => report(&v.sym, false),
        Expr::VarRef(v)
        | Expr::Set { var: v, .. }
        | Expr::Literal(Value::Var(v))
        | Expr::Quote(Value::Var(v)) => report(&v.sym, true),
        Expr::DirectNative(call) => report(&call.var.sym, true),
        Expr::Binding { pairs, .. } | Expr::WithRedefs { pairs, .. } => {
            pairs.iter().for_each(|(v, _)| report(&v.sym, true));
        }
        Expr::Declare { syms, .. } => syms.iter().for_each(|s| report(s, true)),
        Expr::Def(d) if d.init.is_none() => report(&d.sym, true),
        _ => {}
    }
    for_each_child(e, &mut |c| visit_var_reads(c, report));
}

/// Whether `e` can reach a var by name at run time (`resolve`,
/// `ns-publics`, `eval`, …): a program that can keeps every `def`.
fn finds_vars_by_name(e: &Expr) -> bool {
    let finder = |sym: &Symbol| {
        sym.namespace() == Some("clojure.core")
            && matches!(
                sym.name(),
                "resolve"
                    | "ns-resolve"
                    | "find-var"
                    | "intern"
                    | "ns-publics"
                    | "ns-interns"
                    | "ns-map"
                    | "ns-refers"
                    | "ns-unmap"
                    | "requiring-resolve"
                    | "refer"
                    | "eval"
                    | "load"
                    | "load-file"
                    | "load-reader"
                    | "load-string"
                    | "var-get"
            )
    };
    let mut found = false;
    visit_var_reads(e, &mut |sym, _| found |= finder(sym));
    found
}

/// The stable-candidate vars whose `def` init is a long expression
/// ([`is_long_expr`]), in unit order.
fn long_vars(units: &[TopUnit]) -> HashSet<(String, String)> {
    let mut longs = HashSet::new();
    for u in units {
        if let Expr::Def(d) = &u.expr
            && let Some(init) = d.init.as_deref()
            && is_long_expr(init, &longs)
        {
            longs.insert(var_key(&d.sym));
        }
    }
    longs
}

/// A direct `clojure.core` native call's name and argument forms (a Lite
/// program's core calls all analyze to direct natives).
/// A read chain link `(nth|get coll key)` as `(name, coll, key)`.
fn chain_link(e: &Expr) -> Option<(&str, &Expr, &Expr)> {
    match core_call(e)? {
        (name @ ("nth" | "get"), [c, k]) => Some((name, c, k)),
        _ => None,
    }
}

/// The args evaluated after a link's collection: its key, then `rest`
/// (the nodes themselves: move checks key on node addresses).
fn chain_tail<'e>(k: &'e Expr, rest: &[&'e Expr]) -> Vec<&'e Expr> {
    let mut tail = vec![k];
    tail.extend_from_slice(rest);
    tail
}

/// An argument whose evaluation runs no user code and moves nothing a
/// borrowed reference depends on (a local, a constant, a var root).
fn is_trivial_arg(e: &Expr) -> bool {
    matches!(
        e,
        Expr::Local(_) | Expr::Literal(_) | Expr::Quote(_) | Expr::Global(_)
    )
}

fn core_call(e: &Expr) -> Option<(&str, &[Expr])> {
    let Expr::DirectNative(call) = e else {
        return None;
    };
    let sym = &call.var.sym;
    (sym.namespace() == Some("clojure.core")).then(|| (sym.name(), &call.args[..]))
}

#[allow(clippy::type_complexity)]
fn char_selection(
    call: &clj_eval::expr::DirectCall,
    local: usize,
) -> Option<(&clj_eval::expr::DirectCall, &Expr, &Expr, u32, u8)> {
    if call.var.sym.namespace() != Some("clojure.core") {
        return None;
    }
    let [Expr::DirectNative(inner)] = call.args.as_slice() else {
        return None;
    };
    if inner.var.sym.namespace() != Some("clojure.core") {
        return None;
    }
    let mode = match (call.var.sym.name(), inner.var.sym.name()) {
        ("vec", "remove") => 2,
        ("vec", "drop-while") => 3,
        _ => return None,
    };
    let [predicate, coll] = inner.args.as_slice() else {
        return None;
    };
    let (_, arity) = inline_fn(predicate, 1)?;
    let Expr::Literal(Value::Char(ch)) = char_comparison(arity, local)? else {
        return None;
    };
    Some((inner, predicate, coll, u32::from(*ch), mode))
}

fn char_comparison(arity: &Arity, local: usize) -> Option<&Expr> {
    // Local `local` must be the whole item: a symbol param.
    let ([Pattern::Symbol(_)], [body]) = (&arity.fixed[..], arity.body.as_slice()) else {
        return None;
    };
    let ("=", [a, b]) = core_call(body)? else {
        return None;
    };
    match (a, b) {
        (Expr::Local(i), target) if *i == local => Some(target),
        (target, Expr::Local(i)) if *i == local => Some(target),
        _ => None,
    }
}

/// An enclosing character, or a code point constructed from an
/// integer local plus a constant. `slot_of` rejects the item itself
/// (its slot isn't bound yet) and mutable cells.
fn invariant_char(target: &Expr) -> Option<(usize, Option<u16>)> {
    if let Expr::Local(index) = target {
        return Some((*index, None));
    }
    let ("char", [code]) = core_call(target)? else {
        return None;
    };
    if let Expr::Local(index) = code {
        return Some((*index, Some(0)));
    }
    let ("+", [a, b]) = core_call(code)? else {
        return None;
    };
    let (index, offset) = match (a, b) {
        (Expr::Local(i), offset) | (offset, Expr::Local(i)) => (*i, offset),
        _ => return None,
    };
    let value = match offset {
        Expr::Literal(Value::Int(n)) => u16::try_from(*n).ok()?,
        _ => {
            let ("int" | "long", [Expr::Literal(Value::Char(c))]) = core_call(offset)? else {
                return None;
            };
            u16::try_from(u32::from(*c)).ok()?
        }
    };
    Some((index, Some(value)))
}

fn mapped_str_join(call: &clj_eval::expr::DirectCall) -> Option<(&str, &Expr)> {
    if call.var.sym.namespace() != Some("clojure.core") || call.var.sym.name() != "apply" {
        return None;
    }
    let [str_fn, interposed] = call.args.as_slice() else {
        return None;
    };
    let Some(("interpose", [Expr::Literal(Value::Str(sep)), mapped])) = core_call(interposed)
    else {
        return None;
    };
    let Some(("map", [map_fn, input])) = core_call(mapped) else {
        return None;
    };
    (is_core_global(str_fn, "str") && is_core_global(map_fn, "str"))
        .then_some((sep.as_ref(), input))
}

/// Match a vector update and indexed read of the same locals. The update
/// can take the slot when the collection is dead after the call.
fn assoc_nth_step_args(
    call: &clj_eval::expr::DirectCall,
    f: &FnCtx<'_>,
) -> Option<(usize, usize, i64)> {
    let [owner @ Expr::Local(coll), Expr::Local(idx), op] = call.args.as_slice() else {
        return None;
    };
    let (name, [item]) = core_call(op)? else {
        return None;
    };
    let step = match name {
        "inc" => 1,
        "dec" => -1,
        _ => return None,
    };
    let ("nth", [source @ Expr::Local(c), Expr::Local(i)]) = core_call(item)? else {
        return None;
    };
    (*coll == *c && *idx == *i && (is_move(f, owner) || is_move(f, source)))
        .then_some((*coll, *idx, step))
}

fn scaled_long_args(call: &clj_eval::expr::DirectCall) -> Option<[&Expr; 3]> {
    if call.var.sym.namespace() != Some("clojure.core") || call.var.sym.name() != "long" {
        return None;
    }
    let [quotient] = call.args.as_slice() else {
        return None;
    };
    let Some(("quot", [product, divisor])) = core_call(quotient) else {
        return None;
    };
    let Some(("*", [lhs, rhs])) = core_call(product) else {
        return None;
    };
    let args = [lhs, rhs, divisor];
    args.iter()
        .all(|e| {
            matches!(
                e,
                Expr::Local(_) | Expr::Literal(Value::Int(_) | Value::BigInt(_))
            )
        })
        .then_some(args)
}

fn stable_kind(init: &Expr) -> StableKind {
    match init {
        Expr::Literal(Value::Map(_) | Value::Set(_) | Value::Keyword(_) | Value::Symbol(_))
        | Expr::Quote(Value::Map(_) | Value::Set(_) | Value::Keyword(_) | Value::Symbol(_))
        | Expr::MapLit(..)
        | Expr::SetLit(..) => StableKind::Lookup,
        Expr::Literal(v) | Expr::Quote(v) => {
            clj_eval::aot_scalar::Sv::of(v).map_or(StableKind::Unknown, StableKind::Scalar)
        }
        other if matches!(core_call(other), Some(("zipmap", [_, _]))) => StableKind::Lookup,
        _ => StableKind::Unknown,
    }
}

/// An index ready to read before a nested lookup.
fn inert_index(e: &Expr) -> bool {
    matches!(e, Expr::Local(_) | Expr::Literal(Value::Int(_)))
}

/// Fuse only inert indices. An index expression may mutate the atom or
/// throw after the dereference, and a nested lookup can itself throw.
fn atom_nth_args(
    call: &clj_eval::expr::DirectCall,
) -> Option<(&clj_value::Var, &Expr, Vec<&Expr>)> {
    let [coll, idx] = call.args.as_slice() else {
        return None;
    };
    let (source, indices) = match core_call(coll) {
        Some(("nth", [source, row])) => (source, vec![row, idx]),
        _ => (coll, vec![idx]),
    };
    if !indices.iter().all(|e| inert_index(e)) {
        return None;
    }
    let Expr::DirectNative(deref) = source else {
        return None;
    };
    let Some(("deref", [atom])) = core_call(source) else {
        return None;
    };
    Some((&deref.var, atom, indices))
}

/// Whether evaluating `e` can neither fail nor be observed: a constant,
/// a collection literal of constants, a long expression, or `(zipmap
/// "text" (range n?))`.
fn is_pure_total(e: &Expr, longs: &HashSet<(String, String)>) -> bool {
    let constant = |x: &Expr| matches!(x, Expr::Literal(_) | Expr::Quote(_));
    match e {
        Expr::Literal(_) | Expr::Quote(_) | Expr::Fn(_) => true,
        Expr::VecLit(items, None) | Expr::SetLit(items, None) => items.iter().all(constant),
        Expr::MapLit(pairs, None) => pairs.iter().all(|(k, v)| constant(k) && constant(v)),
        _ => {
            is_long_expr(e, longs)
                || matches!(core_call(e), Some(("zipmap", [Expr::Literal(Value::Str(_)), r]))
                    if matches!(core_call(r), Some(("range", []))
                        | Some(("range", [Expr::Literal(Value::Int(_))]))))
        }
    }
}

/// Whether `e` is a long built from long literals, known-long vars and
/// the (total) bit operations.
fn is_long_expr(e: &Expr, longs: &HashSet<(String, String)>) -> bool {
    match e {
        Expr::Literal(Value::Int(_)) => true,
        Expr::Global(v) => longs.contains(&var_key(&v.sym)),
        _ => match core_call(e) {
            Some(("bit-not", [a])) => is_long_expr(a, longs),
            Some((
                "bit-and"
                | "bit-or"
                | "bit-xor"
                | "bit-shift-left"
                | "bit-shift-right"
                | "unsigned-bit-shift-right",
                [a, b],
            )) => is_long_expr(a, longs) && is_long_expr(b, longs),
            _ => false,
        },
    }
}

/// Report every var `e` defines with an init (`true`) or exposes to a
/// root change (`false`: a `set!` target, or `#'v` outside an `inert`
/// unit), recursively.
fn visit_var_uses(e: &Expr, inert: bool, report: &mut dyn FnMut(&Symbol, bool)) {
    match e {
        Expr::Def(d) if d.init.is_some() => report(&d.sym, true),
        Expr::Set { var, .. } => report(&var.sym, false),
        Expr::VarRef(v) if !inert => report(&v.sym, false),
        _ => {}
    }
    for_each_child(e, &mut |c| visit_var_uses(c, inert, report));
}

/// Whether a `def`'s name metadata (constant, on the symbol, or as
/// forms) carries `:dynamic`.
fn is_dynamic_def(sym: &Symbol, meta: Option<&[(Expr, Expr)]>) -> bool {
    let dynamic = Value::Keyword(clj_value::Keyword::new(None, "dynamic"));
    sym.meta().is_some_and(|m| m.get(&dynamic).is_some())
        || meta.is_some_and(|pairs| {
            pairs
                .iter()
                .any(|(k, _)| matches!(k, Expr::Literal(v) | Expr::Quote(v) if *v == dynamic))
        })
}

/// Whether constant `v` lives in the pool (everything `lower_const`
/// does not write inline).
fn is_pooled(v: &Value) -> bool {
    !matches!(
        v,
        Value::Nil
            | Value::Int(_)
            | Value::Bool(_)
            | Value::Double(_)
            | Value::Char(_)
            | Value::Var(_)
    )
}

/// Whether a unit can rebind a core var at run time (then inline
/// arithmetic would not mean the current root).
fn mentions_rebinding(e: &Expr) -> bool {
    // (`alter-meta!` is benign here: `defn` itself uses it for
    // `:arglists`.)
    // (The var-resolving fns hand out any var — `alter-var-root`
    // included — without naming it statically.)
    const REBIND: [&str; 12] = [
        "alter-var-root",
        "with-redefs-fn",
        "intern",
        "ns-unmap",
        "eval",
        "resolve",
        "ns-resolve",
        "find-var",
        "requiring-resolve",
        "ns-interns",
        "ns-publics",
        "ns-map",
    ];
    let core_rebind = |v: &clj_value::Var| {
        v.sym.namespace() == Some("clojure.core") && REBIND.contains(&v.sym.name())
    };
    let hit = match e {
        Expr::WithRedefs { .. } => true,
        Expr::Global(v) | Expr::VarRef(v) => core_rebind(v),
        Expr::DirectNative(c) => core_rebind(&c.var),
        // Redefining a `clojure.string` var only conflicts with a Lite
        // native that serves it (a spliced definition has none, #271).
        Expr::Def(d) => match d.sym.namespace() {
            Some("clojure.core") => true,
            Some("clojure.string") => clj_eval::aot_boot::is_lite_string_var(d.sym.name()),
            _ => false,
        },
        _ => false,
    };
    let mut found = hit;
    if !found {
        for_each_child(e, &mut |c| found = found || mentions_rebinding(c));
    }
    found
}

fn deque_member_call<'a>(head: &Expr, args: &'a [Expr]) -> Option<(u8, Vec<(usize, &'a Expr)>)> {
    let Expr::Global(var) = head else {
        return None;
    };
    if var.sym.namespace() != Some("clojure.core") || var.sym.name() != "__meth*" {
        return None;
    }
    let [
        Expr::Quote(Value::Str(name)) | Expr::Literal(Value::Str(name)),
        operands @ ..,
    ] = args
    else {
        return None;
    };
    let member = native_abi::deque_member_id(name, operands.len().checked_sub(1)?)?;
    let locals = operands
        .iter()
        .map(|expr| match expr {
            Expr::Local(index) => Some((*index, expr)),
            _ => None,
        })
        .collect::<Option<_>>()?;
    Some((member, locals))
}

/// The `ns` constant descriptor (see `clj_rt::native::run_ns`).
fn ns_desc(name: &str, doc: Option<&str>, attr: Option<&Map>, clauses: &[NsClause]) -> Value {
    let mut items = vec![
        Value::Str(std::sync::Arc::from(name)),
        doc.map_or(Value::Nil, |d| Value::Str(std::sync::Arc::from(d))),
        attr.map_or(Value::Nil, |a| Value::Map(a.clone())),
    ];
    for c in clauses {
        let (kind, vals) = match c {
            NsClause::ReferClojure(v) => (0, v),
            NsClause::Require(v) => (1, v),
            NsClause::Use(v) => (2, v),
            NsClause::Import(v) => (3, v),
        };
        let mut row = vec![Value::Int(kind)];
        row.extend(vals.iter().cloned());
        items.push(Value::Vector(Vector::from_vec(row)));
    }
    Value::Vector(Vector::from_vec(items))
}

/// A symbol-safe fragment of a display name.
fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .take(40)
        .collect()
}

/// Whether `front` can boot cleanly under `BootMode::Lite` (no embedded
/// stdlib / compiler / runtime eval / non-Lite namespaces or rebinds).
fn can_lite_program(front: &FrontEnd) -> bool {
    let mut defined = BTreeSet::new();
    for u in &front.units {
        if mentions_rebinding(&u.expr) {
            return false;
        }
        collect_lite_defs(&u.expr, &mut defined);
    }
    let scope = LiteScope {
        defined,
        libs: &front.libs,
    };
    front.units.iter().all(|u| expr_lite_ok(&u.expr, &scope))
}

/// What the Lite check resolves against: the program's own definitions
/// (spliced library units included) and the spliced libraries its
/// leading `ns` form may require (#271).
struct LiteScope<'a> {
    defined: BTreeSet<(String, String)>,
    libs: &'a [&'static str],
}

fn sym_key(sym: &Symbol) -> (String, String) {
    (
        sym.namespace().unwrap_or("user").to_owned(),
        sym.name().to_owned(),
    )
}

/// Whether a program references a reader of var metadata
/// ([`clj_eval::aot_boot::needs_var_meta`] over every var it names).
fn program_reads_var_meta(units: &[TopUnit]) -> bool {
    let mut refs = Vec::new();
    let mut var_objects = false;
    for u in units.iter().filter(|u| !is_inert_meta_statement(&u.expr)) {
        collect_var_refs(&u.expr, &mut refs);
        // A unit that is just `(var name)` closes a split `defn`.
        var_objects |= !matches!(u.expr, Expr::VarRef(_)) && holds_var_object(&u.expr);
    }
    let refs: Vec<(&str, &str)> = refs
        .iter()
        .map(|(ns, name)| (ns.as_str(), name.as_str()))
        .collect();
    clj_eval::aot_boot::needs_var_meta(&refs, var_objects)
}

/// Whether `e` can hand the program a var object: a `#'v` anywhere but
/// `defn`'s own forms (its inert metadata writes, and the `(var name)`
/// closing a `do` that defines `name`).
fn holds_var_object(e: &Expr) -> bool {
    match e {
        Expr::VarRef(_) => true,
        Expr::Do(body) => body.iter().enumerate().any(|(i, s)| match s {
            _ if is_inert_meta_statement(s) => false,
            Expr::VarRef(v) if i + 1 == body.len() && defines_name(&body[..i], v.sym.name()) => {
                false
            }
            _ => holds_var_object(s),
        }),
        _ => {
            let mut found = false;
            for_each_child(e, &mut |c| found = found || holds_var_object(c));
            found
        }
    }
}

/// Whether one of `forms` is a `def` of `name`.
fn defines_name(forms: &[Expr], name: &str) -> bool {
    forms
        .iter()
        .any(|f| matches!(f, Expr::Def(d) if d.sym.name() == name))
}

fn collect_var_refs(e: &Expr, out: &mut Vec<(String, String)>) {
    match e {
        // Discarded inert metadata writes are what this decides on
        // dropping (they are no reader).
        Expr::Do(body) => {
            let last = body.len().saturating_sub(1);
            let kept = body
                .iter()
                .enumerate()
                .filter(|&(i, s)| i == last || !is_inert_meta_statement(s));
            for (_, s) in kept {
                collect_var_refs(s, out);
            }
            return;
        }
        // (`binding` / `set!` name only dynamic vars, never a reader.)
        Expr::Global(v) | Expr::VarRef(v) => out.push(sym_key(&v.sym)),
        Expr::DirectNative(call) => out.push(sym_key(&call.var.sym)),
        _ => {}
    }
    for_each_child(e, &mut |c| collect_var_refs(c, out));
}

/// Whether `sym` is `clojure.core/name`.
fn is_core_sym(sym: &Symbol, name: &str) -> bool {
    sym.namespace() == Some("clojure.core") && sym.name() == name
}

/// `defn`'s discarded `(alter-meta! (var name) assoc :arglists '…)`
/// (and a `merge` of a constant map): a write of
/// [`clj_eval::aot_boot::LITE_INERT_DEF_META`] keys only, with constant
/// values — nothing but a var-metadata reader can tell it ran.
fn is_inert_meta_statement(e: &Expr) -> bool {
    let Some((head, args)) = global_call(e) else {
        return false;
    };
    let [Expr::VarRef(_), Expr::Global(f), rest @ ..] = args else {
        return false;
    };
    if !is_core_sym(head, "alter-meta!") {
        return false;
    }
    if is_core_sym(&f.sym, "assoc") {
        return is_inert_assoc(rest);
    }
    is_core_sym(&f.sym, "merge") && is_inert_merge(rest)
}

/// The head var's symbol and the arguments of a call to a global.
fn global_call(e: &Expr) -> Option<(&Symbol, &[Expr])> {
    match e {
        Expr::DirectNative(call) => Some((&call.var.sym, call.args.as_slice())),
        Expr::Invoke { head, args, .. } => match &**head {
            Expr::Global(v) => Some((&v.sym, args.as_slice())),
            _ => None,
        },
        _ => None,
    }
}

/// `assoc`'s `k v …` arguments: inert keys with constant values only.
fn is_inert_assoc(kvs: &[Expr]) -> bool {
    !kvs.is_empty()
        && kvs.len().is_multiple_of(2)
        && kvs.chunks(2).all(|kv| is_inert_meta_pair(&kv[0], &kv[1]))
}

/// `merge`'s argument: one constant map of inert keys.
fn is_inert_merge(args: &[Expr]) -> bool {
    match args {
        [Expr::Literal(Value::Map(m)) | Expr::Quote(Value::Map(m))] => {
            m.iter().all(|(k, _)| is_inert_write_key(k))
        }
        _ => false,
    }
}

/// A metadata `key value` pair with an inert key and a constant value.
fn is_inert_meta_pair(k: &Expr, v: &Expr) -> bool {
    matches!(k, Expr::Literal(key) if is_inert_write_key(key))
        && matches!(v, Expr::Literal(_) | Expr::Quote(_))
}

/// Whether a discarded constant metadata write of `key` (`defn`'s
/// `:arglists`, an attr map's `:added`, …) is unobservable without a
/// var-metadata reader (#271): any unqualified keyword except the keys
/// the runtime acts on (`:dynamic`, `:private` for `refer`, `:macro`,
/// `:redef`). A type hint (`:tag`) only steers analysis, which ran at
/// build time.
fn is_inert_write_key(key: &Value) -> bool {
    matches!(key, Value::Keyword(k) if k.namespace().is_none()
        && !matches!(k.name(), "dynamic" | "private" | "macro" | "redef"))
}

/// Whether `key` names a [`clj_eval::aot_boot::LITE_INERT_DEF_META`] key.
fn is_inert_def_meta_key(key: &Value) -> bool {
    matches!(key, Value::Keyword(k) if k.namespace().is_none()
        && clj_eval::aot_boot::LITE_INERT_DEF_META.contains(&k.name()))
}

/// A `def` name and its evaluated metadata pairs without the keys no
/// runtime path of a program that never reads var metadata can see
/// (only side-effect-free pairs drop; an emptied map goes away).
fn without_inert_def_meta(
    sym: &Symbol,
    pairs: Option<&[(Expr, Expr)]>,
) -> (Symbol, Option<Vec<(Expr, Expr)>>) {
    let meta = sym.meta().map(|m| {
        m.iter()
            .map(|(k, _)| k.clone())
            .filter(is_inert_def_meta_key)
            .fold(m.clone(), |m, k| m.without(&k))
    });
    let sym = sym.clone().with_meta(meta.filter(|m| !m.is_empty()));
    let pairs = pairs.map(|pairs| {
        pairs
            .iter()
            .filter(|(k, v)| !is_inert_meta_pair(k, v))
            .cloned()
            .collect::<Vec<_>>()
    });
    (sym, pairs.filter(|p| !p.is_empty()))
}

fn collect_lite_defs(e: &Expr, defined: &mut BTreeSet<(String, String)>) {
    match e {
        Expr::Def(d) => {
            defined.insert(sym_key(&d.sym));
        }
        Expr::Declare { syms, .. } => {
            for sym in syms {
                defined.insert(sym_key(sym));
            }
        }
        _ => {}
    }
    for_each_child(e, &mut |c| collect_lite_defs(c, defined));
}

fn var_lite_ok(sym: &Symbol, defined: &BTreeSet<(String, String)>) -> bool {
    let ns = sym.namespace().unwrap_or("user");
    let name = sym.name();
    match ns {
        "clojure.core" => clj_eval::aot_boot::is_lite_core_var(name),
        // A `clojure.string` var without a Lite native may be spliced
        // in (#271): defined by the program's own units.
        "clojure.string" => {
            clj_eval::aot_boot::is_lite_string_var(name)
                || defined.contains(&(ns.to_owned(), name.to_owned()))
        }
        _ => defined.contains(&(ns.to_owned(), name.to_owned())),
    }
}

fn is_clojure_string_sym(v: &Value) -> bool {
    matches!(v, Value::Symbol(s) if s.namespace().is_none() && s.name() == "clojure.string")
}

fn lite_require_spec_alias(v: &Value) -> Option<Option<String>> {
    if is_clojure_string_sym(v) {
        return Some(None);
    }
    let Value::Vector(items) = v else {
        return None;
    };
    let mut it = items.iter();
    if !it.next().is_some_and(|first| is_clojure_string_sym(&first)) {
        return None;
    }
    while let Some(k) = it.next() {
        if matches!(&k, Value::Keyword(kw) if kw.namespace().is_none() && kw.name() == "as")
            && let Some(Value::Symbol(sym)) = it.next()
        {
            return Some(Some(sym.name().to_owned()));
        }
    }
    Some(None)
}

fn lite_direct_require_aliases(call: &clj_eval::expr::DirectCall) -> Option<Vec<Option<String>>> {
    if call.var.sym.namespace() != Some("clojure.core")
        || call.var.sym.name() != "require"
        || call.args.is_empty()
    {
        return None;
    }
    call.args
        .iter()
        .map(|arg| match arg {
            Expr::Quote(val) => lite_require_spec_alias(val),
            _ => None,
        })
        .collect()
}

fn ns_clause_lite_ok(clause: &NsClause, libs: &[&str]) -> bool {
    match clause {
        NsClause::ReferClojure(_) => true,
        NsClause::Require(specs) => specs
            .iter()
            .all(|v| lite_require_spec_alias(v).is_some() || libs.iter().any(|l| names_lib(v, l))),
        NsClause::Use(_) | NsClause::Import(_) => false,
    }
}

fn expr_lite_ok(e: &Expr, scope: &LiteScope<'_>) -> bool {
    if let Expr::DirectNative(call) = e
        && lite_direct_require_aliases(call).is_some()
    {
        return true;
    }
    let here = match e {
        Expr::DefMacro(_) => false,
        Expr::Ns(n) => n.clauses.iter().all(|c| ns_clause_lite_ok(c, scope.libs)),
        Expr::Global(v) | Expr::VarRef(v) | Expr::Set { var: v, .. } => {
            var_lite_ok(&v.sym, &scope.defined)
        }
        Expr::DirectNative(call) => var_lite_ok(&call.var.sym, &scope.defined),
        Expr::Binding { pairs, .. } | Expr::WithRedefs { pairs, .. } => pairs
            .iter()
            .all(|(v, _)| var_lite_ok(&v.sym, &scope.defined)),
        _ => true,
    };
    if !here {
        return false;
    }
    let mut ok = true;
    for_each_child(e, &mut |c| {
        if ok && !expr_lite_ok(c, scope) {
            ok = false;
        }
    });
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The analyzed top-level forms of `source`.
    fn analyzed_units(source: &str) -> Vec<Expr> {
        let mut eval = clj_eval::boot();
        let front = clj_eval::aot_front::front_end(&mut eval, source, "invariant-char.clj")
            .expect("front end");
        front.units.iter().map(|unit| unit.expr.clone()).collect()
    }

    /// The first body form of the fn that `form` defines, or `None`
    /// when `form` is not a `def` of a fn.
    fn def_fn_body(form: &Expr) -> Option<Expr> {
        let Expr::Def(def) = form else {
            return None;
        };
        let Some(Expr::Fn(fun)) = def.init.as_deref() else {
            return None;
        };
        Some(fun.arities[0].body[0].clone())
    }

    #[test]
    fn invariant_char_declines_each_unmatched_shape() {
        assert_eq!(invariant_char(&Expr::Local(7)), Some((7, None)));

        // Not a `char` call: the first pattern takes its else arm.
        let units = analyzed_units("(+ 1 2)");
        assert!(matches!(core_call(&units[0]), Some(("+", _))));
        assert_eq!(invariant_char(&units[0]), None);

        // A `char` call over `+` whose operands are both literals.
        let units = analyzed_units("(char (+ 1 2))");
        assert!(matches!(core_call(&units[0]), Some(("char", _))));
        assert_eq!(invariant_char(&units[0]), None);

        // `(char (+ i (count v)))` in a fn: the offset is a core call
        // that is neither `int` nor `long` over a char literal.
        let units = analyzed_units("(def f (fn [i v] (char (+ i (count v)))))");
        let body = def_fn_body(&units[0]).expect("fn body");
        let (_, char_args) = core_call(&body).expect("char call");
        let (_, sum_args) = core_call(&char_args[0]).expect("sum");
        assert!(matches!(sum_args[0], Expr::Local(0)));
        assert!(matches!(core_call(&sum_args[1]), Some(("count", _))));
        assert_eq!(invariant_char(&body), None);

        // Neither a plain call nor a `def` of a non-fn defines a fn body.
        assert!(def_fn_body(&analyzed_units("(+ 1 2)")[0]).is_none());
        assert!(def_fn_body(&analyzed_units("(def g 1)")[0]).is_none());
    }

    #[test]
    fn adjacent_assoc_in_calls_use_the_owned_pair_abi() {
        let ctx = Context::create();
        let source = "
            (defn pair [m row c1 c2 c s a b]
              (assoc-in (assoc-in m [row c1] (- (* c a) (* s b)))
                        [row c2] (+ (* s a) (* c b))))
            (defn separate-rows [m r1 r2 c1 c2 a b]
              (assoc-in (assoc-in m [r1 c1] a) [r2 c2] b))
            (println (pair [[1.0 2.0 3.0]] 0 0 2 0.8 0.6 8.0 9.0))
        ";
        let (module, _) =
            crate::native_module_with_helpers(&ctx, source, "pair.clj", None).expect("module");
        let ir = module.print_to_string().to_string();
        assert!(ir.contains("@rt_n_assoc_in2_pair_own6"), "{ir}");
        assert!(ir.contains("@rt_n_assoc_in2_pair_eligible"), "{ir}");
        assert!(ir.contains("@rt_n_assoc_in2_pair_doubles"), "{ir}");
        let named_comparisons = |name: &str| {
            ir.lines()
                .filter(|line| {
                    line.trim_start().starts_with(&format!("%{name}"))
                        && line.contains(" = icmp eq i8 ")
                })
                .count()
        };
        assert_eq!(named_comparisons("assoc_pair_key_int"), 3, "{ir}");
        assert_eq!(named_comparisons("assoc_pair_operand_double"), 4, "{ir}");
    }

    #[test]
    fn adjacent_assoc_in_pair_stays_dynamic_when_core_can_rebind() {
        let ctx = Context::create();
        let source = "
            (defn pair [m row c1 c2 a b]
              (assoc-in (assoc-in m [row c1] (+ a 1.0)) [row c2] (+ b 2.0)))
            (with-redefs [assoc-in (fn [m _ _] m)]
              (pair [[1.0 2.0 3.0]] 0 0 2 8.0 9.0))
        ";
        let (module, _) = crate::native_module_with_helpers(&ctx, source, "pair-redef.clj", None)
            .expect("module");
        let ir = module.print_to_string().to_string();
        assert!(!ir.contains("@rt_n_assoc_in2_pair_own6"), "{ir}");
        assert!(!ir.contains("@rt_n_assoc_in2_pair_eligible"), "{ir}");
    }

    // Inspect calls before linking and inlining the bitcode helpers.
    fn bitcode_ir(source: &str, path: &str) -> String {
        let ctx = Context::create();
        let mut eval = clj_eval::boot();
        let front = clj_eval::aot_front::front_end(&mut eval, source, path).expect("front end");
        std::mem::forget(eval);
        let module = Lowerer::with_bitcode(&ctx, true)
            .lower_program(&front, path)
            .expect("module");
        module.print_to_string().to_string()
    }

    #[test]
    fn adjacent_get_in_bindings_use_the_paired_flat_read_abi() {
        let source = "
            (defn pair [m row c1 c2]
              (let [a (get-in m [row c1])
                    b (get-in m [row c2])]
                [a b]))
            (println (pair [[4.0 5.0]] 0 0 1))
        ";
        let ir = bitcode_ir(source, "get-in-pair.clj");
        assert!(ir.contains("@rt_bc_get_in2_pair_flat"), "{ir}");
    }

    #[test]
    fn scalar_reduce_pairs_same_row_get_in_multiplication_reads() {
        let source = "
            (defn dot-column [m p q]
              (reduce (fn [sum row]
                        (+ sum (* (get-in m [row p])
                                  (get-in m [row q]))))
                      0.0 (range (count m))))
            (println (dot-column [[1.0 2.0]] 0 1))
        ";
        let ir = bitcode_ir(source, "scalar-get-in-pair.clj");
        assert!(ir.contains("@rt_bc_scalar_nth2_dot_reduce"), "{ir}");
        assert!(ir.contains("@rt_bc_scalar_nth2_pair"), "{ir}");
    }

    #[test]
    fn adjacent_dot_reductions_share_one_matrix_row_traversal() {
        let source = "
            (defn dot3 [m n p q]
              (let [pp (reduce (fn [sum row]
                                 (+ sum (* (get-in m [row p])
                                           (get-in m [row p]))))
                               0.0 (range n))
                    qq (reduce (fn [sum row]
                                 (+ sum (* (get-in m [row q])
                                           (get-in m [row q]))))
                               0.0 (range n))
                    pq (reduce (fn [sum row]
                                 (+ sum (* (get-in m [row p])
                                           (get-in m [row q]))))
                               0.0 (range n))]
                [pp qq pq]))
            (println (dot3 [[3.0 4.0] [5.0 6.0]] 2 0 1))
        ";
        let ir = bitcode_ir(source, "dot3.clj");
        assert!(ir.contains("@rt_bc_scalar_nth2_dot3_reduce"), "{ir}");
    }

    #[test]
    fn deque_shape_leaves_computed_method_names_to_general_lowering() {
        let head = Expr::Global(clj_value::Var {
            id: 0,
            sym: clj_value::Symbol::new(Some("clojure.core"), "__meth*"),
        });
        assert!(deque_member_call(&head, &[Expr::Local(0), Expr::Local(1)]).is_none());
    }

    #[test]
    fn runtime_abi_params_follow_their_rust_types_271() {
        let abi = parse_abi(
            "pub extern \"C\" fn rt_n_x(out: &mut Value, a: &Value, k: u64, o: Option<&CSlice<u8>>,\n \
             m: Option<&mut u8>, c: Code, p: &mut [i64; 3],) -> i32 { 0 }\n\
             pub extern \"C\" fn rt_n_none() {}",
        );
        use AbiParam::{Exclusive, Plain, Shared};
        assert_eq!(
            abi["rt_n_x"],
            [
                Exclusive, Shared, Plain, Shared, Exclusive, Plain, Exclusive
            ]
        );
        assert!(abi["rt_n_none"].is_empty());
        // The real table: every runtime fn the compiler names is parsed.
        let real = runtime_abi();
        assert_eq!(real["rt_n_drop"], [Exclusive]);
        assert_eq!(real["rt_n_op2"], [Exclusive, Plain, Plain, Shared, Shared]);
        assert_eq!(
            real["rt_n_assoc_in2_pair_eligible"],
            [Shared, Plain, Plain, Plain]
        );
        assert_eq!(
            real["rt_n_assoc_in2_pair_doubles"],
            [Exclusive, Exclusive, Plain, Plain, Plain, Plain, Plain]
        );
        assert_eq!(real["rt_n_assoc_in2_pair_own6"], [Exclusive, Exclusive]);
        assert!(real.len() >= 100, "{}", real.len());
    }

    #[test]
    fn keyword_templates_need_distinct_constant_keywords() {
        let kw = |n: &str| Expr::Literal(Value::Keyword(clj_value::Keyword::new(None, n)));
        let one = Expr::Literal(Value::Int(1));
        let template = keyword_template(&[(kw("a"), one.clone()), (kw("b"), one.clone())], None);
        assert!(matches!(template, Some(Value::Map(m)) if m.size() == 2));
        // A repeated key (the reader rejects one; a template would
        // mis-pair the values) and a non-keyword key pair up instead.
        assert!(
            keyword_template(&[(kw("a"), one.clone()), (kw("a"), one.clone())], None).is_none()
        );
        assert!(keyword_template(&[(one.clone(), one.clone())], None).is_none());
    }

    #[test]
    fn simple_collections_pool_without_the_reader() {
        use clj_value::{Keyword, List, SortSpec, new_map};
        let reads = |text: &str| native_abi::read_constant(text).expect("reads");
        // Nested data, catch class lists, and arglists with a tagged param.
        for text in [
            "[\"java.lang.Exception\"]",
            "{:a [1 2.5 \\c] \"b\" #{x/y nil}}",
            "([^CharSequence s re f] [])",
        ] {
            let v = reads(text).with_meta(None);
            assert!(matches!(coll_const(&v), Some(Const::Coll(..))), "{text}");
        }
        // Anything else reads back: metadata, a sorted map, an item with
        // no simple form, more forms than the cap, a non-collection.
        let tagged = Value::List(List::from_vec(vec![Value::Int(1)])).with_meta(Some(
            new_map().insert(Value::Keyword(Keyword::new(None, "line")), Value::Int(1)),
        ));
        let sorted = Value::Map(new_map().with_sort(Some(SortSpec::Natural)));
        let big = reads("[1N]");
        let wide = Value::Vector(clj_value::Vector::from_vec(vec![
            Value::Int(0);
            COLL_FORMS_MAX
        ]));
        for v in [tagged, sorted, big, wide, Value::Int(1)] {
            assert!(coll_const(&v).is_none(), "{v:?}");
        }
    }

    #[test]
    fn meta_symbols_pool_without_the_reader() {
        use clj_value::{Keyword, List, new_map};
        let kw = |n: &str| Value::Keyword(Keyword::new(None, n));
        let named = |pairs: Vec<(Value, Value)>| {
            let meta = pairs
                .into_iter()
                .fold(new_map(), |m, (k, v)| m.insert(k, v));
            Value::Symbol(Symbol::new(Some("user"), "f")).with_meta(Some(meta))
        };
        let simple = named(vec![
            (kw("private"), Value::Bool(true)),
            (kw("k"), Value::Keyword(Keyword::new(Some("a"), "b"))),
            (kw("tag"), Value::Symbol(Symbol::new(None, "String"))),
            (kw("doc"), Value::Str(std::sync::Arc::from("d"))),
        ]);
        assert!(matches!(
            meta_symbol_const(&simple),
            Some(Const::MetaSymbol { ns, name, meta })
                if ns.as_deref() == Some("user") && name == "f" && meta.len() == 4
        ));
        // Anything else reads back: a non-keyword key, a nested value, a
        // symbol carrying its own metadata, a plain symbol, a non-symbol.
        let list = Value::List(List::from_vec(vec![Value::Int(1)]));
        assert!(meta_symbol_const(&named(vec![(Value::Int(1), Value::Nil)])).is_none());
        assert!(meta_symbol_const(&named(vec![(kw("arglists"), list)])).is_none());
        assert!(meta_symbol_const(&named(vec![(kw("tag"), simple.clone())])).is_none());
        assert!(meta_symbol_const(&Value::Symbol(Symbol::new(None, "plain"))).is_none());
        assert!(meta_symbol_const(&Value::Int(1)).is_none());
    }

    #[test]
    fn static_call_op_needs_literal_class_and_member() {
        // The analyzer always synthesizes `__static*` with literal strings;
        // anything else (or a short arg list) takes the generic invoke.
        let lit = |s: &str| Expr::Quote(Value::Str(std::sync::Arc::from(s)));
        let abs = [
            lit("java.lang.Math"),
            lit("abs"),
            Expr::Literal(Value::Int(-5)),
        ];
        assert!(matches!(
            static_call_op(&abs),
            Some((StaticOp::MathAbs, [_]))
        ));
        assert!(static_call_op(&abs[..1]).is_none());
        let computed = [
            Expr::Literal(Value::Nil),
            lit("abs"),
            Expr::Literal(Value::Int(-5)),
        ];
        assert!(static_call_op(&computed).is_none());
        assert!(static_call_op(&[lit("java.lang.Math"), lit("signum"), lit("x")]).is_none());
    }

    #[test]
    #[should_panic(expected = "lower_tail_form partition")]
    fn lower_tail_form_rejects_upstream_expr() {
        let ctx = Context::create();
        let mut lowerer = Lowerer::with_bitcode(&ctx, false);
        let func = lowerer
            .module
            .add_function("test_fn", lowerer.code_ty, None);
        let entry = ctx.append_basic_block(func, "entry");
        let dest = lowerer.ptr.const_null();
        let mut f = FnCtx {
            func,
            entry,
            fail: entry,
            slots: Vec::new(),
            free_slots: Vec::new(),
            free_arrays: HashMap::new(),
            let_slots: Vec::new(),
            env: Vec::new(),
            recur: Vec::new(),
            captured: dest,
            moves: Vec::new(),
            inline_depth: 0,
            inlined_count: 0,
            tail_min: usize::MAX,
            in_tail: false,
            borrowed_params: HashMap::new(),
            pod_locals: HashSet::new(),
        };
        let _ = lowerer.lower_tail_form(&mut f, &Expr::Literal(Value::Nil), dest);
    }
}
