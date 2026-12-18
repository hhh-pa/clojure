//! ABI coverage for the paired and matrix-wide Double updates (#271).
//!
//! AOT code calls these entry points after its own checks. A refused update
//! reports `0` and leaves the matrix as it was.

use clj_value::{Value, Vector};
use cljrt::nabi::{rt_n_assoc_in2_pair_doubles, rt_n_matrix_pair_linear_update};

fn two_rows() -> Value {
    Value::Vector(Vector::from_vec(vec![
        Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
        Value::Vector(Vector::from_doubles(vec![3.0, 4.0])),
    ]))
}

#[test]
fn doubles_pair_update_moves_the_matrix_out_and_refuses_a_non_matrix() {
    let mut out = Value::Nil;
    let mut not_a_matrix = Value::Int(1);
    assert_eq!(
        rt_n_assoc_in2_pair_doubles(&mut out, &mut not_a_matrix, 0, 0, 1.0, 1, 2.0),
        0
    );
    assert_eq!(not_a_matrix, Value::Int(1));
    assert_eq!(out, Value::Nil);

    let mut matrix = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
        vec![1.0, 2.0],
    ))]));
    assert_eq!(
        rt_n_assoc_in2_pair_doubles(&mut out, &mut matrix, 0, 0, 5.0, 1, 6.0),
        1
    );
    assert_eq!(
        out,
        Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_doubles(
            vec![5.0, 6.0]
        ))]))
    );
    assert_eq!(matrix, Value::Nil);
}

#[test]
fn linear_pair_update_reports_hits_and_misses() {
    // Row 0 becomes [2*1 - 3*2, 4*1 + 5*2] = [-4, 14]; row 1 becomes [-6, 32].
    let mut matrix = two_rows();
    assert_eq!(
        rt_n_matrix_pair_linear_update(&mut matrix, 0, 1, 2, 0, 1, 2.0, 3.0, 1, 4.0, 5.0, 0),
        1
    );
    assert_eq!(
        matrix,
        Value::Vector(Vector::from_vec(vec![
            Value::Vector(Vector::from_doubles(vec![-4.0, 14.0])),
            Value::Vector(Vector::from_doubles(vec![-6.0, 32.0])),
        ]))
    );

    // Refusals leave the matrix alone: not a matrix, a range past the end,
    // and a zero step over real rows.
    let mut not_a_matrix = Value::Int(1);
    assert_eq!(
        rt_n_matrix_pair_linear_update(&mut not_a_matrix, 0, 1, 2, 0, 1, 2.0, 3.0, 0, 4.0, 5.0, 0),
        0
    );
    let mut matrix = two_rows();
    let before = matrix.clone();
    assert_eq!(
        rt_n_matrix_pair_linear_update(&mut matrix, 0, 1, 3, 0, 1, 2.0, 3.0, 0, 4.0, 5.0, 0),
        0
    );
    assert_eq!(
        rt_n_matrix_pair_linear_update(&mut matrix, 0, 0, 2, 0, 1, 2.0, 3.0, 0, 4.0, 5.0, 0),
        0
    );
    assert_eq!(matrix, before);
}
