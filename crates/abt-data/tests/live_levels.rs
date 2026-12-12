//! A session's levels (08-levels, L-10; ERRATA E-226) on a synthetic feed
//! and a clock running 60 times the wall clock: minute bars of two names,
//! a decision calendar of three-minute labels, and the levels of an
//! executor (the sum of the volume, the last close, the ordered maximum of
//! the high and its last) made by the live stream as each decision barrier
//! is emitted.
//!
//! - the live stream is the replay of what it recorded, seq for seq, for a
//!   clean session, one with a late row, one with a value the order leaves
//!   out, and one with both in one bucket;
//! - a covered relation's rows take their places and are not sent, but for
//!   the late ones, which have the seq of their places;
//! - a level row is the aggregate pass's answer over the rows received by
//!   its instant, and after a late row the bucket's last row is the pass's
//!   over the bucket with it;
//! - a bucket with an inexact row has no level row and its rows are in the
//!   cover's `rows` relation;
//! - a stream that makes levels wakes once a decision bar.
//!
//! And for the replay clock alone, over a store of rows received at shared
//! instants and weeks late: the stream that covers a counted relation is
//! the stream of them all less that relation's rows that are not late.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use abt_data::adapters::{Feed, Fetched};
use abt_data::agg::{aggregate, answer};
use abt_data::live::{clock_rows, clock_schema, Clock, ScaledClock, SyntheticFeed};
use abt_data::query::ResolvedView;
use abt_data::resolver::Sources;
use abt_data::service::{inproc, DataService};
use abt_data::stream::{resolve, Stream};
use abt_data::{DataError, Store};
use abt_wire::generated::abt::wire::{AggregateRequest, ClockSource, Grouping, Layer, LiveCover, LiveLevel, Message, Numerics, ReceiptFilter, StreamSpec, SubscribeRequest, VersionRef, WindowKind};
use abt_wire::rpc::Client;
use arrow::array::{Array, ArrayRef, AsArray, Float64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt32Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Float64Type, Int64Type, Schema, TimeUnit, TimestampNanosecondType, UInt32Type, UInt64Type};

const MIN: i64 = 60_000_000_000;
const RATE: f64 = 60.0;
const GRACE: i64 = 10_000_000_000;

/// The relations the stream reads through levels, with their value column.
const COVERED: [(&str, &str); 3] = [("equity.close", "P"), ("equity.high", "H"), ("equity.volume", "V")];

fn t(s: &str) -> i64 {
    abt_wire::scalar::parse_timestamp(s).unwrap()
}

/// What a feed does to one name's bars: the bar of a label held back until
/// an instant, and the high of a label made a NaN.
#[derive(Clone, Copy, Debug, Default)]
struct Odd {
    hold: Option<(usize, i64, i64)>,
    nan: Option<(usize, i64)>,
}

/// The synthetic feed with its oddities.
struct OddFeed {
    inner: SyntheticFeed,
    clock: Arc<dyn Clock>,
    odd: Odd,
    held: Option<Fetched>,
}

/// The rows of a fetch at the given positions of every relation.
fn rows_of(f: &Fetched, keep: &[u32]) -> Fetched {
    let idx = UInt32Array::from(keep.to_vec());
    Fetched {
        relations: f.relations.iter().map(|(n, b)| (n.clone(), arrow::compute::take_record_batch(b, &idx).unwrap())).collect(),
        securities: Vec::new(),
        ..f.clone()
    }
}

impl Feed for OddFeed {
    fn next(&mut self) -> Result<Option<Fetched>, DataError> {
        // The bar held back arrives once its instant has passed.
        if let (Some((_, _, release)), true) = (self.odd.hold, self.held.is_some()) {
            if self.clock.now() >= release {
                return Ok(self.held.take());
            }
        }
        let Some(mut f) = self.inner.next()? else {
            if let (Some((_, _, release)), true) = (self.odd.hold, self.held.is_some()) {
                self.clock.sleep_until(release);
            }
            return Ok(self.held.take());
        };
        let label = f.relations[0].1.column_by_name("T").unwrap().as_primitive::<TimestampNanosecondType>().value(0);
        let names = f.relations[0].1.num_rows() as u32;
        if let Some((name, _)) = self.odd.nan.filter(|n| n.1 == label) {
            for (relation, b) in f.relations.iter_mut().filter(|(r, _)| r == "equity.high") {
                let at = b.schema().index_of("H").unwrap();
                let mut high: Vec<f64> = b.column(at).as_primitive::<Float64Type>().values().to_vec();
                high[name] = f64::NAN;
                let mut cols = b.columns().to_vec();
                cols[at] = Arc::new(Float64Array::from(high));
                *b = RecordBatch::try_new(b.schema(), cols).unwrap();
                let _ = relation;
            }
        }
        if let Some((name, _, _)) = self.odd.hold.filter(|h| h.1 == label) {
            self.held = Some(rows_of(&f, &[name as u32]));
            f = rows_of(&f, &(0..names).filter(|&i| i as usize != name).collect::<Vec<_>>());
        }
        Ok(Some(f))
    }
}

/// The minute bars of a session: three decision bars.
const BARS: i64 = 9;

/// A session of nine one-minute bars of two names from 14:31, recording, on
/// a clock that starts a minute before the first; both calendars' barriers
/// wait ten seconds, and a bar arrives 50 ms after its close.
fn session(tag: &str, odd: Odd) -> (Arc<DataService>, Vec<i64>, abt_data::live::Recording) {
    session_waiting(tag, odd, GRACE)
}

/// `session`, a decision bar's barrier waiting `decision` for its bars.
fn session_waiting(tag: &str, odd: Odd, decision: i64) -> (Arc<DataService>, Vec<i64>, abt_data::live::Recording) {
    let labels: Vec<i64> = (1..=BARS).map(|k| t("2024-03-11T14:30:00") + k * MIN).collect();
    let clock: Arc<dyn Clock> = Arc::new(ScaledClock::new(labels[0] - MIN, RATE));
    let grace: BTreeMap<String, i64> = [("base".to_string(), GRACE), ("3m".to_string(), decision)].into_iter().collect();
    let svc = DataService::with_clock(Store::temporary(tag).unwrap(), Sources::store_only(), clock.clone(), grace);
    let inner = SyntheticFeed::new(clock.clone(), &["AAA", "BBB"], labels.clone(), 50_000_000, 7);
    svc.open_session("s1", "synthetic", &inner.prelude().unwrap(), &labels).unwrap();
    let feed = OddFeed { inner, clock, odd, held: None };
    let h = svc.record("s1", "synthetic", Box::new(feed));
    (svc, labels, h)
}

/// The decision labels: every third minute.
fn decisions(labels: &[i64]) -> Vec<i64> {
    labels.iter().copied().filter(|l| (l - t("2024-03-11T14:30:00")) % (3 * MIN) == 0).collect()
}

/// A subscriber's planned clock: the base labels, then the decision
/// calendar's, put as `kernel.<run>.calendar_label`.
fn planned(svc: &DataService, run: &str, labels: &[i64], with_decisions: bool) -> VersionRef {
    let name = format!("kernel.{}.calendar_label", run);
    let mut rows: Vec<(&str, i64, i64)> = labels.iter().map(|&l| ("base", l, l)).collect();
    if with_decisions {
        rows.extend(decisions(labels).into_iter().map(|l| ("3m", l, l)));
    }
    let (version, _) = svc.store_mut().put(&clock_schema(&name, "kernel"), &[clock_rows(&rows).unwrap()], "put").unwrap();
    VersionRef { relation: name, version }
}

fn subscribe(c: &Client, spec: StreamSpec, from_seq: u64) -> Result<Vec<RecordBatch>, String> {
    let mut reply = c
        .call(Message::SubscribeRequest(Box::new(SubscribeRequest {
            spec: Box::new(spec),
            from_seq,
            paced: false,
            to_seq: None,
            with_index: false,
        })))
        .unwrap();
    match reply.message() {
        Ok(Message::SubscribeResponse(_)) => {}
        Ok(m) => panic!("no subscription: {:?}", m),
        Err(e) => return Err(e.to_string()),
    }
    let Message::TableFollows(_) = reply.message().unwrap() else { panic!("no events") };
    Ok(reply.table().unwrap().1)
}

/// An event as a test reads it: its seq, kind, relation, instrument, times
/// and the values of its relation's columns, floats by their bits.
#[derive(Clone, Debug, PartialEq)]
struct Ev {
    seq: u64,
    kind: String,
    relation: String,
    entity: Option<u64>,
    t: Option<i64>,
    r: Option<i64>,
    calendar: String,
    label: Option<i64>,
    at: Option<i64>,
    values: Vec<(String, String)>,
}

fn evs(batches: &[RecordBatch]) -> Vec<Ev> {
    let mut out = Vec::new();
    for b in batches {
        let text = |n: &str| -> ArrayRef { arrow::compute::cast(b.column_by_name(n).unwrap(), &DataType::Utf8).unwrap() };
        let time = |n: &str| -> Vec<Option<i64>> {
            let c = arrow::compute::cast(b.column_by_name(n).unwrap(), &DataType::Timestamp(TimeUnit::Nanosecond, None)).unwrap();
            c.as_primitive::<TimestampNanosecondType>().iter().collect()
        };
        let seq = b.column_by_name("seq").unwrap().as_primitive::<UInt64Type>();
        let entity = b.column_by_name("entity").unwrap().as_primitive::<UInt64Type>();
        let (kind, relation, calendar) = (text("kind"), text("relation"), text("calendar"));
        let (kind, relation, calendar) = (kind.as_string::<i32>(), relation.as_string::<i32>(), calendar.as_string::<i32>());
        let (tt, rr, label, at) = (time("t"), time("r"), time("label"), time("at"));
        let schema = b.schema();
        for i in 0..b.num_rows() {
            let rel = if relation.is_null(i) { String::new() } else { relation.value(i).to_string() };
            let mut values = Vec::new();
            for (j, f) in schema.fields().iter().enumerate() {
                let Some(col) = f.name().strip_prefix(&format!("{}.", rel)).filter(|_| !rel.is_empty()) else {
                    continue;
                };
                let a = b.column(j);
                let v = if a.is_null(i) {
                    "null".to_string()
                } else if let Some(x) = a.as_primitive_opt::<Float64Type>() {
                    format!("{:016x}", x.value(i).to_bits())
                } else {
                    arrow::util::display::array_value_to_string(a, i).unwrap()
                };
                values.push((col.to_string(), v));
            }
            out.push(Ev {
                seq: seq.value(i),
                kind: kind.value(i).to_string(),
                relation: rel,
                entity: (!entity.is_null(i)).then(|| entity.value(i)),
                t: tt[i],
                r: rr[i],
                calendar: if calendar.is_null(i) { String::new() } else { calendar.value(i).to_string() },
                label: label[i],
                at: at[i],
                values,
            });
        }
    }
    out
}

fn request(relation: &str, column: &str, function: &str, ordered: bool) -> AggregateRequest {
    AggregateRequest {
        relation: relation.into(),
        column: column.into(),
        second_column: None,
        function: function.into(),
        level: None,
        window: WindowKind::Bucket,
        n: 0,
        min: Some(1),
        span: None,
        bucket: Some("3m".into()),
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
        ordered: ordered.then_some(true),
        own_buckets: None,
    }
}

/// The levels of a run: each request and the relation its rows go to.
fn levels(run: &str) -> Vec<LiveLevel> {
    [
        ("equity.volume", "V", "sum", false, "volume_sum"),
        ("equity.close", "P", "last", false, "close_last"),
        ("equity.high", "H", "max", true, "high_max"),
        ("equity.high", "H", "last", false, "high_last"),
    ]
    .into_iter()
    .map(|(relation, column, function, ordered, into)| LiveLevel {
        request: Box::new(request(relation, column, function, ordered)),
        into: format!("kernel.{}.level.{}", run, into),
    })
    .collect()
}

fn rows_relation(run: &str, relation: &str) -> String {
    format!("kernel.{}.rows.{}", run, relation.replace('.', "_"))
}

fn covers(run: &str) -> Vec<LiveCover> {
    COVERED
        .iter()
        .map(|(relation, _)| LiveCover {
            relation: relation.to_string(),
            calendar: "3m".into(),
            rows: rows_relation(run, relation),
        })
        .collect()
}

/// The session's version of each relation named.
fn current(svc: &DataService, names: &[String]) -> Vec<VersionRef> {
    let st = svc.store();
    names
        .iter()
        .map(|r| VersionRef {
            relation: r.clone(),
            version: st.registry.current(r, Some("s1")).unwrap_or_else(|| panic!("no `{}`", r)).to_string(),
        })
        .collect()
}

/// The relations a run's levels make: each level's, each cover's rows.
fn made(run: &str) -> Vec<String> {
    levels(run).into_iter().map(|l| l.into).chain(covers(run).into_iter().map(|c| c.rows)).collect()
}

/// A spec over the session: `carried` and the clock sent, `counted`
/// counted, with the run's covers when asked.
fn spec_of(svc: &DataService, run: &str, clock: VersionRef, live: bool, carried: &[String], counted: &[String], leveled: bool) -> StreamSpec {
    let mut relations = current(svc, carried);
    relations.push(clock);
    StreamSpec {
        relations: Some(relations),
        binding: None,
        calendars: Some(vec!["base".into(), "3m".into()]),
        receipt_filter: None,
        clock: if live { ClockSource::Live } else { ClockSource::Replay },
        session: live.then(|| "s1".to_string()),
        entities: None,
        from: None,
        whole: None,
        counted: (!counted.is_empty()).then(|| current(svc, counted)),
        levels: (leveled && live).then(|| levels(run)),
        covers: leveled.then(|| covers(run)),
    }
}

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// A level relation's rows, every revision: (entity, label, value, count,
/// error, r), in (label, entity, r) order.
type LevelRow = (u64, i64, Option<f64>, i64, Option<String>, i64);

fn level_rows(svc: &DataService, relation: &str) -> Vec<LevelRow> {
    let st = svc.store();
    let version = st.registry.current(relation, Some("s1")).unwrap().to_string();
    let b = st.read_all(&version).unwrap();
    let col = |n: &str| b.column_by_name(n).unwrap().clone();
    let (entity, label, value, count, error, r) = (col("entity"), col("label"), col("value"), col("count"), col("error"), col("r"));
    let (entity, label, r) = (
        entity.as_primitive::<UInt64Type>(),
        label.as_primitive::<TimestampNanosecondType>(),
        r.as_primitive::<TimestampNanosecondType>(),
    );
    let (value, count, error) = (value.as_primitive::<Float64Type>(), count.as_primitive::<Int64Type>(), error.as_primitive::<UInt32Type>());
    let mut out: Vec<LevelRow> = (0..b.num_rows())
        .map(|i| {
            (
                entity.value(i),
                label.value(i),
                (!value.is_null(i)).then(|| value.value(i)),
                count.value(i),
                (!error.is_null(i)).then(|| st.registry.label_text(error.value(i)).unwrap().to_string()),
                r.value(i),
            )
        })
        .collect();
    out.sort_by_key(|x| (x.1, x.0, x.5));
    out
}

/// A bar relation's rows under the session: (entity, t, value bits, r).
fn bar_rows(svc: &DataService, relation: &str, column: &str) -> Vec<(u64, i64, u64, i64)> {
    let st = svc.store();
    let version = st.registry.current(relation, Some("s1")).unwrap().to_string();
    let b = st.read_all(&version).unwrap();
    let col = |n: &str| b.column_by_name(n).unwrap().clone();
    let (a, tt, x, r) = (col("A"), col("T"), col(column), col("r"));
    let (a, tt, x, r) = (
        a.as_primitive::<UInt64Type>(),
        tt.as_primitive::<TimestampNanosecondType>(),
        x.as_primitive::<Float64Type>(),
        r.as_primitive::<TimestampNanosecondType>(),
    );
    let mut out: Vec<(u64, i64, u64, i64)> = (0..b.num_rows()).map(|i| (a.value(i), tt.value(i), x.value(i).to_bits(), r.value(i))).collect();
    out.sort();
    out
}

/// An answer of the pass: at (entity, label), the value's bits and the
/// rows counted.
type Answer = BTreeMap<(u64, i64), (u64, i64)>;

/// What the aggregate pass answers a request at (entity, label) over the
/// session's rows received by `r_max` (every row when none), with the
/// recorded clock: the value's bits and the rows counted.
fn pass_at(svc: &DataService, run: &str, request: &AggregateRequest, r_max: Option<i64>) -> Answer {
    let mut st = svc.store_mut();
    let mut view = ResolvedView::default();
    for rel in [request.relation.clone(), format!("kernel.{}.clock", run)] {
        let v = st.registry.current(&rel, Some("s1")).unwrap().to_string();
        view.versions.insert(rel, v);
    }
    let asked = AggregateRequest {
        receipt_filter: r_max.map(|r| Box::new(ReceiptFilter { r_max: Some(r) })),
        ..request.clone()
    };
    let a = aggregate(&mut st, &view, &asked).unwrap();
    let b = answer(&st, &a.version).unwrap();
    let col = |n: &str| b.column_by_name(n).unwrap().clone();
    let (entity, label, value, count) = (col("entity"), col("label"), col("value"), col("count"));
    let (entity, label) = (entity.as_primitive::<UInt64Type>(), label.as_primitive::<TimestampNanosecondType>());
    let (value, count) = (value.as_primitive::<Float64Type>(), count.as_primitive::<Int64Type>());
    (0..b.num_rows()).map(|i| ((entity.value(i), label.value(i)), (value.value(i).to_bits(), count.value(i)))).collect()
}

/// A finished session with its levels: the live stream's events, the
/// replay's over what it recorded, the stream of every relation, and the
/// two names' ids.
struct Run {
    svc: Arc<DataService>,
    labels: Vec<i64>,
    live: Vec<Ev>,
    whole: Vec<Ev>,
    ids: [u64; 2],
}

const RUN: &str = "r1";

/// Runs a session with its oddities and a live stream that carries the
/// open, counts the low, and reads the close, the high and the volume
/// through levels; asserts that the live stream is the replay of what it
/// recorded, and that it is the stream of every relation less the counted
/// rows that are not late rows of a covered relation, seq for seq.
fn run(tag: &str, odd: Odd) -> Run {
    run_waiting(tag, odd, GRACE)
}

/// `run`, a decision bar's barrier waiting `decision` for its bars.
fn run_waiting(tag: &str, odd: Odd, decision: i64) -> Run {
    let (svc, labels, recorder) = session_waiting(tag, odd, decision);
    let c = Client::connect(inproc(&svc), Layer::Kernel, "test").unwrap();
    let plan = planned(&svc, RUN, &labels, true);
    let counted = names(&["equity.close", "equity.high", "equity.low", "equity.volume"]);
    // The relations the levels make are not there before the stream opens:
    // the live spec names them with versions it does not read.
    let mut live_spec = spec_of(&svc, RUN, plan, true, &names(&["equity.open"]), &counted, true);
    let relations = live_spec.relations.as_mut().unwrap();
    relations.extend(made(RUN).into_iter().map(|relation| VersionRef { relation, version: String::new() }));
    let live = evs(&subscribe(&c, live_spec, 0).unwrap());
    let state = recorder.join().unwrap().unwrap();
    assert_eq!(state.error, None);
    assert_eq!(state.rows, BARS as u64 * 10, "{:?}", state);
    let mut carried = names(&["equity.open"]);
    carried.extend(made(RUN));
    let recorded = || VersionRef {
        relation: format!("kernel.{}.clock", RUN),
        version: svc.store().registry.current(&format!("kernel.{}.clock", RUN), Some("s1")).unwrap().to_string(),
    };
    // The acceptance: the replay of the recorded session is the live
    // stream, seq for seq.
    let replay = evs(&subscribe(&c, spec_of(&svc, RUN, recorded(), false, &carried, &counted, true), 0).unwrap());
    assert_eq!(replay.len(), live.len());
    for (a, b) in live.iter().zip(&replay) {
        assert_eq!(a, b);
    }
    // The stream of every relation numbers every place.
    let mut all = carried.clone();
    all.extend(counted.iter().cloned());
    let whole = evs(&subscribe(&c, spec_of(&svc, RUN, recorded(), false, &all, &[], false), 0).unwrap());
    assert!(whole.iter().enumerate().all(|(i, e)| e.seq == i as u64 + 1));
    // A covered relation's row is sent when it was received after the
    // barrier of the first decision label at or after its time.
    let barrier_at: BTreeMap<i64, i64> = whole.iter().filter(|e| e.kind == "barrier" && e.calendar == "3m").map(|e| (e.label.unwrap(), e.at.unwrap())).collect();
    let late = |e: &Ev| COVERED.iter().any(|(rel, _)| *rel == e.relation) && barrier_at.range(e.t.unwrap()..).next().is_some_and(|(_, at)| e.r.unwrap() > *at);
    let want: Vec<Ev> = whole.iter().filter(|e| !counted.contains(&e.relation) || late(e)).cloned().collect();
    assert_eq!(want.len(), live.len());
    for (a, b) in live.iter().zip(&want) {
        assert_eq!(
            (a.seq, &a.kind, &a.relation, a.entity, a.t, a.r, &a.calendar, a.label, a.at),
            (b.seq, &b.kind, &b.relation, b.entity, b.t, b.r, &b.calendar, b.label, b.at)
        );
        assert_eq!(a.values, b.values, "seq {}", a.seq);
    }
    // The names' ids: the first bar opens at 100 and at 110.
    let id_of = |open: f64| {
        whole
            .iter()
            .find(|e| e.relation == "equity.open" && e.t == Some(labels[0]) && e.values.iter().any(|(_, v)| *v == format!("{:016x}", open.to_bits())))
            .unwrap()
            .entity
            .unwrap()
    };
    let ids = [id_of(100.0), id_of(110.0)];
    Run { svc, labels, live, whole, ids }
}

impl Run {
    /// The rows of the covered relations the live stream sent.
    fn sent_of_covered(&self) -> Vec<&Ev> {
        self.live.iter().filter(|e| COVERED.iter().any(|(rel, _)| *rel == e.relation)).collect()
    }

    /// The instant the barrier of a decision label was emitted at.
    fn decided_at(&self, label: i64) -> i64 {
        self.live.iter().find(|e| e.kind == "barrier" && e.calendar == "3m" && e.label == Some(label)).unwrap().at.unwrap()
    }

    /// Every level row with a value is the pass's answer over the rows
    /// received by the row's instant, bit for bit.
    fn levels_are_the_passes(&self) {
        for l in levels(RUN) {
            let mut passes: BTreeMap<i64, Answer> = BTreeMap::new();
            for (entity, label, value, count, error, r) in level_rows(&self.svc, &l.into) {
                let Some(value) = value else {
                    assert!(error.is_some(), "{}: a row without a value says why", l.into);
                    continue;
                };
                assert_eq!(error, None);
                let pass = passes.entry(r).or_insert_with(|| pass_at(&self.svc, RUN, &l.request, Some(r)));
                assert_eq!(pass.get(&(entity, label)), Some(&(value.to_bits(), count)), "{} at ({}, {}) received at {}", l.into, entity, label, r);
            }
        }
    }
}

/// The level rows of a relation at (entity, label), in receipt order.
fn at_bucket(svc: &DataService, into: &str, entity: u64, label: i64) -> Vec<LevelRow> {
    level_rows(svc, into).into_iter().filter(|x| x.0 == entity && x.1 == label).collect()
}

fn into_of(name: &str) -> String {
    format!("kernel.{}.level.{}", RUN, name)
}

#[test]
fn a_clean_session_makes_its_levels_once_a_decision_bar_and_replays() {
    let run = run("live-levels-clean", Odd::default());
    let decided = decisions(&run.labels);
    assert_eq!(decided.len(), 3);
    // No row of a covered relation is sent, nor of the counted one.
    assert!(run.sent_of_covered().is_empty());
    assert!(run.live.iter().all(|e| e.relation != "equity.low"));
    // One wake a decision bar: the base barriers of its bucket are emitted
    // with it, at its instant, before it.
    let barriers: Vec<&Ev> = run.live.iter().filter(|e| e.kind == "barrier").collect();
    assert_eq!(barriers.len(), 12);
    let ats: BTreeSet<i64> = barriers.iter().map(|e| e.at.unwrap()).collect();
    assert_eq!(ats.len(), 3);
    for (k, &d) in decided.iter().enumerate() {
        let at = run.decided_at(d);
        assert!(at >= d + GRACE);
        let cycle: Vec<(&str, i64)> = barriers.iter().filter(|e| e.at == Some(at)).map(|e| (e.calendar.as_str(), e.label.unwrap())).collect();
        let base = &run.labels[3 * k..3 * k + 3];
        assert_eq!(cycle, vec![("base", base[0]), ("base", base[1]), ("base", base[2]), ("3m", d)]);
    }
    // Each level has a row a name and decision label, received at the
    // barrier's instant and sent before the cycle's first barrier; it is
    // the pass's answer.
    for l in levels(RUN) {
        let rows = level_rows(&run.svc, &l.into);
        assert_eq!(rows.len(), 6, "{}", l.into);
        for (entity, label, value, count, error, r) in rows {
            assert!(run.ids.contains(&entity));
            assert!(value.is_some() && error.is_none());
            assert_eq!(count, 3);
            assert_eq!(r, run.decided_at(label));
            let sent = run.live.iter().find(|e| e.relation == l.into && e.entity == Some(entity) && e.t == Some(label)).unwrap();
            let first = run.live.iter().find(|e| e.kind == "barrier" && e.at == Some(r)).unwrap();
            assert!(sent.seq < first.seq && sent.r == Some(r));
        }
    }
    run.levels_are_the_passes();
    // No bucket is on rows.
    for c in covers(RUN) {
        assert!(run.live.iter().all(|e| e.relation != c.rows));
    }
}

#[test]
fn a_late_row_is_sent_where_it_stands_and_its_bucket_is_made_again() {
    let (name, label) = (0usize, t("2024-03-11T14:32:00"));
    let run = run(
        "live-levels-late",
        Odd {
            hold: Some((name, label, t("2024-03-11T14:33:30"))),
            nan: None,
        },
    );
    let (entity, decided) = (run.ids[name], decisions(&run.labels));
    let (first, second) = (run.decided_at(decided[0]), run.decided_at(decided[1]));
    // The late rows alone are sent of the covered relations: the name's
    // bar of 14:32 in each, received after its bucket's barrier, with the
    // seq of its place: the events of the session's relations and of the
    // clock before it, and the rows the levels made before it.
    let sent = run.sent_of_covered();
    assert_eq!(sent.len(), 3);
    let original = ["equity.open", "equity.close", "equity.high", "equity.low", "equity.volume"];
    for e in &sent {
        assert_eq!((e.entity, e.t), (Some(entity), Some(label)));
        assert!(e.r.unwrap() > first && e.r.unwrap() < second);
        let before: Vec<&Ev> = run
            .whole
            .iter()
            .take_while(|w| !(w.relation == e.relation && w.entity == e.entity && w.t == e.t && w.r == e.r))
            .collect();
        let of_session = before.iter().filter(|w| w.kind == "barrier" || original.contains(&w.relation.as_str())).count();
        let of_levels = before.iter().filter(|w| w.relation.starts_with("kernel.")).count();
        assert_eq!(of_session + of_levels, before.len());
        assert_eq!(e.seq, (of_session + of_levels) as u64 + 1);
    }
    assert!(run.live.iter().all(|e| e.relation != "equity.low"));
    // The bucket was made from two rows at its barrier and again from
    // three at the next cycle; the last row is the pass's over them all.
    run.levels_are_the_passes();
    for l in levels(RUN) {
        let rows = at_bucket(&run.svc, &l.into, entity, decided[0]);
        assert_eq!(rows.iter().map(|x| (x.3, x.5)).collect::<Vec<_>>(), vec![(2, first), (3, second)], "{}", l.into);
        let last = rows.last().unwrap();
        let pass = pass_at(&run.svc, RUN, &l.request, None);
        assert_eq!(pass.get(&(entity, decided[0])), Some(&(last.2.unwrap().to_bits(), last.3)), "{}", l.into);
        // The other name's bucket is made once.
        assert_eq!(at_bucket(&run.svc, &l.into, run.ids[1], decided[0]).len(), 1);
    }
    let volume = at_bucket(&run.svc, &into_of("volume_sum"), entity, decided[0]);
    assert_eq!((volume[0].2, volume[1].2), (Some(2000.0), Some(3000.0)));
    for c in covers(RUN) {
        assert!(run.live.iter().all(|e| e.relation != c.rows));
    }
}

#[test]
fn a_bucket_with_a_value_the_order_leaves_out_has_no_level_and_its_rows_are_carried() {
    let (name, label) = (1usize, t("2024-03-11T14:35:00"));
    let run = run("live-levels-nan", Odd { hold: None, nan: Some((name, label)) });
    let (entity, other, decided) = (run.ids[name], run.ids[0], decisions(&run.labels));
    let second = run.decided_at(decided[1]);
    assert!(run.sent_of_covered().is_empty());
    // No level of the high has a row of the bucket, the ordered maximum's
    // nor the last's; the other name's bucket has both, and the bucket's
    // levels of the other relations are made.
    for into in ["high_max", "high_last"] {
        assert!(at_bucket(&run.svc, &into_of(into), entity, decided[1]).is_empty(), "{}", into);
        assert_eq!(at_bucket(&run.svc, &into_of(into), other, decided[1]).len(), 1, "{}", into);
        assert_eq!(at_bucket(&run.svc, &into_of(into), entity, decided[0]).len(), 1, "{}", into);
    }
    for into in ["volume_sum", "close_last"] {
        assert_eq!(at_bucket(&run.svc, &into_of(into), entity, decided[1]).len(), 1, "{}", into);
    }
    run.levels_are_the_passes();
    // The bucket's rows of the high are in the cover's relation, received
    // at the barrier's instant, and the stream carries them before it.
    let high = bar_rows(&run.svc, "equity.high", "H");
    let want: Vec<(u64, i64, u64, i64)> = high
        .iter()
        .filter(|x| x.0 == entity && x.1 > decided[0] && x.1 <= decided[1])
        .map(|x| (x.0, x.1, x.2, second))
        .collect();
    assert_eq!(want.len(), 3);
    assert!(want.iter().any(|x| f64::from_bits(x.2).is_nan()));
    assert_eq!(bar_rows(&run.svc, &rows_relation(RUN, "equity.high"), "H"), want);
    let carried: Vec<&Ev> = run.live.iter().filter(|e| e.relation == rows_relation(RUN, "equity.high")).collect();
    assert_eq!(carried.len(), 3);
    assert!(carried.iter().all(|e| e.entity == Some(entity) && e.r == Some(second)));
    for rel in ["equity.close", "equity.volume"] {
        assert!(run.live.iter().all(|e| e.relation != rows_relation(RUN, rel)));
    }
}

/// A decision bar whose barrier does not wait for its last minute's: here
/// it is due ten seconds before its label, when that minute's bar is not
/// there yet. A run on rows reads a bucket at the labels its stream has
/// closed, whatever rows it holds beyond them, and a level over every row
/// received is not that: a bucket closed before the barrier of one of its
/// own labels has no level and is carried as its rows, the minute that
/// follows its barrier with them (L-10.3). The stream is still the replay
/// of what it recorded and the stream of every relation less the counted
/// rows (`run_waiting`).
#[test]
fn a_bucket_closed_before_the_barrier_of_one_of_its_labels_is_carried_as_its_rows() {
    let run = run_waiting("live-levels-early", Odd::default(), -GRACE);
    let seq_of = |calendar: &str, label: i64| run.live.iter().find(|e| e.kind == "barrier" && e.calendar == calendar && e.label == Some(label)).unwrap().seq;
    for d in decisions(&run.labels) {
        assert!(seq_of("3m", d) < seq_of("base", d), "the bar of {} is emitted before its last minute's barrier", d);
        let at = run.decided_at(d);
        assert!(at < d);
        for entity in run.ids {
            for l in levels(RUN) {
                assert!(at_bucket(&run.svc, &l.into, entity, d).is_empty(), "{} at {}", l.into, d);
            }
            for (rel, column) in COVERED {
                let carried: Vec<(u64, i64, u64, i64)> = bar_rows(&run.svc, &rows_relation(RUN, rel), column)
                    .into_iter()
                    .filter(|x| x.0 == entity && x.1 > d - 3 * MIN && x.1 <= d)
                    .collect();
                // The two minutes before the last come at the barrier's
                // instant; the last, received after it, at a later cycle's
                // where there is one.
                let with_it: Vec<i64> = carried.iter().filter(|x| x.3 == at).map(|x| x.1).collect();
                assert_eq!(with_it, vec![d - 2 * MIN, d - MIN], "{} at {}: {:?}", rel, d, carried);
                assert!(carried.iter().all(|x| x.3 >= at && (x.3 == at || x.1 == d)), "{} at {}: {:?}", rel, d, carried);
            }
        }
    }
    // No level was made at all.
    for l in levels(RUN) {
        assert!(level_rows(&run.svc, &l.into).is_empty(), "{}", l.into);
    }
}

#[test]
fn a_late_row_the_order_leaves_out_takes_its_bucket_to_rows() {
    // The bar held back is the one whose high is a NaN: the bucket is made
    // at its barrier from the two other rows, and is inexact once the late
    // row is in.
    let (name, label) = (0usize, t("2024-03-11T14:32:00"));
    let run = run(
        "live-levels-both",
        Odd {
            hold: Some((name, label, t("2024-03-11T14:33:30"))),
            nan: Some((name, label)),
        },
    );
    let (entity, decided) = (run.ids[name], decisions(&run.labels));
    let (first, second) = (run.decided_at(decided[0]), run.decided_at(decided[1]));
    assert_eq!(run.sent_of_covered().len(), 3);
    run.levels_are_the_passes();
    // Each level of the high: its row at the barrier, then a row without a
    // value at the next cycle.
    for into in ["high_max", "high_last"] {
        let rows = at_bucket(&run.svc, &into_of(into), entity, decided[0]);
        assert_eq!(rows.len(), 2, "{}", into);
        assert!(rows[0].2.is_some() && rows[0].4.is_none() && rows[0].5 == first);
        assert_eq!((rows[1].2, rows[1].4.as_deref(), rows[1].5), (None, Some("inexact"), second), "{}", into);
        assert_eq!(at_bucket(&run.svc, &into_of(into), run.ids[1], decided[0]).len(), 1);
    }
    // The other relations' levels of the bucket are made again, exact.
    for into in ["volume_sum", "close_last"] {
        let rows = at_bucket(&run.svc, &into_of(into), entity, decided[0]);
        assert_eq!(
            rows.iter().map(|x| (x.2.is_some(), x.3, x.5)).collect::<Vec<_>>(),
            vec![(true, 2, first), (true, 3, second)],
            "{}",
            into
        );
    }
    // The bucket's three rows of the high are carried, received at the
    // cycle that found it inexact.
    let high = bar_rows(&run.svc, "equity.high", "H");
    let want: Vec<(u64, i64, u64, i64)> = high.iter().filter(|x| x.0 == entity && x.1 <= decided[0]).map(|x| (x.0, x.1, x.2, second)).collect();
    assert_eq!(want.len(), 3);
    assert_eq!(bar_rows(&run.svc, &rows_relation(RUN, "equity.high"), "H"), want);
}

#[test]
fn a_late_row_of_a_bucket_on_rows_is_carried_with_them() {
    // The bucket holds a NaN at its barrier and is on rows; the bar held
    // back joins its rows at the next cycle.
    let (name, held, odd) = (0usize, t("2024-03-11T14:32:00"), t("2024-03-11T14:33:00"));
    let run = run(
        "live-levels-on-rows",
        Odd {
            hold: Some((name, held, t("2024-03-11T14:33:30"))),
            nan: Some((name, odd)),
        },
    );
    let (entity, decided) = (run.ids[name], decisions(&run.labels));
    let (first, second) = (run.decided_at(decided[0]), run.decided_at(decided[1]));
    assert_eq!(run.sent_of_covered().len(), 3);
    run.levels_are_the_passes();
    for into in ["high_max", "high_last"] {
        assert!(at_bucket(&run.svc, &into_of(into), entity, decided[0]).is_empty(), "{}", into);
        assert_eq!(at_bucket(&run.svc, &into_of(into), entity, decided[1]).len(), 1, "{}", into);
    }
    let high = bar_rows(&run.svc, "equity.high", "H");
    let mut want: Vec<(u64, i64, u64, i64)> = high
        .iter()
        .filter(|x| x.0 == entity && x.1 <= decided[0])
        .map(|x| (x.0, x.1, x.2, if x.1 == held { second } else { first }))
        .collect();
    want.sort();
    assert_eq!(want.len(), 3);
    assert_eq!(bar_rows(&run.svc, &rows_relation(RUN, "equity.high"), "H"), want);
}

#[test]
fn a_spec_whose_levels_do_not_fit_its_covers_is_refused() {
    let (svc, labels, recorder) = session("live-levels-refused", Odd::default());
    let c = Client::connect(inproc(&svc), Layer::Kernel, "test").unwrap();
    let plan = planned(&svc, RUN, &labels, true);
    let counted = names(&["equity.close", "equity.high", "equity.volume"]);
    let good = spec_of(&svc, RUN, plan, true, &names(&["equity.open"]), &counted, true);
    let refused = |change: &dyn Fn(&mut StreamSpec), from_seq: u64| -> String {
        let mut spec = good.clone();
        change(&mut spec);
        subscribe(&c, spec, from_seq).unwrap_err()
    };
    fn first(spec: &mut StreamSpec) -> &mut AggregateRequest {
        &mut spec.levels.as_mut().unwrap()[0].request
    }
    assert!(refused(&|s| first(s).window = WindowKind::Span, 0).contains("not a bucket window"));
    assert!(refused(&|s| first(s).group = Grouping::Whole, 0).contains("not a bucket window"));
    assert!(refused(&|s| first(s).bucket = Some("base".into()), 0).contains("is covered on `3m`"));
    assert!(refused(&|s| first(s).calendar = None, 0).contains("names no calendar"));
    assert!(refused(&|s| first(s).relation = "equity.open".into(), 0).contains("which no cover names"));
    assert!(refused(&|s| s.covers.as_mut().unwrap()[0].calendar = "5m".into(), 0).contains("emits no barrier of"));
    assert!(refused(&|s| s.counted.as_mut().unwrap().retain(|v| v.relation != "equity.close"), 0).contains("does not count"));
    assert!(refused(&|_| {}, 5).contains("is not resumed from a seq"));
    recorder.join().unwrap().unwrap();
}

// ---------------------------------------------------------------- replay

const DAY: i64 = 86_400 * 1_000_000_000;
const T0: i64 = 19_000 * DAY;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

fn ts(xs: Vec<i64>) -> ArrayRef {
    Arc::new(TimestampNanosecondArray::from(xs))
}

/// ERRATA E-226 on the replay clock: over rows received at instants they
/// share with each other and with the barriers, many of them weeks late,
/// the stream that covers a counted relation on a calendar is the stream of
/// every relation less that relation's rows received at or before the
/// barrier of the first label at or after their time, each event with its
/// seq; so is every part of it from a seq to a seq, and a relation counted
/// and not covered is counted whole.
#[test]
fn a_replay_sends_the_late_rows_of_a_covered_relation_with_their_seqs() {
    let ns = DataType::Timestamp(TimeUnit::Nanosecond, None);
    for seed in 1..=12u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut s = Store::temporary("live-levels-replay").unwrap();
        let mut versions = Vec::new();
        for (name, value) in [("equity.close", "P"), ("equity.high", "H"), ("equity.open", "O")] {
            let mut version = String::new();
            let mut received: BTreeSet<(u64, i64, i64)> = BTreeSet::new();
            for _ in 0..1 + rng.below(3) {
                let mut rows: Vec<(u64, i64, i64, f64)> = Vec::new();
                for _ in 0..30 + rng.below(60) {
                    let (a, at) = (1 + rng.below(3), T0 + rng.below(60) as i64 * DAY);
                    // Received at the day's barrier, at its noon, or days
                    // and weeks later, at a barrier's instant or between.
                    let r = match rng.below(4) {
                        0 => at + DAY - 1,
                        1 => at + rng.below(30) as i64 * DAY + DAY - 1,
                        2 => at + rng.below(30) as i64 * DAY + DAY / 2,
                        _ => at,
                    };
                    if received.insert((a, at, r)) {
                        rows.push((a, at, r, rng.below(1000) as f64));
                    }
                }
                let schema = Arc::new(Schema::new(vec![
                    Field::new("A", DataType::UInt64, false),
                    Field::new("T", ns.clone(), false),
                    Field::new(value, DataType::Float64, false),
                    Field::new("r", ns.clone(), false),
                ]));
                let batch = RecordBatch::try_new(
                    schema,
                    vec![
                        Arc::new(UInt64Array::from(rows.iter().map(|x| x.0).collect::<Vec<_>>())),
                        ts(rows.iter().map(|x| x.1).collect()),
                        Arc::new(Float64Array::from(rows.iter().map(|x| x.3).collect::<Vec<_>>())),
                        ts(rows.iter().map(|x| x.2).collect()),
                    ],
                )
                .unwrap();
                version = s.ingest(name, &[batch], "test", BTreeMap::new()).unwrap();
            }
            versions.push(VersionRef { relation: name.to_string(), version });
        }
        // A daily calendar and a weekly one, some days without a label; a
        // barrier is emitted at its day's last instant.
        let mut cal: Vec<(&str, i64, i64)> = Vec::new();
        for d in (0..100).step_by(1 + rng.below(2) as usize) {
            cal.push(("1d", T0 + d * DAY, T0 + d * DAY + DAY - 1));
            if d % 5 == 4 {
                cal.push(("1w", T0 + d * DAY, T0 + d * DAY + DAY - 1));
            }
        }
        let clock = RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("calendar", DataType::Utf8, false),
                Field::new("label", ns.clone(), false),
                Field::new("at", ns.clone(), false),
            ])),
            vec![
                Arc::new(StringArray::from(cal.iter().map(|x| x.0).collect::<Vec<_>>())),
                ts(cal.iter().map(|x| x.1).collect()),
                ts(cal.iter().map(|x| x.2).collect()),
            ],
        )
        .unwrap();
        s.ingest("calendar_label", &[clock], "test", BTreeMap::new()).unwrap();
        let spec = |carried: &[usize], counted: &[usize], covered: &[(usize, &str)]| StreamSpec {
            relations: Some(carried.iter().map(|&i| versions[i].clone()).collect()),
            binding: None,
            calendars: Some(vec!["1d".into(), "1w".into()]),
            receipt_filter: None,
            clock: ClockSource::Replay,
            session: None,
            entities: None,
            from: None,
            whole: None,
            counted: (!counted.is_empty()).then(|| counted.iter().map(|&i| versions[i].clone()).collect()),
            levels: None,
            covers: (!covered.is_empty()).then(|| {
                covered
                    .iter()
                    .map(|&(i, calendar)| LiveCover {
                        relation: versions[i].relation.clone(),
                        calendar: calendar.into(),
                        rows: format!("kernel.t.rows.{}", i),
                    })
                    .collect()
            }),
        };
        let read = |spec: &StreamSpec, from: u64, to: Option<u64>, max: usize| -> Vec<Ev> {
            let mut st = Stream::open(&s, resolve(&s, spec).unwrap()).unwrap();
            let mut batches = Vec::new();
            while let Some(b) = st.next_batch(&s, from, to, max).unwrap() {
                batches.push(b);
            }
            evs(&batches)
        };
        let whole = read(&spec(&[0, 1, 2], &[], &[]), 1, None, 1024);
        assert!(whole.iter().enumerate().all(|(i, e)| e.seq == i as u64 + 1));
        for (calendar, also_counted) in [("1w", false), ("1d", true), ("1w", true)] {
            // The close is covered; the high is carried, or counted whole.
            let barrier_at: BTreeMap<i64, i64> = cal.iter().filter(|x| x.0 == calendar).map(|x| (x.1, x.2)).collect();
            let late = |e: &Ev| barrier_at.range(e.t.unwrap()..).next().is_some_and(|(_, at)| e.r.unwrap() > *at);
            let want: Vec<&Ev> = whole
                .iter()
                .filter(|e| match e.relation.as_str() {
                    "equity.close" => late(e),
                    "equity.high" => !also_counted,
                    _ => true,
                })
                .collect();
            let sent_late = want.iter().filter(|e| e.relation == "equity.close").count();
            let all_close = whole.iter().filter(|e| e.relation == "equity.close").count();
            assert!(sent_late > 0 && sent_late < all_close, "seed {}: {} of {} late", seed, sent_late, all_close);
            let (carried, counted): (&[usize], &[usize]) = if also_counted { (&[2], &[0, 1]) } else { (&[1, 2], &[0]) };
            let covering = spec(carried, counted, &[(0, calendar)]);
            let what = format!("seed {} on {} counted {:?}", seed, calendar, counted);
            let same = |got: &[Ev], want: &[&Ev]| {
                assert_eq!(got.len(), want.len(), "{}", what);
                for (a, b) in got.iter().zip(want) {
                    assert_eq!(
                        (a.seq, &a.kind, &a.relation, a.entity, a.t, a.r, &a.calendar, a.label, a.at, &a.values),
                        (b.seq, &b.kind, &b.relation, b.entity, b.t, b.r, &b.calendar, b.label, b.at, &b.values),
                        "{}",
                        what
                    );
                }
            };
            same(&read(&covering, 1, None, 1 + rng.below(40) as usize), &want);
            let last = whole.len() as u64;
            for _ in 0..4 {
                let from = 1 + rng.below(last);
                let to = from + rng.below(last - from + 1);
                let part: Vec<&Ev> = want.iter().copied().filter(|e| e.seq >= from && e.seq <= to).collect();
                same(&read(&covering, from, Some(to), 1 + rng.below(9) as usize), &part);
            }
            // A stream that covers is another stream than one that counts.
            let counting = spec(carried, counted, &[]);
            assert_ne!(resolve(&s, &covering).unwrap().id().unwrap(), resolve(&s, &counting).unwrap().id().unwrap());
            // A cover of a relation the stream carries changes nothing.
            let carrying = spec(&[0, 1, 2], &[], &[(0, calendar)]);
            assert_eq!(resolve(&s, &carrying).unwrap(), resolve(&s, &spec(&[0, 1, 2], &[], &[])).unwrap());
        }
    }
}
