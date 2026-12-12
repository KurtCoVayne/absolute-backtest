//! A query asked for its changes (D-4.1 `changes`, 08-levels L-7.7): the
//! rows at which an instrument's values change, held equal to the
//! definition applied row by row to the whole answer, of a `catalog`, a
//! `series` and a `scan` with a predicate, over the whole history and under
//! a receipt bound, on a store with a change of contract, a change of
//! adjustment alone, a missing value, a row received after its successor
//! and a correction. And the answers the rule is not applied to: an
//! instrument's rows out of time order and a relation keyed by a label
//! are given whole, and a form without rows is refused.

mod hot_common;

use std::collections::BTreeMap;
use std::sync::Arc;

use abt_data::changes;
use abt_data::query::{execute, execute_changes, ResolvedView};
use abt_data::rows::{layout, stored_schema};
use abt_data::{DataError, Store};
use abt_wire::generated::abt::wire::{Atom, Catalog, Constant, ConstantKind, Disjunction, Distinct, Identity, Op, Predicate, QueryForm, Scan, Series};
use abt_wire::scalar::{NANOS_PER_DAY as DAY, NANOS_PER_HOUR as HOUR};
use arrow::array::{Array, ArrayRef, AsArray, Float64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use hot_common::Rng;

const CONTINUOUS: &str = "continuous";
const MEMBER: &str = "equity.member";
const START: i64 = 19_000;

/// A row of `continuous`: root, bar, contract, adjustment, receipt.
type Fact = (u64, i64, Option<u64>, Option<f64>, i64);

/// The same with the adjustment by its bits: what two rows are compared by.
type Row = (u64, i64, Option<u64>, Option<u64>, i64);

fn at(day: i64, hour: i64) -> i64 {
    (START + day) * DAY + hour * HOUR
}

fn facts(rows: &[Fact]) -> RecordBatch {
    let ts = || DataType::Timestamp(TimeUnit::Nanosecond, None);
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("root_id", DataType::UInt64, false),
            Field::new("t", ts(), false),
            Field::new("contract_id", DataType::UInt64, true),
            Field::new("adjustment", DataType::Float64, true),
            Field::new("r", ts(), false),
        ])),
        vec![
            Arc::new(UInt64Array::from(rows.iter().map(|x| x.0).collect::<Vec<_>>())) as ArrayRef,
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|x| x.1).collect::<Vec<_>>())),
            Arc::new(UInt64Array::from(rows.iter().map(|x| x.2).collect::<Vec<_>>())),
            Arc::new(Float64Array::from(rows.iter().map(|x| x.3).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|x| x.4).collect::<Vec<_>>())),
        ],
    )
    .unwrap()
}

/// An answer's rows, in its order.
fn read(batches: &[RecordBatch]) -> Vec<Row> {
    let mut out = Vec::new();
    for b in batches {
        let col = |name: &str| b.column_by_name(name).unwrap_or_else(|| panic!("no column {}", name)).clone();
        let (root, contract) = (col("root_id"), col("contract_id"));
        let (root, contract) = (root.as_primitive::<arrow::datatypes::UInt64Type>(), contract.as_primitive::<arrow::datatypes::UInt64Type>());
        let (t, r, adj) = (col("t"), col("r"), col("adjustment"));
        let (t, r) = (
            t.as_primitive::<arrow::datatypes::TimestampNanosecondType>(),
            r.as_primitive::<arrow::datatypes::TimestampNanosecondType>(),
        );
        let adj = adj.as_primitive::<arrow::datatypes::Float64Type>();
        for i in 0..b.num_rows() {
            out.push((
                root.value(i),
                t.value(i),
                (!contract.is_null(i)).then(|| contract.value(i)),
                (!adj.is_null(i)).then(|| adj.value(i).to_bits()),
                r.value(i),
            ));
        }
    }
    out
}

/// The definition, a row at a time: a row is left out when the row before
/// it of its root has its contract and its adjustment, was received no
/// later and is of an earlier bar.
fn model(whole: &[Row]) -> Vec<Row> {
    let mut before: BTreeMap<u64, Row> = BTreeMap::new();
    let mut out = Vec::new();
    for x in whole {
        let repeats = before.get(&x.0).is_some_and(|b| b.2 == x.2 && b.3 == x.3 && x.4 >= b.4 && x.1 > b.1);
        before.insert(x.0, *x);
        if !repeats {
            out.push(*x);
        }
    }
    out
}

/// Three roots on hourly bars over six days. Root 1 changes contract and
/// adjustment at day 2, 05:00, and its row of day 1, 03:00 was received
/// three hours late (the row after it was received before it). Root 2
/// changes its adjustment alone at day 3 and has no contract on day 5.
/// Root 3 never changes.
fn market() -> Vec<Fact> {
    let mut rows = Vec::new();
    for day in 0..6 {
        for hour in 0..24 {
            let t = at(day, hour);
            let late = if (day, hour) == (1, 3) { 3 * HOUR } else { 0 };
            let rolled = (day, hour) >= (2, 5);
            rows.push((1, t, Some(if rolled { 102 } else { 101 }), Some(if rolled { 0.0 } else { 4.0 }), t + late));
            rows.push((2, t, (day < 5).then_some(201), Some(if day < 3 { 1.5 } else { 2.5 }), t));
            rows.push((3, t, Some(301), Some(0.0), t));
        }
    }
    rows
}

fn store(tag: &str) -> Store {
    let mut s = Store::temporary(tag).unwrap();
    s.ingest(CONTINUOUS, &[facts(&market())], "test", BTreeMap::new()).unwrap();
    s
}

fn catalog() -> QueryForm {
    QueryForm::Catalog(Box::new(Catalog {
        relation: CONTINUOUS.into(),
        predicate: None,
    }))
}

fn entity(id: u64) -> Constant {
    Constant {
        kind: ConstantKind::Entity,
        num: 0.0,
        int: id as i64,
        text: None,
    }
}

fn series(id: u64, (t0, t1): (i64, i64)) -> QueryForm {
    QueryForm::Series(Box::new(Series {
        relation: CONTINUOUS.into(),
        identity: Some(Box::new(Identity { values: vec![entity(id)] })),
        t0,
        t1,
    }))
}

fn scan(relation: &str, (t0, t1): (i64, i64), roots: Option<&[u64]>) -> QueryForm {
    QueryForm::Scan(Box::new(Scan {
        relation: relation.into(),
        t0,
        t1,
        predicate: roots.map(|ids| {
            Box::new(Predicate {
                all: Some(vec![Disjunction {
                    atoms: vec![Atom {
                        column: "root_id".into(),
                        op: Op::In,
                        values: Some(ids.iter().map(|&id| entity(id)).collect()),
                    }],
                }]),
            })
        }),
        columns: None,
    }))
}

const EVER: (i64, i64) = (i64::MIN, i64::MAX);

/// 08-levels L-7.7: the catalog of the roots' contracts asked for its
/// changes is the seven rows at which a root changes, of 432.
#[test]
fn a_relation_asked_for_its_changes_answers_the_rows_at_which_an_instrument_changes() {
    let s = store("changes-market");
    let view = ResolvedView::default();
    let whole = read(&execute(&s, &view, &catalog(), None, false, false).unwrap().1);
    assert_eq!(whole.len(), 3 * 6 * 24);
    let got = read(&execute_changes(&s, &view, &catalog(), None, false, false).unwrap().1);
    assert_eq!(got, model(&whole));
    let of = |root: u64| -> Vec<(i64, Option<u64>)> { got.iter().filter(|x| x.0 == root).map(|x| (x.1, x.2)).collect() };
    // Root 1: its first row, the row received before the one it follows
    // (a barrier between the two receipts holds it and not that one), and
    // the roll.
    assert_eq!(of(1), vec![(at(0, 0), Some(101)), (at(1, 4), Some(101)), (at(2, 5), Some(102))]);
    // Root 2: its first row, the adjustment's change, the contract gone.
    assert_eq!(of(2), vec![(at(0, 0), Some(201)), (at(3, 0), Some(201)), (at(5, 0), None)]);
    assert_eq!(of(3), vec![(at(0, 0), Some(301))]);
}

/// The same held to the definition form by form, on the store with a
/// correction of one of root 3's rows received two days after it: over the
/// whole history, over windows, of one root and of several, and under a
/// receipt bound before the correction and before the late row.
#[test]
fn the_changes_of_a_series_a_scan_and_a_catalog_are_the_definitions_under_every_cut() {
    let mut s = store("changes-forms");
    s.ingest(CONTINUOUS, &[facts(&[(3, at(4, 0), Some(301), Some(9.0), at(6, 0))])], "test", BTreeMap::new()).unwrap();
    let view = ResolvedView::default();
    let mut forms = vec![
        catalog(),
        scan(CONTINUOUS, EVER, None),
        scan(CONTINUOUS, (at(1, 0), at(3, 12)), Some(&[1, 3])),
        scan(CONTINUOUS, EVER, Some(&[2])),
    ];
    for id in [1, 2, 3, 77] {
        forms.push(series(id, EVER));
        forms.push(series(id, (at(2, 5), at(5, 1))));
    }
    let mut left_out = 0;
    for form in &forms {
        for r_max in [None, Some(at(5, 0)), Some(at(1, 5)), Some(at(0, 0) - 1)] {
            let whole = read(&execute(&s, &view, form, r_max, false, false).unwrap().1);
            let got = read(&execute_changes(&s, &view, form, r_max, false, false).unwrap().1);
            assert_eq!(got, model(&whole), "{:?} under {:?}", form, r_max);
            left_out += whole.len() - got.len();
        }
    }
    assert!(left_out > 2_000, "{} rows left out", left_out);
    // The correction is a change of root 3 and the row after it another.
    let got = read(&execute_changes(&s, &view, &series(3, EVER), None, false, false).unwrap().1);
    assert_eq!(
        got.iter().map(|x| (x.1, x.3.map(f64::from_bits))).collect::<Vec<_>>(),
        vec![(at(0, 0), Some(0.0)), (at(4, 0), Some(9.0)), (at(4, 1), Some(0.0))]
    );
    // Before its receipt it is not one.
    let got = read(&execute_changes(&s, &view, &series(3, EVER), Some(at(5, 0)), false, false).unwrap().1);
    assert_eq!(got.len(), 1);
}

/// Stored rows of `continuous` (its columns, then `seq`).
fn stored(s: &Store, rows: &[Fact]) -> RecordBatch {
    let schema = stored_schema(&s.schema(CONTINUOUS).unwrap());
    let utc = |v: Vec<i64>| Arc::new(TimestampNanosecondArray::from(v).with_timezone("UTC")) as ArrayRef;
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(UInt64Array::from(rows.iter().map(|x| x.0).collect::<Vec<_>>())) as ArrayRef,
            utc(rows.iter().map(|x| x.1).collect()),
            Arc::new(UInt64Array::from(rows.iter().map(|x| x.2).collect::<Vec<_>>())),
            Arc::new(Float64Array::from(rows.iter().map(|x| x.3).collect::<Vec<_>>())),
            utc(rows.iter().map(|x| x.4).collect()),
            Arc::new(UInt64Array::from((0..rows.len() as u64).collect::<Vec<_>>())),
        ],
    )
    .unwrap()
}

fn bits(rows: &[Fact]) -> Vec<Row> {
    rows.iter().map(|x| (x.0, x.1, x.2, x.3.map(f64::to_bits), x.4)).collect()
}

/// The rows are compared 65,536 at a time, an instrument's first row of a
/// gather against its last of the one before: changes placed on the last
/// row of a gather, on the first of the next and after it are each found,
/// in one batch and in batches cut at other rows.
#[test]
fn a_change_at_the_edge_of_a_gather_is_found() {
    let s = Store::temporary("changes-edge").unwrap();
    let schema = s.schema(CONTINUOUS).unwrap();
    let lay = layout(&schema);
    let mut rng = Rng(11);
    // Two roots in turn, a row a minute each: row i is root 1 + i % 2.
    let n = 150_000usize;
    let minute = 60_000_000_000i64;
    let edges: Vec<usize> = vec![65_534, 65_535, 65_536, 65_537, 131_071, 131_072, 131_073];
    let mut contract = [100u64, 200];
    let mut rows: Vec<Fact> = Vec::with_capacity(n);
    for i in 0..n {
        let root = i % 2;
        if edges.contains(&i) || rng.below(20_000) == 0 {
            contract[root] += 1;
        }
        let t = (i / 2) as i64 * minute;
        rows.push((1 + root as u64, t, Some(contract[root]), Some(0.25), t));
    }
    let want = model(&bits(&rows));
    assert!(want.len() >= 2 + edges.len() && want.len() < 60, "{} changes", want.len());
    let whole = stored(&s, &rows);
    let answered = |parts: Vec<RecordBatch>| -> Vec<Row> { read(&changes::of(&schema, &lay, parts).unwrap()) };
    assert_eq!(answered(vec![whole.clone()]), want);
    let cut = [0, 1, 40_000, 65_536, 65_537, 100_001, n];
    assert_eq!(answered(cut.windows(2).map(|w| whole.slice(w[0], w[1] - w[0])).collect()), want);
}

/// `(A, T, r, List)` rows of `equity.member`.
fn member_rows(rows: &[(u64, i64, i64, &str)]) -> RecordBatch {
    let ts = || DataType::Timestamp(TimeUnit::Nanosecond, None);
    RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("A", DataType::UInt64, false),
            Field::new("T", ts(), false),
            Field::new("List", DataType::Utf8, false),
            Field::new("r", ts(), false),
        ])),
        vec![
            Arc::new(UInt64Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>())) as ArrayRef,
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>())),
            Arc::new(StringArray::from(rows.iter().map(|r| r.3).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.2).collect::<Vec<_>>())),
        ],
    )
    .unwrap()
}

/// What the rule is not applied to is answered whole: an instrument's rows
/// out of time order (the row before a row would not be the one a reader
/// that sorts by time holds it against), and a relation whose facts are
/// keyed by a label beside the instrument. A form that answers no rows is
/// refused.
#[test]
fn rows_out_of_time_order_and_facts_of_another_key_are_answered_whole() {
    let s = store("changes-whole");
    let schema = s.schema(CONTINUOUS).unwrap();
    let lay = layout(&schema);
    let row = |root: u64, hour: i64| -> Fact { (root, at(0, hour), Some(7), Some(1.0), at(0, hour)) };
    let ordered = [row(1, 0), row(2, 0), row(1, 1), row(2, 1), row(1, 2)];
    assert_eq!(changes::of(&schema, &lay, vec![stored(&s, &ordered)]).unwrap().iter().map(|b| b.num_rows()).sum::<usize>(), 2);
    // Root 1's row of 01:00 after its row of 02:00, in one batch and in two.
    let unordered = [row(1, 0), row(2, 0), row(1, 2), row(2, 1), row(1, 1), row(2, 2)];
    let one = changes::of(&schema, &lay, vec![stored(&s, &unordered)]).unwrap();
    assert_eq!(read(&one), bits(&unordered));
    let two = changes::of(&schema, &lay, vec![stored(&s, &unordered[..4]), stored(&s, &unordered[4..])]).unwrap();
    assert_eq!(read(&two), bits(&unordered));

    let mut m = Store::temporary("changes-member").unwrap();
    let days: Vec<(u64, i64, i64, &str)> = (0..30).flat_map(|d| [(5u64, at(d, 0), at(d, 0), "SPX"), (5, at(d, 0), at(d, 0), "NDX")]).collect();
    m.ingest(MEMBER, &[member_rows(&days)], "test", BTreeMap::new()).unwrap();
    let view = ResolvedView::default();
    let form = scan(MEMBER, EVER, None);
    let rows = |b: Vec<RecordBatch>| b.iter().map(|b| b.num_rows()).sum::<usize>();
    assert_eq!(
        rows(execute_changes(&m, &view, &form, None, false, false).unwrap().1),
        rows(execute(&m, &view, &form, None, false, false).unwrap().1)
    );

    let distinct = QueryForm::Distinct(Box::new(Distinct {
        relation: CONTINUOUS.into(),
        column: "t".into(),
        t0: i64::MIN,
        t1: i64::MAX,
    }));
    assert!(matches!(execute_changes(&s, &view, &distinct, None, false, false), Err(DataError::Malformed(_))));
}
