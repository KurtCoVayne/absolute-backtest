//! What levels ask of the data layer (08-levels, L-4; ERRATA E-220, E-221):
//! a stream that counts relations it does not carry sends every other
//! event with the seq it has in the stream that carries them, from any seq
//! and to any seq, scoped or cut by receipt, over Parquet and hot versions,
//! and its barrier index is the whole stream's; the pass over each
//! entity's own buckets is `abt-agg` over the entity's rows after a
//! label's open, whatever the other entities' labels, and a row waits on
//! its own bucket's barrier; and a value the order leaves out is an inexact
//! row when the request asks.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use abt_agg::{reduce, Function, Mode};
use abt_data::agg::{aggregate, answer};
use abt_data::query::ResolvedView;
use abt_data::stream::{index, resolve, Stream};
use abt_data::Store;
use abt_wire::generated::abt::wire::{AggregateRequest, ColumnSpec, ColumnType, Grouping, Numerics, ReceiptFilter, RelationSchema, Role, StreamSpec, VersionRef, View, WindowKind};
use arrow::array::{AsArray, Float64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit, UInt32Type};

const DAY: i64 = 86_400 * 1_000_000_000;
const T0: i64 = 19_000 * DAY;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// Rows (entity, time, receipt, value) of a bar relation whose value
/// column is `value`.
fn bar_rows(value: &str, rows: &[(u64, i64, i64, f64)]) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("A", DataType::UInt64, false),
        Field::new("T", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
        Field::new(value, DataType::Float64, false),
        Field::new("r", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(UInt64Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>())),
            Arc::new(Float64Array::from(rows.iter().map(|r| r.3).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.2).collect::<Vec<_>>())),
        ],
    )
    .unwrap()
}

fn calendar_rows(rows: &[(&str, i64, i64)]) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("calendar", DataType::Utf8, false),
        Field::new("label", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
        Field::new("at", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(rows.iter().map(|r| r.0).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.2).collect::<Vec<_>>())),
        ],
    )
    .unwrap()
}

/// What a test reads of an event: its seq, and for a tuple its relation,
/// instrument, time, receipt and value; for a barrier its calendar, label
/// and instant.
#[derive(Clone, Debug, PartialEq)]
enum E {
    Tuple { seq: u64, relation: String, entity: u64, t: i64, r: i64, x: f64 },
    Barrier { seq: u64, calendar: String, label: i64, at: i64 },
}

impl E {
    fn seq(&self) -> u64 {
        match self {
            E::Tuple { seq, .. } | E::Barrier { seq, .. } => *seq,
        }
    }
}

const BARS: [(&str, &str); 3] = [("equity.close", "P"), ("equity.high", "H"), ("equity.open", "O")];

fn events(batches: &[RecordBatch]) -> Vec<E> {
    let mut out = Vec::new();
    for b in batches {
        let col = |n: &str| b.column(b.schema().index_of(n).unwrap()).clone();
        let seq = col("seq");
        let seq = seq.as_primitive::<arrow::datatypes::UInt64Type>();
        let kind = col("kind");
        let kind = kind.as_dictionary::<arrow::datatypes::UInt8Type>();
        let kinds = kind.values().as_string::<i32>();
        let relation = col("relation");
        let relation = relation.as_dictionary::<UInt32Type>();
        let relations = relation.values().as_string::<i32>();
        let entity = col("entity");
        let entity = entity.as_primitive::<arrow::datatypes::UInt64Type>();
        let t = col("t");
        let t = t.as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let r = col("r");
        let r = r.as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let cal = col("calendar");
        let cal = cal.as_dictionary::<UInt32Type>();
        let cals = cal.values().as_string::<i32>();
        let label = col("label");
        let label = label.as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let at = col("at");
        let at = at.as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        for i in 0..b.num_rows() {
            match kinds.value(kind.keys().value(i) as usize) {
                "tuple" => {
                    let name = relations.value(relation.keys().value(i) as usize).to_string();
                    let value = BARS.iter().find(|(n, _)| *n == name).map(|(n, c)| format!("{}.{}", n, c)).unwrap();
                    let x = col(&value);
                    out.push(E::Tuple {
                        seq: seq.value(i),
                        relation: name,
                        entity: entity.value(i),
                        t: t.value(i),
                        r: r.value(i),
                        x: x.as_primitive::<arrow::datatypes::Float64Type>().value(i),
                    })
                }
                "barrier" => out.push(E::Barrier {
                    seq: seq.value(i),
                    calendar: cals.value(cal.keys().value(i) as usize).to_string(),
                    label: label.value(i),
                    at: at.value(i),
                }),
                k => panic!("unexpected kind {}", k),
            }
        }
    }
    out
}

fn read(store: &Store, spec: &StreamSpec, from: u64, to: Option<u64>, max: usize) -> Vec<E> {
    let res = resolve(store, spec).unwrap();
    let mut s = Stream::open(store, res).unwrap();
    let mut batches = Vec::new();
    while let Some(b) = s.next_batch(store, from, to, max).unwrap() {
        assert!(b.num_rows() <= max);
        batches.push(b);
    }
    events(&batches)
}

/// A store of the three bar relations over ninety days, their rows
/// received at instants many of them share (so that tuples of different
/// relations, and tuples and barriers, tie), some of them weeks late, and a
/// daily and a weekly calendar. A Parquet store is written in several
/// ingests, so that partitions are rewritten and revisions accumulate.
fn random_store(rng: &mut Rng, hot: bool) -> (Store, Vec<VersionRef>) {
    let mut s = Store::temporary("levels-stream").unwrap();
    let attributes: BTreeMap<String, String> = if hot { BTreeMap::from([("storage".to_string(), "hot".to_string())]) } else { BTreeMap::new() };
    let mut versions = Vec::new();
    for (name, value) in BARS {
        let mut version = String::new();
        let mut held: BTreeSet<(u64, i64)> = BTreeSet::new();
        let mut received: BTreeSet<(u64, i64, i64)> = BTreeSet::new();
        for _ in 0..if hot { 1 } else { 1 + rng.below(3) } {
            let mut rows = Vec::new();
            for _ in 0..20 + rng.below(80) {
                let a = 1 + rng.below(4);
                let t = T0 + rng.below(90) as i64 * DAY;
                // A hot relation holds one row a key (ST-9).
                if !held.insert((a, t)) && hot {
                    continue;
                }
                // Received at the bar's end, a day's noon, or weeks later:
                // instants other rows and the barriers share.
                // A hot relation's rows are received within their day: its
                // ladder's coarser levels are refused at ingest when a
                // row's delay passes its bucket's end (a finding of this
                // test, noted under ERRATA E-228).
                let r = match rng.below(4) {
                    0 => t + DAY - 1,
                    1 if hot => t + DAY / 2,
                    1 => t + rng.below(40) as i64 * DAY + DAY / 2,
                    _ if hot => t,
                    _ => t + rng.below(3) as i64 * DAY,
                };
                // One fact a key and receipt (D-2.2).
                if received.insert((a, t, r)) {
                    rows.push((a, t, r, rng.below(1000) as f64));
                }
            }
            if rows.is_empty() {
                continue;
            }
            version = s.ingest(name, &[bar_rows(value, &rows)], "test", attributes.clone()).unwrap();
        }
        versions.push(VersionRef { relation: name.to_string(), version });
    }
    let mut cal = Vec::new();
    for d in (0..140).step_by(1 + rng.below(3) as usize) {
        cal.push(("1d", T0 + d * DAY, T0 + d * DAY + DAY - 1));
        if d % 5 == 4 {
            cal.push(("1w", T0 + d * DAY, T0 + d * DAY + DAY - 1));
        }
    }
    s.ingest("calendar_label", &[calendar_rows(&cal)], "test", BTreeMap::new()).unwrap();
    (s, versions)
}

fn spec_of(relations: Vec<VersionRef>, counted: Vec<VersionRef>) -> StreamSpec {
    StreamSpec {
        relations: Some(relations),
        binding: None,
        calendars: Some(vec!["1d".into(), "1w".into()]),
        receipt_filter: None,
        clock: abt_wire::generated::abt::wire::ClockSource::Replay,
        session: None,
        entities: None,
        from: None,
        whole: None,
        counted: (!counted.is_empty()).then_some(counted),
        levels: None,
        covers: None,
    }
}

/// E-220: for every subset of the relations, the stream that counts the
/// subset is the stream of them all less the subset's tuples, each event
/// with its seq; so is every part of it from a seq to a seq, in batches of
/// any size; and its barrier index is the whole stream's.
#[test]
fn a_stream_that_counts_relations_sends_the_other_events_with_their_seqs() {
    for seed in 1..=10u64 {
        for hot in [false, true] {
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
            let (s, versions) = random_store(&mut rng, hot);
            for scope in [None, Some(vec![3u64, 1])] {
                for r_max in [None, Some(T0 + 45 * DAY + DAY / 2)] {
                    let scoped = |mut spec: StreamSpec| {
                        spec.entities = scope.clone();
                        spec.receipt_filter = r_max.map(|r| Box::new(ReceiptFilter { r_max: Some(r) }));
                        spec
                    };
                    let whole_spec = scoped(spec_of(versions.clone(), vec![]));
                    let whole = read(&s, &whole_spec, 1, None, 1024);
                    assert_eq!(whole.iter().map(|e| e.seq()).collect::<Vec<_>>(), (1..=whole.len() as u64).collect::<Vec<_>>());
                    let whole_index = index(&s, &resolve(&s, &whole_spec).unwrap()).unwrap();
                    for mask in 1..8u32 {
                        let (mut carried, mut counted) = (Vec::new(), Vec::new());
                        for (i, v) in versions.iter().enumerate() {
                            if mask & (1 << i) != 0 {
                                counted.push(v.clone());
                            } else {
                                carried.push(v.clone());
                            }
                        }
                        let names: BTreeSet<&str> = counted.iter().map(|v| v.relation.as_str()).collect();
                        let what = format!("seed {} hot {} scope {:?} r_max {:?} counted {:?}", seed, hot, scope, r_max, names);
                        let want: Vec<E> = whole.iter().filter(|e| !matches!(e, E::Tuple { relation, .. } if names.contains(relation.as_str()))).cloned().collect();
                        let spec = scoped(spec_of(carried, counted));
                        let got = read(&s, &spec, 1, None, 1 + rng.below(50) as usize);
                        assert_eq!(got, want, "{}", what);
                        // From a seq to a seq, whether or not either is a
                        // seq the stream sends.
                        let last = whole.len() as u64;
                        for _ in 0..4 {
                            let from = 1 + rng.below(last);
                            let to = from + rng.below(last - from + 1);
                            let part: Vec<E> = want.iter().filter(|e| e.seq() >= from && e.seq() <= to).cloned().collect();
                            assert_eq!(read(&s, &spec, from, Some(to), 1 + rng.below(9) as usize), part, "{} from {} to {}", what, from, to);
                        }
                        // The stream is read in two calls as in one.
                        let res = resolve(&s, &spec).unwrap();
                        let cut = 1 + rng.below(last);
                        let mut st = Stream::open(&s, res.clone()).unwrap();
                        let mut batches = Vec::new();
                        while let Some(b) = st.next_batch(&s, 1, Some(cut), 7).unwrap() {
                            batches.push(b);
                        }
                        while let Some(b) = st.next_batch(&s, cut + 1, None, 7).unwrap() {
                            batches.push(b);
                        }
                        assert_eq!(events(&batches), want, "{} in two calls at {}", what, cut);
                        // The index is the whole stream's, and a stream's id
                        // says what it counts.
                        assert_eq!(index(&s, &res).unwrap(), whole_index, "{}", what);
                        assert_ne!(res.id().unwrap(), resolve(&s, &whole_spec).unwrap().id().unwrap(), "{}", what);
                    }
                }
            }
        }
    }
}

/// A relation both carried and counted is counted, and a clock is not
/// counted.
#[test]
fn a_counted_relation_is_not_carried_and_a_clock_is_not_counted() {
    let mut rng = Rng(77);
    let (s, versions) = random_store(&mut rng, false);
    let spec = spec_of(versions.clone(), vec![versions[0].clone()]);
    let res = resolve(&s, &spec).unwrap();
    assert_eq!(res.relations.len(), 2);
    assert_eq!(res.counted, vec![(versions[0].relation.clone(), versions[0].version.clone())]);
    // A stream that counts nothing has the canonical form it had.
    let plain = resolve(&s, &spec_of(versions.clone(), vec![])).unwrap();
    assert!(!abt_wire::to_canonical_json(&plain).unwrap().contains("counted"));
    let clock = s.registry.current("calendar_label", None).unwrap().to_string();
    let bad = spec_of(
        versions,
        vec![VersionRef {
            relation: "calendar_label".into(),
            version: clock,
        }],
    );
    assert!(resolve(&s, &bad).unwrap_err().to_string().contains("a stream counts tuples"));
}

const OPEN: i64 = 9 * 3_600 * 1_000_000_000;

fn own_label_schema() -> RelationSchema {
    let col = |name: &str, ty: ColumnType, role: Role| ColumnSpec {
        name: name.to_string(),
        ty,
        role,
        dimension: None,
    };
    RelationSchema {
        name: "kernel.t.own_label".into(),
        class: "kernel".into(),
        columns: vec![
            col("calendar", ColumnType::Label, Role::Entity),
            col("entity", ColumnType::Entity, Role::Entity),
            col("label", ColumnType::Time, Role::EventTime),
            col("open", ColumnType::Time, Role::Value),
            col("r", ColumnType::Time, Role::ReceiptTime),
        ],
        calendar: None,
        constraints: None,
        attributes: None,
        schema_version: Some("1.0".into()),
    }
}

fn own_label_rows(rows: &[(&str, u64, i64, i64)]) -> RecordBatch {
    let schema = Arc::new(Schema::new(vec![
        Field::new("calendar", DataType::Utf8, false),
        Field::new("entity", DataType::UInt64, false),
        Field::new("label", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
        Field::new("open", DataType::Timestamp(TimeUnit::Nanosecond, None), false),
    ]));
    RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(rows.iter().map(|r| r.0).collect::<Vec<_>>())),
            Arc::new(UInt64Array::from(rows.iter().map(|r| r.1).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.3).collect::<Vec<_>>())),
            Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.2).collect::<Vec<_>>())),
        ],
    )
    .unwrap()
}

const HOUR: i64 = 3_600 * 1_000_000_000;

/// Hourly closes of three instruments over six days, and their sessions:
/// the first's from 09:00 to 16:00, the second's from 11:00 to 20:00 (its
/// label inside the first's next session never, the first's label inside
/// its own always), the third's two a day. Every row is received at its
/// hour but one of the second's, received after its session's barrier and
/// before the first's next.
struct Own {
    store: Store,
    view: ResolvedView,
    rows: Vec<(u64, i64, i64, f64)>,
    sessions: BTreeMap<u64, Vec<(i64, i64)>>,
    late: (u64, i64),
}

fn own_store(odd: Option<f64>) -> Own {
    let mut s = Store::temporary("levels-own").unwrap();
    let mut rows = Vec::new();
    let mut x: u64 = 0x2545_f491_4f6c_dd1d;
    let late = (2u64, T0 + 2 * DAY + 13 * HOUR);
    for d in 0..6 {
        for h in 0..24 {
            for a in 1..=3u64 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let t = T0 + d * DAY + h * HOUR;
                let r = if (a, t) == late { T0 + d * DAY + 21 * HOUR } else { t };
                let mut p = 100.0 * a as f64 + (x % 10_000) as f64 / 97.0;
                if let Some(x) = odd.filter(|_| a == 1 && d == 3 && h == 12) {
                    p = x;
                }
                rows.push((a, t, r, p));
            }
        }
    }
    let close = s.ingest("equity.close", &[bar_rows("P", &rows)], "test", BTreeMap::new()).unwrap();
    let mut sessions: BTreeMap<u64, Vec<(i64, i64)>> = BTreeMap::new();
    for d in 0..6 {
        let day = T0 + d * DAY;
        sessions.entry(1).or_default().push((day + OPEN, day + 16 * HOUR));
        sessions.entry(2).or_default().push((day + 11 * HOUR, day + 20 * HOUR));
        sessions.entry(3).or_default().push((day + 2 * HOUR, day + 6 * HOUR));
        sessions.entry(3).or_default().push((day + 14 * HOUR, day + 18 * HOUR));
    }
    // The clock: every hour on `base`, and every instrument's session
    // labels together on `sessions`, each barrier at its label.
    let mut cal: Vec<(&str, i64, i64)> = Vec::new();
    for d in 0..6 {
        for h in 0..24 {
            cal.push(("base", T0 + d * DAY + h * HOUR, T0 + d * DAY + h * HOUR));
        }
    }
    let union: BTreeSet<i64> = sessions.values().flatten().map(|&(_, l)| l).collect();
    for l in union {
        cal.push(("sessions", l, l));
    }
    let clock = s.ingest("calendar_label", &[calendar_rows(&cal)], "test", BTreeMap::new()).unwrap();
    let own_rows: Vec<(&str, u64, i64, i64)> = sessions.iter().flat_map(|(a, v)| v.iter().map(|&(open, label)| ("sessions", *a, open, label))).collect();
    let (own, _) = s.put(&own_label_schema(), &[own_label_rows(&own_rows)], "kernel").unwrap();
    let view = ResolvedView::of(
        &s,
        Some(&View {
            versions: Some(vec![
                VersionRef {
                    relation: "equity.close".into(),
                    version: close,
                },
                VersionRef {
                    relation: "calendar_label".into(),
                    version: clock,
                },
                VersionRef {
                    relation: "kernel.t.own_label".into(),
                    version: own,
                },
            ]),
            binding: None,
            as_of_seq: None,
        }),
    )
    .unwrap();
    Own { store: s, view, rows, sessions, late }
}

fn own_request(function: &str, own: bool) -> AggregateRequest {
    AggregateRequest {
        relation: "equity.close".into(),
        column: "P".into(),
        second_column: None,
        function: function.into(),
        level: None,
        window: WindowKind::Bucket,
        n: 0,
        min: Some(1),
        span: None,
        bucket: Some("sessions".into()),
        group: Grouping::PerEntity,
        group_column: None,
        receipt_filter: None,
        numerics: Numerics::TwoPass,
        calendar: Some("base".into()),
        t0: None,
        t1: None,
        output: None,
        factor: None,
        entities: None,
        ordered: None,
        own_buckets: own.then_some(true),
    }
}

/// An answer's rows as (entity, label, value, count).
fn answer_rows(s: &Store, version: &str) -> Vec<(u64, i64, f64, i64)> {
    let b = answer(s, version).unwrap();
    let col = |n: &str| b.column(b.schema().index_of(n).unwrap()).clone();
    let (e, l, v, c) = (col("entity"), col("label"), col("value"), col("count"));
    let e = e.as_primitive::<arrow::datatypes::UInt64Type>();
    let l = l.as_primitive::<arrow::datatypes::TimestampNanosecondType>();
    let v = v.as_primitive::<arrow::datatypes::Float64Type>();
    let c = c.as_primitive::<arrow::datatypes::Int64Type>();
    let mut out: Vec<(u64, i64, f64, i64)> = (0..b.num_rows()).map(|i| (e.value(i), l.value(i), v.value(i), c.value(i))).collect();
    out.sort_by_key(|a| (a.0, a.1));
    out
}

/// E-221: over each entity's own buckets an answer is at the entity's own
/// labels alone, and is `abt-agg` over its rows after the label's open and
/// at or before the label, in time order, bit for bit; the buckets of the
/// calendar's labels taken together (the pass before 1.5) are other rows.
/// The one row received after its own session's barrier is the one inexact
/// row, though it precedes the next label of the calendar.
#[test]
fn the_pass_over_each_entitys_own_buckets_is_abt_agg_over_its_own_sessions() {
    let mut o = own_store(None);
    for function in ["first", "last", "max", "min", "sum", "mean", "count"] {
        let f = Function::parse(function, None).unwrap();
        let a = aggregate(&mut o.store, &o.view, &own_request(function, true)).unwrap();
        let got = answer_rows(&o.store, &a.version);
        let mut want = Vec::new();
        for (entity, sessions) in &o.sessions {
            for &(open, label) in sessions {
                let xs: Vec<f64> = o.rows.iter().filter(|r| r.0 == *entity && r.1 > open && r.1 <= label).map(|r| r.3).collect();
                if xs.is_empty() {
                    continue;
                }
                let v = reduce(f, Mode::TwoPass, &[&xs]).unwrap().unwrap();
                want.push((*entity, label, v, xs.len() as i64));
            }
        }
        assert_eq!(got.len(), want.len(), "{}", function);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!((g.0, g.1, g.2.to_bits(), g.3), (w.0, w.1, w.2.to_bits(), w.3), "{}", function);
        }
        assert_eq!(a.inexact_rows, 1, "{}: the row received after its session's barrier", function);
        // The calendar's labels together cut other buckets: the first's
        // session is cut by the third's label inside it.
        let together = aggregate(&mut o.store, &o.view, &own_request(function, false)).unwrap();
        assert_ne!(answer_rows(&o.store, &together.version), got, "{}", function);
        assert_ne!(together.version, a.version, "{}", function);
    }
    let _ = o.late;
}

/// A request of own buckets without the relation of their labels, or of a
/// window that is no bucket, is refused.
#[test]
fn own_buckets_need_their_labels_and_a_bucket_window() {
    let mut o = own_store(None);
    let mut bare = o.view.clone();
    bare.versions.retain(|r, _| !r.ends_with(".own_label"));
    assert!(aggregate(&mut o.store, &bare, &own_request("last", true))
        .unwrap_err()
        .to_string()
        .contains("names the relation of their labels"));
    let mut rows = own_request("last", true);
    rows.window = WindowKind::Rows;
    rows.n = 3;
    rows.bucket = None;
    assert!(aggregate(&mut o.store, &o.view, &rows).unwrap_err().to_string().contains("own buckets are a bucket window's"));
}

/// Protocol 1.5's `ordered`: a value the order leaves out (a NaN, the
/// negative zero) is an inexact row when the request asks, and only then;
/// an infinity is ordered; the request is a cache object of its own.
#[test]
fn a_value_the_order_leaves_out_is_inexact_when_the_request_asks() {
    for (odd, inexact) in [(None, 0), (Some(f64::NAN), 1), (Some(-0.0), 1), (Some(0.0), 0), (Some(f64::INFINITY), 0), (Some(f64::NEG_INFINITY), 0)] {
        let mut o = own_store(odd);
        let plain = own_request("max", true);
        let mut ordered = plain.clone();
        ordered.ordered = Some(true);
        let a = aggregate(&mut o.store, &o.view, &plain).unwrap();
        let b = aggregate(&mut o.store, &o.view, &ordered).unwrap();
        assert_eq!(a.inexact_rows, 1, "{:?}", odd);
        assert_eq!(b.inexact_rows, 1 + inexact, "{:?}", odd);
        assert_ne!(a.key, b.key);
    }
}
