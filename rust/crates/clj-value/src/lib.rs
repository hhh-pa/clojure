// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! Clojure value model: [`Value`] plus [`Symbol`] and [`Keyword`].
//!
//! Values are immutable and `Send + Sync`, shared by `Arc`. Equality
//! is Clojure `=` and hashing is equiv-consistent (see
//! [`value`](crate::value)); printing lives in [`print`](crate::print).

mod agent;
pub mod alloc;
mod array;
mod atom;
mod channel;
mod class;
mod compare;
mod datareaders;
mod delay;
mod executor;
mod extension;
mod fast_vars;
mod future;
pub mod hasheq;
mod hierarchy;
mod host;
mod jvm;
mod keyword;
mod multifn;
mod print;
mod promise;
mod pvec;
#[path = "ref.rs"]
mod ref_kind;
mod scalar;
mod seq;
mod symbol;
mod tower;
mod transient;
mod trie;
mod value;
mod volatile;

pub use agent::{Agent, AgentAction, AgentInner, AgentPool, ErrorMode, ExecTarget, QueuedAction};
pub use array::{Array, ArrayDesc, ArrayStore, BaseType, MAX_ARRAY_BYTES};
pub use atom::{
    Atom, AtomState, box_atom_value, reset_atom_scalar_if_unique, step_atom_int_if_unique,
    unbox_atom_value, unboxed_args,
};
pub use channel::{
    BufferDesc, BufferKind, ChanError, Channel, MAX_QUEUE_SIZE, OpReady, StepOut, StepReq, Waiter,
    Xform, as_buffer, as_channel,
};
pub use class::ClassVal;
pub use compare::{CompareError, compare};
pub use datareaders::{TagError, validate_inst, validate_uuid};
pub use delay::{Delay, DelayState};
pub use executor::{Executor, ExecutorJob};
pub use extension::{ExtensionValue, ThrowClass, Throwable, Unbound, Var, cce_message};
pub use fast_vars::{BindCounts, FastVarSlot, FastVars};
pub use future::{Future, FutureOutcome, FutureState};
pub use hasheq::{
    hash_code, hash_combine, hash_ordered, hash_unordered, hasheq, mix_coll_hash,
    seq_hash_unsupported,
};
pub use hierarchy::{
    HierError, HierMessage, LatticeEntry, LookupFail, MethodLookup, ancestors_in,
    assert_global_edge, best_method, derive_in, descendants_in, is_class_value, isa_in,
    make_hierarchy_map, parents_in, underive_in,
};
pub use host::{
    HostDef, HostInst, HostKind, HostMethod, HostVal, class_name, fallback_str, find_method,
    host_eq, identity_hex, inst_hasheq, is_field, munge_ns, record_hasheq,
};
pub use jvm::{jvm_class_of, map_class_of, set_class_of};
pub use keyword::Keyword;
pub use multifn::{MultiFn, method_for, multifn_hex, multifn_str};
pub use print::{
    CHAR_ESCAPES, CHAR_NAMES, class_java_debug, java_debug, java_double_string, java_float_string,
    lift_ns, pr_into, pr_to_string, print, print_opts::PrintOpts, print_to_string, str_of_value,
};
pub use promise::{Promise, PromiseState};
pub use pvec::{Elem8, PrimitiveVector};
pub use ref_kind::{Ref, RefState};
pub use scalar::{Instant, Uri, UriError, Uuid};
pub use seq::{
    CHUNK_SIZE, ConsValue, CycleValue, IterateValue, KeySeqValue, QueueValue, RangeNum, RangeValue,
    RealizedSeq, RepeatValue, Seq, SeqKind, SplitVecValue, SubVectorValue, ValSeqValue,
    piece_value, seq_vec,
};
pub use symbol::{SymKey, Symbol};
pub use tower::{
    BAD_CTX_FORMAT, BigDec, DIGITS_LT_0, MathContext, NON_TERMINATING, ROUNDING_NECESSARY,
    RoundingMode, bigint_parse, bigint_parse_radix, ratio_to_f64,
};
pub use transient::{
    Transient, TransientError, TransientGuard, TransientKind, TransientLock, TransientMap,
    TransientSet, TransientVector,
};
pub use value::{
    FxBuildHasher, List, Map, MemberSet, PackedStrings, Set, SortSpec, Value, ValueRef, Vector,
    bigdec_result, extension_supports_meta, extension_with_meta, intern_literal_strings,
    intern_string, intern_string_value, map_entry, new_map, new_set, reader_conditional,
    tagged_literal,
};
pub use volatile::Volatile;

/// Unwrap a [`std::sync::LockResult`], recovering the guard even after
/// a panic poisoned the lock (used for short critical sections whose
/// invariants remain intact).
#[must_use]
pub fn unpoison<T>(res: std::sync::LockResult<T>) -> T {
    match res {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod unpoison_tests {
    use super::unpoison;
    use std::sync::Mutex;

    #[test]
    fn unpoison_recovers_ok_and_poisoned_guards() {
        let m = Mutex::new(41);
        assert_eq!(*unpoison(m.lock()), 41);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut g = m.lock().unwrap();
            *g = 42;
            panic!("poison test");
        }));
        assert_eq!(*unpoison(m.lock()), 42);
    }
}
