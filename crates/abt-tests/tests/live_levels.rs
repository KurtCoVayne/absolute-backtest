//! 08-levels live (L-10, ERRATA E-226). A three-minute strategy over a
//! live session of minute bars reads the three-minute levels its stream
//! makes at each three-minute barrier and no minute: the run decides and
//! fills as the replay of its recording does on the levels, and as the
//! replay of the same recording does on the minutes (Theorem L-10.2), late
//! records included. A bar received after its bucket's barrier is logged
//! where the run on the minutes logs it, and a bucket no level answers
//! exactly (a high that is no number, under an order that fills in the
//! bar's range) is read from its minutes.

use abt_tests as common;

use std::collections::BTreeMap;
use std::sync::Arc;

use abt_data::adapters::{Feed, Fetched};
use abt_data::live::{Clock, ScaledClock, SyntheticFeed};
use abt_data::resolver::Sources;
use abt_data::service::{inproc, DataService};
use abt_data::{DataError, Store};
use abt_kernel::kernel::{run_on, DataClient, ExecConfig, LiveClock, Replay, RunMode, RunResult};

const MIN: i64 = 60_000_000_000;
const RATE: f64 = 240.0;

/// A three-minute strategy over minute bars: buy a name whose bar closed
/// above its open on volume while flat, sell what is held when a bar closes
/// below its open. `orders` is the default order: at the market, or at the
/// next bar's open, which fills inside that bar's range.
fn source(orders: &str) -> String {
    format!(
        "strategy live_m3 {{
  data {{ class equity   need bars @1m   allow unreviewed   prefer latest }}
  uses calendar, bars, book
  calendars {{ m3 = minutes(3) }}
  clock {{ decide on m3 }}
  universe {{ universe(A, T) :- close@m3(A, T, _). }}
  params {{
    qty : Quantity<Shares> = 10 shares
  }}
  rules {{
    rel acc(A: Equity, @T, V: Quantity<Shares>)
    acc(A, T, V) :- universe(A, T), V = sum(X) over (T1 in rows[2], volume@m3(A, T1, X)).
  }}
  decisions {{
    silence hold
    orders {}
    decide(T, trade(A, qty)) :- universe(A, T), close@m3(A, T, P), open@m3(A, T, O), P > O, acc(A, T, V), V > 0 shares, flat(A, T).
    decide(T, trade(A, Q)) :- held(A, T, Q0), close@m3(A, T, P), open@m3(A, T, O), P < O, Q = -Q0.
  }}
  execution equity_default with {{ late send }}
  report {{ calendar m3   periods 32760 per year }}
}}
",
        orders
    )
}

/// What a run decided and executed, in order, exactly.
fn events(r: &RunResult) -> Vec<String> {
    r.events
        .iter()
        .map(|e| format!("{} {} {:?} {:?} {:?}", e.kind.name(), e.t, e.instrument.map(|s| r.symbols[s as usize].clone()), e.order_id, e.kind))
        .collect()
}

/// The late records of a run, as the log holds them.
fn late(r: &RunResult) -> Vec<String> {
    r.late
        .iter()
        .map(|l| format!("{} {} {:?} {} {}", l.seq, l.relation, l.entity.map(|s| r.symbols[s as usize].clone()), l.t, l.r))
        .collect()
}

/// What a feed does to the bars it passes on.
#[derive(Clone, Copy, Default)]
struct Faults {
    /// The bar of the second name at this minute (counted from one) is
    /// held back until the bar three minutes later was passed on: well
    /// after its bucket's barrier, and before the next bucket's.
    held: Option<usize>,
    /// The high of the first name at this minute is no number.
    no_high: Option<usize>,
    /// The high of the held bar is no number.
    held_no_high: bool,
}

/// A synthetic feed whose bars are passed on with `Faults`.
struct Faulty {
    inner: SyntheticFeed,
    faults: Faults,
    minute: usize,
    waiting: Option<(usize, Fetched)>,
    pending: Vec<Fetched>,
}

impl Feed for Faulty {
    fn next(&mut self) -> Result<Option<Fetched>, DataError> {
        if let Some(f) = self.pending.pop() {
            return Ok(Some(f));
        }
        let Some(mut f) = self.inner.next()? else {
            return Ok(self.waiting.take().map(|(_, f)| f));
        };
        self.minute += 1;
        if self.faults.no_high == Some(self.minute) {
            no_number(&mut f, "high", 0);
        }
        if self.faults.held == Some(self.minute) {
            let (kept, mut held) = split(f);
            if self.faults.held_no_high {
                no_number(&mut held, "high", 0);
            }
            self.waiting = Some((self.minute, held));
            return Ok(Some(kept));
        }
        if let Some((at, held)) = self.waiting.take() {
            if self.minute >= at + 3 {
                // The held bar follows this minute's.
                self.pending.push(held);
            } else {
                self.waiting = Some((at, held));
            }
        }
        Ok(Some(f))
    }
}

/// The value of `relation` in row `row` of a feed's bar made no number.
fn no_number(f: &mut Fetched, relation: &str, row: usize) {
    use arrow::array::{Array, ArrayRef, Float64Array};
    for (name, batch) in f.relations.iter_mut() {
        if name != relation && !name.ends_with(&format!(".{}", relation)) {
            continue;
        }
        let schema = batch.schema();
        let at = schema.fields().iter().position(|c| c.data_type() == &arrow::datatypes::DataType::Float64).expect("a bar's value");
        let values = batch.column(at).as_any().downcast_ref::<Float64Array>().expect("a float column");
        let changed: Float64Array = (0..values.len()).map(|i| Some(if i == row { f64::NAN } else { values.value(i) })).collect();
        let mut columns: Vec<ArrayRef> = batch.columns().to_vec();
        columns[at] = Arc::new(changed);
        *batch = arrow::record_batch::RecordBatch::try_new(schema, columns).unwrap();
    }
}

/// A feed's bar of two names as the first name's rows and the second's.
fn split(f: Fetched) -> (Fetched, Fetched) {
    let part = |from: usize| Fetched {
        relations: f.relations.iter().map(|(name, batch)| (name.clone(), batch.slice(from, 1))).collect(),
        ..f.clone()
    };
    (part(0), part(1))
}

/// The time a barrier waits for its bars: forty-five seconds of the
/// session's time (188 ms of wall time, against the feed's three seconds at
/// most), so that a bar is late only where a test holds it back.
const GRACE: i64 = 45_000_000_000;

/// A session of `bars` one-minute bars of two names, recording on a clock
/// that starts half a minute before the first. A minute's barrier waits
/// `GRACE` for its bars and a three-minute bar's `decision`.
fn session(tag: &str, bars: i64, faults: Faults, decision: i64) -> (Arc<DataService>, Arc<dyn Clock>, abt_data::live::Recording) {
    let labels: Vec<i64> = (1..=bars).map(|k| abt_wire::scalar::parse_timestamp("2024-03-11T14:30:00").unwrap() + k * MIN).collect();
    let clock: Arc<dyn Clock> = Arc::new(ScaledClock::new(labels[0] - MIN / 2, RATE));
    // A calendar is named as the kernel's spec names it.
    let grace: BTreeMap<String, i64> = [("base".to_string(), GRACE), ("minutes(3)".to_string(), decision)].into_iter().collect();
    let feed = SyntheticFeed::new(clock.clone(), &["AAA", "BBB"], labels.clone(), 50_000_000, 11);
    let store = Store::temporary(tag).unwrap();
    let svc = DataService::with_clock(store, Sources::store_only(), clock.clone(), grace);
    svc.open_session("m3", "synthetic", &feed.prelude().unwrap(), &labels).unwrap();
    let recorder = svc.record(
        "m3",
        "synthetic",
        Box::new(Faulty {
            inner: feed,
            faults,
            minute: 0,
            waiting: None,
            pending: Vec::new(),
        }),
    );
    (svc, clock, recorder)
}

fn live(prog: &abt_kernel::check::Program, svc: &Arc<DataService>, clock: &Arc<dyn Clock>, cfg: ExecConfig) -> RunResult {
    let client = DataClient::connect(inproc(svc)).unwrap();
    let c = clock.clone();
    let opts = Replay {
        mode: RunMode::LiveSim { session: "m3".into() },
        clock: Some(LiveClock(Arc::new(move || c.now()))),
        write_outputs: true,
        ..Replay::default()
    };
    run_on(prog, None, &client, cfg, &opts).unwrap()
}

fn replay(prog: &abt_kernel::check::Program, svc: &Arc<DataService>, of: &RunResult, cfg: ExecConfig) -> RunResult {
    let client = DataClient::connect(inproc(svc)).unwrap();
    run_on(
        prog,
        None,
        &client,
        cfg,
        &Replay {
            replay_of: Some(of.run_id.clone()),
            write_outputs: true,
            ..Replay::default()
        },
    )
    .unwrap()
}

/// A live run on levels, the replay of its recording on levels, and the
/// replay of the same recording on the minutes: one run, to the event and
/// the late record.
fn three(tag: &str, orders: &str, bars: i64, faults: Faults) -> [RunResult; 3] {
    three_waiting(tag, orders, bars, faults, GRACE)
}

/// `three`, a three-minute bar's barrier waiting `decision` for its bars.
fn three_waiting(tag: &str, orders: &str, bars: i64, faults: Faults, decision: i64) -> [RunResult; 3] {
    let prog = common::program(&source(orders), "live_m3");
    let (svc, clock, recorder) = session(tag, bars, faults, decision);
    let cfg = ExecConfig::from_program(&prog);
    let live_run = live(&prog, &svc, &clock, cfg.clone());
    recorder.join().unwrap().unwrap();
    let on_levels = replay(&prog, &svc, &live_run, cfg.clone());
    let on_rows = replay(&prog, &svc, &live_run, ExecConfig { deliver: false, ..cfg });
    for (arm, r) in [("the replay on levels", &on_levels), ("the replay on the minutes", &on_rows)] {
        assert_eq!(events(&live_run), events(r), "{}: {}", tag, arm);
        assert_eq!(live_run.bars, r.bars, "{}: {}", tag, arm);
        assert_eq!(late(&live_run), late(r), "{}: {}", tag, arm);
        assert_eq!(live_run.final_cash.to_bits(), r.final_cash.to_bits(), "{}: {}", tag, arm);
    }
    [live_run, on_levels, on_rows]
}

#[test]
fn a_three_minute_strategy_reads_three_minute_levels_of_its_live_session() {
    let [live_run, on_levels, on_rows] = three("live-levels", "market", 24, Faults::default());
    assert_eq!(live_run.bars.len(), 8, "a decision every three minutes");
    assert!(!live_run.fills.is_empty(), "the session trades: {:?}", events(&live_run));
    assert!(live_run.late.is_empty() && live_run.late_bars.is_empty());
    // No minute comes to the run on levels, live or replayed: a level row
    // a name, a bar and a level (the close, the open, the volume). Every
    // minute of those bars comes to the run on the minutes.
    assert_eq!(live_run.stats.received_rows, 3 * 8 * 2);
    assert_eq!(on_levels.stats.received_rows, 3 * 8 * 2);
    assert_eq!(on_rows.stats.received_rows, 3 * 24 * 2);
}

#[test]
fn a_bar_received_after_its_buckets_barrier_is_logged_where_the_minutes_log_it() {
    // The second name's bar of minute 5 arrives after minute 8's: its
    // bucket's barrier (minute 6) was emitted.
    let faults = Faults { held: Some(5), ..Faults::default() };
    let [live_run, _, on_rows] = three("live-levels-late", "market", 24, faults);
    assert!(!live_run.late.is_empty(), "the held bar is late");
    assert_eq!(live_run.late.len(), on_rows.late.len());
    // The late rows are the only minutes the run on levels receives: with
    // them come the levels of every bucket, and the held bar's bucket's
    // made again.
    let levels = 3 * 8 * 2;
    assert_eq!(live_run.stats.received_rows, levels + 2 * live_run.late.len(), "a late row and its level made again");
    assert_eq!(on_rows.stats.received_rows, 3 * 24 * 2);
}

#[test]
fn a_bucket_no_level_answers_exactly_is_read_from_its_minutes() {
    // An order at the next open fills inside the bar's range, so the high
    // and the low are read as levels; a high that is no number has no
    // exact maximum (L-3, G5), and that bucket comes as its minutes.
    let faults = Faults {
        no_high: Some(8),
        ..Faults::default()
    };
    let [live_run, _, on_rows] = three("live-levels-rows", "moo", 24, faults);
    assert!(!live_run.fills.is_empty(), "the session trades: {:?}", events(&live_run));
    // Five levels a name and a bar, but for the high of the one bucket of
    // the one name, whose three minutes come in its place.
    assert_eq!(live_run.stats.received_rows, 5 * 8 * 2 - 1 + 3);
    assert_eq!(on_rows.stats.received_rows, 5 * 24 * 2);
    // Both at once: the held bar's bucket is the one without a number.
    let both = Faults {
        held: Some(8),
        no_high: Some(8),
        ..Faults::default()
    };
    three("live-levels-both", "moo", 24, both);
}

/// A bar received after its bucket's barrier whose high is no number. The
/// bucket's levels were made at the barrier from the minutes then received;
/// with the late bar the high has no exact maximum (L-3, G5), so the stream
/// withdraws that level and sends the bucket's minutes of the high in its
/// place, and makes the other four levels again (L-10.3). The live run, the
/// replay on levels and the replay on the minutes are one run.
#[test]
fn a_level_a_late_bar_leaves_inexact_is_withdrawn_and_its_minutes_come() {
    let faults = Faults {
        held: Some(8),
        held_no_high: true,
        ..Faults::default()
    };
    let [live_run, on_levels, on_rows] = three("live-levels-gone", "moo", 24, faults);
    assert!(!live_run.fills.is_empty(), "the session trades: {:?}", events(&live_run));
    assert_eq!(live_run.late.len(), 5, "the held bar's five values are late: {:?}", late(&live_run));
    // Five levels a name and a bar; the late bar's five rows; four levels
    // made again; the high's level withdrawn, a row saying so, and the
    // three minutes of its bucket.
    assert_eq!(live_run.stats.received_rows, 5 * 8 * 2 + 5 + 4 + 1 + 3);
    assert_eq!(on_levels.stats.received_rows, live_run.stats.received_rows);
    assert_eq!(on_rows.stats.received_rows, 5 * 24 * 2);
}

/// A three-minute bar whose barrier does not wait for its last minute's
/// (here it is due before that minute's bar is there): the run on the
/// minutes reads the bar at the minutes its stream has closed, which no
/// level over the rows received is, so the bar comes as its minutes
/// (L-10.3) and the three runs are one.
#[test]
fn a_bar_emitted_before_its_last_minutes_barrier_is_read_from_its_minutes() {
    let [live_run, on_levels, on_rows] = three_waiting("live-levels-early", "market", 24, Faults::default(), -GRACE / 4);
    assert_eq!(live_run.bars.len(), 8);
    assert!(!live_run.late.is_empty(), "each bar's last minute follows its barrier");
    // No level is made: every minute comes to the run, a late one where
    // it stands and again with its bar's rows.
    assert_eq!(live_run.stats.received_rows, on_levels.stats.received_rows);
    assert!(live_run.stats.received_rows >= 3 * 24 * 2, "bars come as their minutes: {}", live_run.stats.received_rows);
    assert_eq!(on_rows.stats.received_rows, 3 * 24 * 2);
}
