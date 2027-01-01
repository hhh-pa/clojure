//! Fallback paths of the paired and matrix-wide `Vector` updates (#271).
//!
//! A refused update reports `false` and leaves the vector, and its identity,
//! unchanged. An accepted update produces the expected rows.

use super::{Value, Vector};
const COEFFICIENTS: [f64; 4] = [2.0, 3.0, 4.0, 5.0];
const SUBTRACT: [bool; 2] = [true, false];

fn double_row(cells: &[f64]) -> Value {
    Value::Vector(Vector::from_doubles(cells.to_vec()))
}

fn two_rows() -> Vector {
    Vector::from_vec(vec![double_row(&[1.0, 2.0]), double_row(&[3.0, 4.0])])
}

/// The ids of the vector entries of `matrix`, in order; other entries have none.
fn matrix_row_ids(matrix: &Vector) -> Vec<u64> {
    (0..matrix.len())
        .filter_map(|index| match matrix.get(index) {
            Some(Value::Vector(row)) => Some(row.id()),
            _ => None,
        })
        .collect()
}

#[test]
fn can_assoc_nested_pair_refuses_non_generic_and_non_vector_rows() {
    assert!(!Vector::from_doubles(vec![1.0, 2.0]).can_assoc_nested_pair_unique(0, 0, 1));
    let mixed = Vector::from_vec(vec![double_row(&[1.0, 2.0]), Value::Int(7)]);
    assert!(mixed.can_assoc_nested_pair_unique(0, 0, 1));
    assert!(!mixed.can_assoc_nested_pair_unique(1, 0, 1));
    assert!(!mixed.can_assoc_nested_pair_unique(9, 0, 1));
}

#[test]
fn assoc_nested_pair_unique_refuses_shapes_it_cannot_update() {
    let mut flat = Vector::from_doubles(vec![1.0, 2.0]);
    let before = flat.clone();
    assert!(!flat.assoc_nested_pair_unique(
        0,
        0,
        &mut Value::Double(5.0),
        1,
        &mut Value::Double(6.0)
    ));
    assert_eq!(flat, before);

    let mut mixed = Vector::from_vec(vec![Value::Int(7), double_row(&[1.0, 2.0])]);
    assert!(!mixed.assoc_nested_pair_unique(
        0,
        0,
        &mut Value::Double(5.0),
        1,
        &mut Value::Double(6.0)
    ));

    let mut doubles = Vector::from_vec(vec![double_row(&[1.0, 2.0])]);
    assert!(!doubles.assoc_nested_pair_unique(
        0,
        0,
        &mut Value::Double(5.0),
        5,
        &mut Value::Double(6.0)
    ));
    assert_eq!(doubles, Vector::from_vec(vec![double_row(&[1.0, 2.0])]));

    let mut ints = Vector::from_vec(vec![Value::Vector(Vector::from_ints(vec![1, 2]))]);
    assert!(!ints.assoc_nested_pair_unique(0, 0, &mut Value::Int(5), 5, &mut Value::Int(6)));
    assert!(!ints.assoc_nested_pair_unique(3, 0, &mut Value::Int(5), 1, &mut Value::Int(6)));
}

#[test]
fn assoc_nested_pair_unique_widens_packed_rows_when_a_value_does_not_fit() {
    let mut first = Vector::from_vec(vec![Value::Vector(Vector::from_ints(vec![1, 2]))]);
    assert!(first.assoc_nested_pair_unique(0, 0, &mut Value::Nil, 1, &mut Value::Int(7)));
    assert_eq!(
        first,
        Vector::from_vec(vec![Value::Vector(Vector::from_vec(vec![
            Value::Nil,
            Value::Int(7),
        ]))])
    );

    let mut second = Vector::from_vec(vec![Value::Vector(Vector::from_ints(vec![1, 2]))]);
    assert!(second.assoc_nested_pair_unique(0, 0, &mut Value::Int(5), 1, &mut Value::Nil));
    assert_eq!(
        second,
        Vector::from_vec(vec![Value::Vector(Vector::from_vec(vec![
            Value::Int(5),
            Value::Nil,
        ]))])
    );
}

#[test]
fn assoc_nested_pair_doubles_unique_refuses_shapes_it_cannot_update() {
    let mut flat = Vector::from_doubles(vec![1.0, 2.0]);
    assert!(!flat.assoc_nested_pair_doubles_unique(0, 0, 5.0, 1, 6.0));

    let mut mixed = Vector::from_vec(vec![Value::Int(7), double_row(&[1.0, 2.0])]);
    assert!(!mixed.assoc_nested_pair_doubles_unique(0, 0, 5.0, 1, 6.0));

    let mut ints = Vector::from_vec(vec![Value::Vector(Vector::from_ints(vec![1, 2]))]);
    assert!(!ints.assoc_nested_pair_doubles_unique(0, 0, 5.0, 1, 6.0));

    let mut doubles = Vector::from_vec(vec![double_row(&[1.0, 2.0])]);
    assert!(!doubles.assoc_nested_pair_doubles_unique(0, 0, 5.0, 5, 6.0));
    assert!(doubles.assoc_nested_pair_doubles_unique(0, 0, 5.0, 1, 6.0));
    assert_eq!(doubles, Vector::from_vec(vec![double_row(&[5.0, 6.0])]));
}

#[test]
fn linear_pair_update_refuses_bad_arguments() {
    let mut matrix = two_rows();
    let before = matrix.clone();
    let id = matrix.id();
    let too_big = i64::from(i32::MAX) + 1;
    assert!(!matrix.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [-1, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert!(!matrix.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        -1,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert!(!matrix.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [too_big, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert!(!matrix.assoc_nested_pair_linear_doubles_unique(
        0,
        0,
        2,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert_eq!(matrix.id(), id);
    assert_eq!(matrix, before);
}

#[test]
fn linear_pair_update_refuses_shapes_it_cannot_update() {
    let mut flat = Vector::from_doubles(vec![1.0, 2.0]);
    assert!(!flat.assoc_nested_pair_linear_doubles_unique(0, 1, 1, [0, 1], COEFFICIENTS, SUBTRACT));

    // The whole-matrix pass meets a row that is not a vector.
    let mut with_int = Vector::from_vec(vec![Value::Int(7), double_row(&[1.0, 2.0])]);
    let before = with_int.clone();
    assert!(!with_int.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert_eq!(with_int, before);

    // The whole-matrix pass meets a row packed as ints, not doubles.
    let mut ints = Vector::from_vec(vec![
        Value::Vector(Vector::from_ints(vec![1, 2])),
        double_row(&[3.0, 4.0]),
    ]);
    let before = ints.clone();
    assert!(!ints.assoc_nested_pair_linear_doubles_unique(0, 1, 2, [0, 1], COEFFICIENTS, SUBTRACT));
    assert_eq!(ints, before);

    // A strided pass reaches a row that is not a vector.
    let mut strided = Vector::from_vec(vec![
        double_row(&[1.0, 2.0]),
        Value::Int(7),
        double_row(&[3.0, 4.0]),
    ]);
    let before = strided.clone();
    assert!(!strided.assoc_nested_pair_linear_doubles_unique(
        1,
        1,
        2,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert_eq!(strided, before);

    // The pass asks for more rows than the matrix holds.
    assert!(!two_rows().assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        3,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));

    // A trie-backed matrix (more than `FLAT_MAX` rows) has no flat run.
    let rows: Vec<Value> = (0..1024)
        .map(|i| double_row(&[f64::from(i), 1.0]))
        .collect();
    let trie = Vector::from_vec(rows).push_back(double_row(&[0.0, 0.0]));
    let mut trie = trie;
    assert!(!trie.assoc_nested_pair_linear_doubles_unique(0, 1, 2, [0, 1], COEFFICIENTS, SUBTRACT));
}

#[test]
fn pair_linear_update_is_all_or_nothing() {
    let mut matrix = Vector::from_vec(vec![
        Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
        Value::Vector(Vector::from_doubles(vec![3.0, 4.0])),
    ]);
    let matrix_id = matrix.id();
    let row_ids = matrix_row_ids(&matrix);
    assert!(matrix.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [0, 1],
        [2.0, 3.0, 4.0, 5.0],
        [true, false],
    ));
    assert_eq!(
        matrix,
        Vector::from_vec(vec![
            Value::Vector(Vector::from_doubles(vec![-4.0, 14.0])),
            Value::Vector(Vector::from_doubles(vec![-6.0, 32.0])),
        ])
    );
    assert_ne!(matrix.id(), matrix_id);
    let updated_row_ids = matrix_row_ids(&matrix);
    assert_ne!(updated_row_ids[0], row_ids[0]);
    assert_ne!(updated_row_ids[1], row_ids[1]);
    assert_ne!(updated_row_ids[0], updated_row_ids[1]);
    assert_ne!(matrix.id(), updated_row_ids[0]);
    assert_ne!(matrix.id(), updated_row_ids[1]);

    let mut reversed = Vector::from_vec(vec![
        Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
        Value::Vector(Vector::from_doubles(vec![3.0, 4.0])),
    ]);
    assert!(reversed.assoc_nested_pair_linear_doubles_unique(
        1,
        -1,
        2,
        [1, 0],
        [2.0, 3.0, 4.0, 5.0],
        [true, false],
    ));
    assert_eq!(
        reversed,
        Vector::from_vec(vec![
            Value::Vector(Vector::from_doubles(vec![13.0, 1.0])),
            Value::Vector(Vector::from_doubles(vec![31.0, -1.0])),
        ])
    );

    let mut repeated_column =
        Vector::from_vec(vec![Value::Vector(Vector::from_doubles(vec![2.0]))]);
    assert!(repeated_column.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        1,
        [0, 0],
        [2.0, 3.0, 4.0, 5.0],
        [true, false],
    ));
    assert_eq!(
        repeated_column,
        Vector::from_vec(vec![Value::Vector(Vector::from_doubles(vec![18.0]))])
    );

    let mut larger = Vector::from_vec(
        (0..9)
            .map(|index| {
                Value::Vector(Vector::from_doubles(vec![index as f64, (index + 1) as f64]))
            })
            .collect(),
    );
    assert!(larger.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        9,
        [0, 1],
        [2.0, 3.0, 4.0, 5.0],
        [true, false],
    ));
    assert_eq!(
        larger,
        Vector::from_vec(
            (0..9)
                .map(|index| {
                    Value::Vector(Vector::from_doubles(vec![
                        -(index as f64) - 3.0,
                        9.0 * index as f64 + 5.0,
                    ]))
                })
                .collect(),
        )
    );

    let mut out_of_bounds = Vector::from_vec(vec![
        Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
        Value::Vector(Vector::from_doubles(vec![3.0, 4.0])),
    ]);
    let out_of_bounds_id = out_of_bounds.id();
    assert!(!out_of_bounds.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [0, 2],
        [2.0, 3.0, 4.0, 5.0],
        [true, false],
    ));
    assert_eq!(out_of_bounds.id(), out_of_bounds_id);
    assert_eq!(
        out_of_bounds,
        Vector::from_vec(vec![
            Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
            Value::Vector(Vector::from_doubles(vec![3.0, 4.0])),
        ])
    );

    let original = Vector::from_vec(vec![
        Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
        Value::Vector(Vector::from_doubles(vec![3.0, 4.0])),
    ]);
    let mut shared = original.clone();
    assert!(!shared.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [0, 1],
        [2.0, 3.0, 4.0, 5.0],
        [true, false],
    ));
    assert_eq!(shared, original);

    let row = Vector::from_doubles(vec![1.0, 2.0]);
    let row_id = row.id();
    let mut repeated_row = Vector::from_vec(vec![Value::Vector(row.clone()), Value::Vector(row)]);
    let repeated_row_id = repeated_row.id();
    assert!(!repeated_row.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [0, 1],
        [2.0, 3.0, 4.0, 5.0],
        [true, false],
    ));
    assert_eq!(repeated_row.id(), repeated_row_id);
    assert_eq!(
        repeated_row,
        Vector::from_vec(vec![
            Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
            Value::Vector(Vector::from_doubles(vec![1.0, 2.0])),
        ])
    );
    assert!(matches!(
        repeated_row.get(0),
        Some(Value::Vector(row)) if row.id() == row_id
    ));

    let mut empty = Vector::from_doubles(vec![1.0, 2.0]);
    let before = empty.clone();
    assert!(empty.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        0,
        [99, 100],
        [0.0; 4],
        [false; 2],
    ));
    assert_eq!(empty, before);
}

#[test]
fn pair_linear_update_refuses_rows_it_cannot_write() {
    // Snapshots are built fresh, never cloned from the matrix under test: a
    // clone shares the matrix and refuses at its first check instead.
    // A non-vector row, in the strided pass and in the whole-matrix pass.
    let mut int_row = Vector::from_vec(vec![Value::Int(1), double_row(&[3.0, 4.0])]);
    assert!(!int_row.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        1,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert!(!int_row.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert_eq!(
        int_row,
        Vector::from_vec(vec![Value::Int(1), double_row(&[3.0, 4.0])])
    );

    // A row packed as integers, in the whole-matrix pass.
    let mut packed = Vector::from_vec(vec![
        Value::Vector(Vector::from_ints(vec![1, 2])),
        double_row(&[3.0, 4.0]),
    ]);
    assert!(!packed.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        2,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));

    // A row that another value still holds, in the strided pass.
    let held = double_row(&[1.0, 2.0]);
    let mut shared = Vector::from_vec(vec![held.clone(), double_row(&[3.0, 4.0])]);
    assert!(!shared.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        1,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert_eq!(held, double_row(&[1.0, 2.0]));

    // Indexes outside the rows, and a column that is not an index.
    let mut rows = two_rows();
    assert!(!rows.assoc_nested_pair_linear_doubles_unique(2, 1, 1, [0, 1], COEFFICIENTS, SUBTRACT));
    assert!(!rows.assoc_nested_pair_linear_doubles_unique(
        -1,
        1,
        1,
        [0, 1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert!(!rows.assoc_nested_pair_linear_doubles_unique(
        0,
        1,
        1,
        [0, -1],
        COEFFICIENTS,
        SUBTRACT
    ));
    assert_eq!(rows, two_rows());

    // Flat storage refuses the generic pair update.
    let mut flat = Vector::from_doubles(vec![1.0, 2.0]);
    assert!(!flat.assoc_nested_pair_unique(
        0,
        0,
        &mut Value::Double(5.0),
        1,
        &mut Value::Double(6.0)
    ));
    assert_eq!(flat, Vector::from_doubles(vec![1.0, 2.0]));

    // Entries that are not vectors have no row id.
    assert!(matrix_row_ids(&Vector::from_vec(vec![Value::Int(1)])).is_empty());
}

/// One row of a paired update, written out directly: the first cell takes
/// `c0 * a ± c1 * b` and the second `c2 * a ± c3 * b`.
fn reference_row(cells: [f64; 2], coefficients: [f64; 4], subtract: [bool; 2]) -> [f64; 2] {
    let [a, b] = cells;
    let first = coefficients[0] * a;
    let first_y = coefficients[1] * b;
    let second = coefficients[2] * a;
    let second_y = coefficients[3] * b;
    [
        if subtract[0] {
            first - first_y
        } else {
            first + first_y
        },
        if subtract[1] {
            second - second_y
        } else {
            second + second_y
        },
    ]
}

const SIGNS: [[bool; 2]; 4] = [[false, false], [false, true], [true, false], [true, true]];

#[test]
fn whole_matrix_pair_update_matches_the_reference_for_every_sign_and_size() {
    let coefficients = [2.0, 3.0, 4.0, 5.0];
    // Two rows use the small stack buffer, twenty the large one, and a
    // hundred the heap.
    for subtract in SIGNS {
        for rows in [2_usize, 20, 100] {
            let original: Vec<[f64; 2]> = (0..rows).map(|i| [i as f64, (i + 1) as f64]).collect();
            let mut matrix =
                Vector::from_vec(original.iter().map(|cells| double_row(cells)).collect());
            assert!(matrix.assoc_nested_pair_linear_doubles_unique(
                0,
                1,
                rows as i64,
                [0, 1],
                coefficients,
                subtract,
            ));
            for (i, cells) in original.iter().enumerate() {
                let expected = reference_row(*cells, coefficients, subtract);
                assert_eq!(matrix.get(i), Some(double_row(&expected)));
            }
        }
    }
}

#[test]
fn strided_pair_update_matches_the_reference_for_every_sign() {
    let coefficients = [2.0, 3.0, 4.0, 5.0];
    for subtract in SIGNS {
        let original: Vec<[f64; 2]> = (0..5).map(|i| [i as f64, (i + 1) as f64]).collect();
        let mut matrix = Vector::from_vec(original.iter().map(|cells| double_row(cells)).collect());
        // Rows 1 and 3 are updated; the others keep their cells.
        assert!(matrix.assoc_nested_pair_linear_doubles_unique(
            1,
            2,
            2,
            [0, 1],
            coefficients,
            subtract,
        ));
        for (i, cells) in original.iter().enumerate() {
            let expected = if i == 1 || i == 3 {
                reference_row(*cells, coefficients, subtract)
            } else {
                *cells
            };
            assert_eq!(matrix.get(i), Some(double_row(&expected)));
        }
    }
}
