//! Shim coverage for the paired reads and dot-product reductions (#271).
//!
//! AOT code reaches these `cfg(not(test))` shims directly, so the tests call
//! them the same way. A refused call must leave its outputs unchanged.

use std::mem::MaybeUninit;

use clj_bc::{
    rt_bc_get_in2_pair_flat, rt_bc_scalar_nth2_dot_reduce, rt_bc_scalar_nth2_dot3_reduce,
    rt_bc_scalar_nth2_pair,
};
use clj_value::{Value, Vector};

fn double_row(cells: &[f64]) -> Value {
    Value::Vector(Vector::from_doubles(cells.to_vec()))
}

/// Rows `[i, i + 1]` as flat doubles.
fn pair_rows(rows: usize) -> Vec<[f64; 2]> {
    (0..rows).map(|i| [i as f64, (i + 1) as f64]).collect()
}

fn matrix_of(rows: &[[f64; 2]]) -> Value {
    Value::Vector(Vector::from_vec(
        rows.iter().map(|cells| double_row(cells)).collect(),
    ))
}

fn as_f64(bits: i64) -> f64 {
    f64::from_bits(bits as u64)
}

fn seeds(init: [f64; 3]) -> [i64; 3] {
    init.map(|value| value.to_bits() as i64)
}

/// The dot reductions written out directly, in row order.
fn reference(rows: &[[f64; 2]], columns: [usize; 6], init: [f64; 3]) -> [f64; 3] {
    rows.iter().fold(init, |mut acc, row| {
        acc[0] += row[columns[0]] * row[columns[1]];
        acc[1] += row[columns[2]] * row[columns[3]];
        acc[2] += row[columns[4]] * row[columns[5]];
        acc
    })
}

/// Run the three-way reduction; outputs keep the sentinel 42 on refusal.
fn dot3(
    coll: &Value,
    n: i64,
    start: i64,
    step: i64,
    c: [i64; 6],
    init: [i64; 3],
) -> (i8, [i64; 3]) {
    let (mut o1, mut o2, mut o3) = (42_i64, 42_i64, 42_i64);
    let status = rt_bc_scalar_nth2_dot3_reduce(
        &mut o1, &mut o2, &mut o3, coll, n, start, step, c[0], c[1], c[2], c[3], c[4], c[5],
        init[0], init[1], init[2],
    );
    (status, [o1, o2, o3])
}

#[test]
fn dot_reduce_sums_column_products_for_flat_double_rows() {
    let m = matrix_of(&pair_rows(4));
    let mut out = 0_i64;
    assert_eq!(
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, 4, 0, 1, 0, 1, 0),
        1
    );
    assert_eq!(
        as_f64(out),
        (0..4).map(|i| (i * (i + 1)) as f64).sum::<f64>()
    );
    // The same column twice takes the single-cell path.
    assert_eq!(
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, 4, 0, 1, 1, 1, 0),
        1
    );
    assert_eq!(
        as_f64(out),
        (0..4).map(|i| ((i + 1) * (i + 1)) as f64).sum::<f64>()
    );
}

#[test]
fn dot_reduce_returns_the_seed_for_no_rows_and_refuses_bad_shapes() {
    let m = matrix_of(&pair_rows(3));
    let mut out = 0_i64;
    assert_eq!(
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, 0, 0, 1, 0, 1, 7),
        1
    );
    assert_eq!(out, 7);

    let mut out = 42_i64;
    let refused = [
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, -1, 0, 1, 0, 1, 0),
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, 3, 0, 1, -1, 1, 0),
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, 3, 0, i64::MAX, 0, 1, 0),
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, 2, -1, 1, 0, 1, 0),
        rt_bc_scalar_nth2_dot_reduce(&mut out, &Value::Int(1), 1, 0, 1, 0, 1, 0),
        rt_bc_scalar_nth2_dot_reduce(&mut out, &m, 2, 2, 1, 0, 1, 0),
    ];
    assert!(refused.iter().all(|&status| status == 0));
    assert_eq!(out, 42);

    let ints = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_ints(
        vec![1, 2],
    ))]));
    assert_eq!(
        rt_bc_scalar_nth2_dot_reduce(&mut out, &ints, 1, 0, 1, 0, 1, 0),
        0
    );
    assert_eq!(out, 42);

    // A flat vector of doubles has no row vectors to read.
    let flat = Value::Vector(Vector::from_doubles(vec![1.0, 2.0]));
    assert_eq!(
        rt_bc_scalar_nth2_dot_reduce(&mut out, &flat, 1, 0, 1, 0, 1, 0),
        0
    );
    assert_eq!(
        rt_bc_scalar_nth2_dot_reduce(&mut out, &flat, 1, 0, 1, 1, 1, 0),
        0
    );
    assert_eq!(out, 42);
}

#[test]
fn dot3_reduces_adjacent_rows_for_general_and_square_columns() {
    let rows = pair_rows(4);
    let m = matrix_of(&rows);
    let init = [0.5, -1.0, 2.0];
    // Column pairs (0,1), (0,0), (1,1): general; (0,0), (1,1), (0,1): square.
    for columns in [[0, 1, 0, 0, 1, 1], [0, 0, 1, 1, 0, 1]] {
        let (status, out) = dot3(&m, 4, 0, 1, columns, seeds(init));
        assert_eq!(status, 1);
        assert_eq!(
            out.map(as_f64),
            reference(&rows, columns.map(|c| c as usize), init)
        );
    }
}

#[test]
fn dot3_reduces_strided_rows_and_returns_the_seed_for_no_rows() {
    let rows = pair_rows(5);
    let m = matrix_of(&rows);
    let init = [1.0, 0.0, -2.0];
    let columns = [0, 1, 1, 1, 0, 0];
    // Rows 1 and 3 only.
    let (status, out) = dot3(&m, 2, 1, 2, columns, seeds(init));
    assert_eq!(status, 1);
    let picked = [rows[1], rows[3]];
    assert_eq!(
        out.map(as_f64),
        reference(&picked, columns.map(|c| c as usize), init)
    );
    // No rows: the seeds come back.
    let (status, out) = dot3(&m, 0, 0, 1, columns, seeds(init));
    assert_eq!(status, 1);
    assert_eq!(out.map(as_f64), init);
}

#[test]
fn dot3_refuses_bad_shapes_and_leaves_outputs_unchanged() {
    let rows = pair_rows(5);
    let m = matrix_of(&rows);
    let init = seeds([1.0, 2.0, 3.0]);
    let columns = [0, 1, 1, 1, 0, 0];
    let refused = [
        dot3(&m, -1, 0, 1, columns, init),
        dot3(&m, 4, 0, 1, [-1, 1, 0, 0, 0, 0], init),
        dot3(&m, 2, -1, 1, columns, init),
        dot3(&m, 3, 0, i64::MAX, columns, init),
        dot3(&Value::Int(1), 1, 0, 1, columns, init),
        dot3(&m, 2, 4, 1, columns, init),
    ];
    for (status, out) in refused {
        assert_eq!(status, 0);
        assert_eq!(out, [42, 42, 42]);
    }

    // Columns past the end of a two-cell row, on the general and square paths.
    assert_eq!(dot3(&m, 2, 0, 1, [0, 1, 0, 0, 5, 1], init).0, 0);
    assert_eq!(dot3(&m, 5, 0, 1, [5, 5, 6, 6, 5, 6], init).0, 0);

    // A row that is not a vector, on both the adjacent and the strided path.
    let ragged = Value::Vector(Vector::from_vec(vec![
        double_row(&[1.0, 2.0]),
        Value::Int(3),
    ]));
    assert_eq!(dot3(&ragged, 2, 0, 1, columns, init).0, 0);
    assert_eq!(dot3(&ragged, 1, 1, 1, columns, init).0, 0);
    // A row packed as ints is not a flat double row.
    let ints = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_ints(
        vec![1, 2],
    ))]));
    assert_eq!(dot3(&ints, 1, 0, 1, columns, init).0, 0);
    // Past the flat run, the matrix has no flat rows to read.
    let mut long = Vector::from_vec((0..1024).map(|i| double_row(&[i as f64, 1.0])).collect());
    long = long.push_back(double_row(&[0.0, 0.0]));
    assert_eq!(dot3(&Value::Vector(long), 2, 0, 1, columns, init).0, 0);
}

#[test]
fn scalar_pair_reads_flat_rows_and_refuses_misses() {
    let (mut k1, mut v1, mut k2, mut v2) = (0_u8, 0_i64, 0_u8, 0_i64);
    let ints = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_ints(
        vec![5, 6],
    ))]));
    assert_eq!(
        rt_bc_scalar_nth2_pair(&ints, 0, 0, 1, &mut k1, &mut v1, &mut k2, &mut v2, 0),
        1
    );
    assert_eq!((k1, v1, k2, v2), (0, 5, 0, 6));

    let doubles = matrix_of(&pair_rows(2));
    assert_eq!(
        rt_bc_scalar_nth2_pair(&doubles, 1, 0, 1, &mut k1, &mut v1, &mut k2, &mut v2, 1),
        1
    );
    assert_eq!((k1, k2), (3, 3));
    assert_eq!((as_f64(v1), as_f64(v2)), (1.0, 2.0));
    // Floating point reads are refused when the caller does not allow them.
    assert_eq!(
        rt_bc_scalar_nth2_pair(&doubles, 1, 0, 1, &mut k1, &mut v1, &mut k2, &mut v2, 0),
        0
    );

    assert_eq!(
        rt_bc_scalar_nth2_pair(
            &Value::Int(1),
            0,
            0,
            1,
            &mut k1,
            &mut v1,
            &mut k2,
            &mut v2,
            1
        ),
        0
    );
    assert_eq!(
        rt_bc_scalar_nth2_pair(&ints, -1, 0, 1, &mut k1, &mut v1, &mut k2, &mut v2, 1),
        0
    );
    assert_eq!(
        rt_bc_scalar_nth2_pair(&ints, 0, 0, 5, &mut k1, &mut v1, &mut k2, &mut v2, 1),
        0
    );
    let not_a_row = Value::Vector(Vector::from_vec(vec![Value::Int(1)]));
    assert_eq!(
        rt_bc_scalar_nth2_pair(&not_a_row, 0, 0, 1, &mut k1, &mut v1, &mut k2, &mut v2, 1),
        0
    );
}

/// Both values of `(get-in m [row c1])` and `(get-in m [row c2])`, if read.
fn get_in2(m: &Value, row: &Value, col1: &Value, col2: &Value) -> Option<(Value, Value)> {
    let mut first = MaybeUninit::<Value>::uninit();
    let mut second = MaybeUninit::<Value>::uninit();
    if rt_bc_get_in2_pair_flat(&mut first, &mut second, m, row, col1, col2) == 0 {
        return None;
    }
    // SAFETY: the shim returns 1 only after writing both outputs.
    Some(unsafe { (first.assume_init(), second.assume_init()) })
}

#[test]
fn get_in2_reads_each_row_layout() {
    let int = Value::Int;
    let flat_ints = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_ints(
        vec![3, 4],
    ))]));
    assert_eq!(
        get_in2(&flat_ints, &int(0), &int(0), &int(1)),
        Some((int(3), int(4)))
    );

    let flat_doubles = matrix_of(&pair_rows(2));
    assert_eq!(
        get_in2(&flat_doubles, &int(1), &int(0), &int(1)),
        Some((Value::Double(1.0), Value::Double(2.0)))
    );

    // Generic storage with mixed scalars, then packed chars.
    let mixed_row = Value::Vector(Vector::from_vec(vec![
        int(7),
        Value::Double(0.5),
        Value::Char('c'),
    ]));
    let mixed = Value::Vector(Vector::from_vec(vec![mixed_row]));
    assert_eq!(
        get_in2(&mixed, &int(0), &int(0), &int(1)),
        Some((int(7), Value::Double(0.5)))
    );
    assert_eq!(
        get_in2(&mixed, &int(0), &int(1), &int(2)),
        Some((Value::Double(0.5), Value::Char('c')))
    );
    // A char first and an int second.
    assert_eq!(
        get_in2(&mixed, &int(0), &int(2), &int(0)),
        Some((Value::Char('c'), int(7)))
    );
    let chars = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_vec(
        vec![Value::Char('a'), Value::Char('b')],
    ))]));
    // Char-only storage is not a flat numeric row, so the read is refused.
    assert_eq!(get_in2(&chars, &int(0), &int(0), &int(1)), None);

    // A row past the flat run is a trie, which this read refuses so that the
    // caller runs the ordered reads.
    let mut long_ints = Vector::from_ints((0..1024).collect());
    long_ints = long_ints.push_back(int(1024));
    let long = Value::Vector(Vector::from_vec(vec![Value::Vector(long_ints)]));
    assert_eq!(get_in2(&long, &int(0), &int(1000), &int(1024)), None);
}

#[test]
fn get_in2_refuses_bad_indexes_and_non_scalars() {
    let flat_ints = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_ints(
        vec![3, 4],
    ))]));
    let int = Value::Int;
    assert_eq!(
        get_in2(&flat_ints, &Value::Double(0.0), &int(0), &int(1)),
        None
    );
    assert_eq!(get_in2(&flat_ints, &int(-1), &int(0), &int(1)), None);
    assert_eq!(get_in2(&flat_ints, &int(3), &int(0), &int(1)), None);
    assert_eq!(get_in2(&flat_ints, &int(0), &int(0), &int(-1)), None);
    assert_eq!(get_in2(&flat_ints, &int(0), &int(0), &int(5)), None);

    let flat_doubles = matrix_of(&pair_rows(2));
    assert_eq!(get_in2(&flat_doubles, &int(0), &int(0), &int(5)), None);

    // A row that is a scalar, not a vector.
    let scalar_rows = Value::Vector(Vector::from_vec(vec![int(1), int(2)]));
    assert_eq!(get_in2(&scalar_rows, &int(0), &int(0), &int(1)), None);

    // Mixed storage with a nil cell is not a numeric pair.
    let nil_row = Value::Vector(Vector::from_vec(vec![Value::Vector(Vector::from_vec(
        vec![int(1), Value::Nil],
    ))]));
    assert_eq!(get_in2(&nil_row, &int(0), &int(0), &int(1)), None);
}
