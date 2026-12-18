// Copyright (c) Hao Hu. All rights reserved.
// The use and distribution terms for this software are covered by the
// Eclipse Public License 1.0 (http://opensource.org/licenses/eclipse-1.0.php)
// which can be found in the file epl-v10.html at the root of this distribution.
// By using this software in any fashion, you are agreeing to be bound by
// the terms of this license.

//! #292: the atom-vs-plain sweeps. Each corpus under `atom_scalar_sweep/`
//! checks one family of forms: a value written inline must behave as the
//! same value read back from an atom, since `BoxedAtomScalar` wraps integers
//! outside -128..127, Double, Float and non-ASCII chars. A sweep asserts zero
//! mismatches. It also demands a minimum number of checks and of returned
//! values, so a lookup that fails the same way on both sides cannot pass by
//! accident.

use clj_eval::{Evaluator, boot};
use clj_value::{PrintOpts, pr_to_string};

const SUPPORT: &str = include_str!("atom_scalar_sweep/support.clj");
const CORE_FNS: &str = include_str!("atom_scalar_sweep/core_fns.clj");
const STATICS: &str = include_str!("atom_scalar_sweep/statics.clj");
const SPECIAL_FORMS: &str = include_str!("atom_scalar_sweep/special_forms.clj");

/// The display text of the last form's value.
fn printed(eval: &mut Evaluator, src: &str) -> String {
    let vs = eval
        .eval_source(src)
        .unwrap_or_else(|e| panic!("{src}: {e}"));
    pr_to_string(vs.last().unwrap(), &PrintOpts::print())
}

/// Load the helpers, then one corpus (which defines `result`), and check it.
fn assert_sweep_clean(corpus: &str, min_checks: u64, min_returned: u64) {
    let mut eval = boot();
    for src in [SUPPORT, corpus] {
        eval.eval_source(src).unwrap_or_else(|e| panic!("{e}"));
    }
    let checks: u64 = printed(&mut eval, "(:checks result)").parse().unwrap();
    let returned: u64 = printed(&mut eval, "(:returned result)").parse().unwrap();
    assert!(checks >= min_checks, "only {checks} checks ran");
    assert!(
        returned >= min_returned,
        "only {returned} of {checks} checks returned a value"
    );
    assert_eq!(
        printed(&mut eval, "(get result :probes-ok true)"),
        "true",
        "a probe did not return its expected value"
    );
    let mismatches = printed(&mut eval, "(count (:mismatches result))");
    let sample = printed(&mut eval, "(pr-str (take 5 (:mismatches result)))");
    assert_eq!(
        mismatches, "0",
        "atom-held values differ from bare ones: {sample}"
    );
}

#[test]
fn core_fns_read_atom_scalars_like_bare_values() {
    assert_sweep_clean(CORE_FNS, 50_000, 10_000);
}

#[test]
fn statics_and_index_args_read_atom_scalars_like_bare_values() {
    assert_sweep_clean(STATICS, 7_500, 2_000);
}

#[test]
fn special_forms_read_atom_scalars_like_bare_values() {
    assert_sweep_clean(SPECIAL_FORMS, 1_500, 1_000);
}
