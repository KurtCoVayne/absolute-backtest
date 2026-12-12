//! E-105: a daily futures program decides the same on the session bars the
//! Databento adapter writes (`--level session`, calendar `1d`) as on the
//! minute bars they are built from. The program reads the minutes through
//! `@session` views on a `decide on session` clock under `need bars @1m`,
//! and the session bars under `need bars @1d`, which the resolver binds
//! because it prefers the coarsest version that satisfies a need.
//!
//! E-178: `sessions of "ES"` is the calendar of the instrument that carries
//! the ticker, a vendor's continuous series, for the clock and the report.
//!
//! E-177: a session aggregate of the minutes is its instrument's own
//! session beside an instrument whose session closes earlier, on either
//! clock a futures program has, with the data layer's pass or without.
//!
//! 08-levels (E-220 to E-224): a program that decides on the session and
//! asks its bars at the minute reads their session levels and no minute:
//! the rules' views and the executor's price, volume, open, high and low
//! come as one row a session, the minutes are counted in the stream and
//! not carried, and the run decides, fills and holds what the run on the
//! minutes does, to the bit; so it does beside an instrument whose session
//! closes earlier, each instrument's buckets its own, and under a
//! horizon's cut.

#![allow(clippy::result_large_err)]

use std::collections::BTreeMap;
use std::sync::Arc;

use abt_data::adapters::databento::{futures, Level, Options, Raw};
use abt_data::adapters::dbn::{self, rtype, Decoded, Header, InstrumentDef, Metadata, Record};
use abt_data::service::{inproc, DataService};
use abt_data::Store;
use abt_kernel::kernel::{DataClient, ExecConfig, Replay, RunResult};
use abt_kernel::verify::tv;
use abt_tests as common;

const MIN: i64 = 60_000_000_000;
const DAY: i64 = 86_400_000_000_000;

fn t(s: &str) -> i64 {
    abt_wire::scalar::parse_timestamp(s).unwrap()
}

fn rec(record: Record) -> Decoded {
    Decoded { record, ts_out: None }
}

fn fixed(x: f64) -> i64 {
    (x * 1e9).round() as i64
}

fn bar(id: u32, start: i64, open: f64, close: f64, volume: u64) -> Decoded {
    rec(Record::Ohlcv {
        hd: Header {
            rtype: rtype::OHLCV_1M,
            publisher_id: 1,
            instrument_id: id,
            ts_event: start as u64,
        },
        open: fixed(open),
        high: fixed(open.max(close) + 0.25),
        low: fixed(open.min(close) - 0.25),
        close: fixed(close),
        volume,
    })
}

fn def(id: u32, symbol: &str, root: &str, expiration: &str) -> Decoded {
    rec(Record::InstrumentDef(Box::new(InstrumentDef {
        hd: Header {
            rtype: rtype::INSTRUMENT_DEF,
            publisher_id: 1,
            instrument_id: id,
            ts_event: t("2023-12-01") as u64,
        },
        ts_recv: t("2023-12-01") as u64,
        raw_symbol: symbol.into(),
        asset: root.into(),
        instrument_class: b'F',
        expiration: t(expiration) as u64,
        activation: t("2023-06-01") as u64,
        min_price_increment: fixed(0.25),
        unit_of_measure_qty: fixed(50.0),
        currency: "USD".into(),
        ..InstrumentDef::default()
    })))
}

/// Forty winter trade dates of ES (H4 rolling to M4 by volume from the
/// twenty-sixth, while the program holds it) and NQ (H4), each a session from 23:00 UTC the evening
/// before to 21:30 UTC, eight bars a contract at fixed times, the prices a
/// deterministic swing that makes seven-session highs and lows.
fn stream() -> Vec<u8> {
    let mut records = vec![
        def(1, "ESH4", "ES", "2024-03-15T13:30:00"),
        def(2, "ESM4", "ES", "2024-06-21T13:30:00"),
        def(3, "NQH4", "NQ", "2024-03-15T13:30:00"),
    ];
    let mut day = t("2024-01-02");
    let mut n = 0;
    while n < 40 {
        let weekday = (day / DAY + 4).rem_euclid(7);
        if weekday == 0 || weekday == 6 {
            day += DAY;
            continue;
        }
        let minutes = [-60, 180, 540, 870, 930, 990, 1080, 1290];
        for (k, m) in minutes.iter().enumerate() {
            let start = day + m * MIN;
            let swing = |phase: f64, scale: f64| 4800.0 + scale * ((n as f64 + phase) * 0.45).sin() * 40.0 + k as f64 * 0.25;
            let es = swing(0.0, 1.0);
            let nq = swing(1.7, 2.5) + 12000.0;
            let (vh, vm) = if n < 25 { (900, 100) } else { (100, 900) };
            records.push(bar(1, start, es - 0.5, es, vh));
            records.push(bar(2, start, es + 9.5, es + 10.0, vm));
            records.push(bar(3, start, nq - 0.5, nq, 500));
        }
        n += 1;
        day += DAY;
    }
    let meta = Metadata {
        version: 3,
        dataset: "GLBX.MDP3".into(),
        schema: Some(6),
        start: t("2024-01-01") as u64,
        end: Some(t("2024-03-31") as u64),
        limit: None,
        stype_in: Some(1),
        stype_out: 0,
        ts_out: false,
        symbol_cstr_len: 71,
        symbols: vec![],
        partial: vec![],
        not_found: vec![],
        mappings: vec![],
    };
    dbn::encode(&meta, &records)
}

/// A store with both levels of the same bars: the minutes under source
/// `databento`, the session bars under `databento_1d`.
fn serve() -> Arc<DataService> {
    common::init();
    let mut store = Store::temporary(&format!("session-level-{}", std::process::id())).unwrap();
    let mut raw = Raw::default();
    raw.add_dbn(&stream(), "fixture").unwrap();
    let reviewed: BTreeMap<String, String> = [("reviewed".to_string(), "complete".to_string())].into_iter().collect();
    for (level, source) in [(Level::Bars, "databento"), (Level::Session, "databento_1d")] {
        let (fetched, _) = futures(&raw, &Options { level, ..Options::default() }).unwrap();
        fetched.ingest(&mut store, "databento", source, &reviewed).unwrap();
    }
    DataService::new(store)
}

/// Connors' Double Seven on a session clock: long at a close below the
/// seven-session low of the closes before it, flat at a close above the
/// seven-session high; one contract, the next session's open.
fn program(bars: &str) -> abt_kernel::check::Program {
    let src = format!(
        "strategy double_seven_moo {{
  data {{ class future   need bars {bars} from 2024-01-01   need sessions, point_value   require reviewed   prefer latest }}
  uses calendar, bars, book
  calendars {{ session = sessions }}
  clock {{ decide on session }}
  universe {{ universe(A, T) :- session(A, T, _). }}
  params {{
    n   : Count = 7
    qty : Quantity<Contracts> = 1 contracts
  }}
  rules {{
    rel lo7(A: Future, @T, L: Price<USD>)
    lo7(A, T, L) :- universe(A, T), L = min(P) over (T1 in prior_rows[n], close@session(A, T1, P)).
    rel hi7(A: Future, @T, H: Price<USD>)
    hi7(A, T, H) :- universe(A, T), H = max(P) over (T1 in prior_rows[n], close@session(A, T1, P)).
  }}
  decisions {{
    silence hold
    orders  moo
    decide(T, hold(A, qty)) :- close@session(A, T, P), lo7(A, T, L), P < L, flat(A, T).
    decide(T, hold(A, 0 contracts)) :- held(A, T, Q), Q > 0 contracts, close@session(A, T, P), hi7(A, T, H), P > H.
  }}
  execution futures_house with {{ orders moo }}
  report {{ calendar session   periods 252 per year }}
}}"
    );
    common::program(&src, "double_seven_moo")
}

fn run(prog: &abt_kernel::check::Program, svc: &Arc<DataService>) -> RunResult {
    let client = DataClient::connect(inproc(svc)).unwrap();
    abt_kernel::kernel::run_on(prog, None, &client, ExecConfig::from_program(prog), &Replay::default()).unwrap_or_else(|e| panic!("{}", e))
}

/// What a run decided and filled, exactly, and its rolls.
fn digest(r: &RunResult) -> (Vec<String>, Vec<String>) {
    let decisions = r.decisions.iter().map(|d| format!("{} {} {}", d.t, r.describe_decision(&d.decision), d.rule)).collect();
    let mut fills: Vec<String> = r
        .fills
        .iter()
        .map(|f| {
            format!(
                "{} {} {:x} {:x} {:x}",
                f.t,
                r.symbols[f.equity as usize],
                f.quantity.to_bits(),
                f.price.to_bits(),
                f.commission.to_bits()
            )
        })
        .collect();
    fills.extend(r.events.iter().filter(|e| e.kind.name() == "roll").map(|e| format!("roll {:?}", e)));
    (decisions, fills)
}

/// Twelve winter trade dates of two roots whose sessions close an hour
/// apart, as the treasuries' and the index futures' primary sessions do:
/// ZN from 13:20 to 20:00 UTC, ES from 14:30 to 21:00. ES makes its range
/// before ZN closes on the even dates (a 30-point spike at 15:00) and a
/// point and a half on the odd ones; from ZN's close to its own it moves
/// one point on every date, and it has a bar at ZN's closing minute. ZN
/// moves a tenth of a point. Each has a bar half an hour after its open,
/// where a base clock at `session + 30min` decides.
fn two_closes() -> (Arc<DataService>, Vec<i64>) {
    common::init();
    let mut records = vec![def(1, "ESH4", "ES", "2024-03-15T13:30:00"), def(2, "ZNH4", "ZN", "2024-03-19T13:30:00")];
    let mut days = Vec::new();
    let mut day = t("2024-01-02");
    while days.len() < 12 {
        let weekday = (day / DAY + 4).rem_euclid(7);
        if weekday != 0 && weekday != 6 {
            let top = if days.len() % 2 == 0 { 4830.0 } else { 4801.0 };
            for (m, open, close) in [
                (870, 4800.0, 4800.0),
                (900, 4800.0, top),
                (1000, top, 4800.0),
                (1190, 4800.0, 4800.5),
                (1199, 4800.5, 4800.5),
                (1230, 4800.5, 4801.0),
                (1259, 4801.0, 4800.5),
            ] {
                records.push(bar(1, day + m * MIN, open, close, 500));
            }
            for (m, open, close) in [
                (800, 110.0, 110.1),
                (830, 110.1, 110.1),
                (900, 110.1, 110.0),
                (1000, 110.0, 110.1),
                (1190, 110.1, 110.0),
                (1199, 110.0, 110.1),
            ] {
                records.push(bar(2, day + m * MIN, open, close, 500));
            }
            days.push(day);
        }
        day += DAY;
    }
    let meta = Metadata {
        version: 3,
        dataset: "GLBX.MDP3".into(),
        schema: Some(6),
        start: t("2024-01-01") as u64,
        end: Some(t("2024-01-31") as u64),
        limit: None,
        stype_in: Some(1),
        stype_out: 0,
        ts_out: false,
        symbol_cstr_len: 71,
        symbols: vec![],
        partial: vec![],
        not_found: vec![],
        mappings: vec![],
    };
    let mut store = Store::temporary(&format!("two-closes-{}", std::process::id())).unwrap();
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta, &records), "fixture").unwrap();
    let reviewed: BTreeMap<String, String> = [("reviewed".to_string(), "complete".to_string())].into_iter().collect();
    let (fetched, _) = futures(&raw, &Options::default()).unwrap();
    fetched.ingest(&mut store, "databento", "databento", &reviewed).unwrap();
    (DataService::new(store), days)
}

/// The two clocks a futures program has, each reading a session's range
/// from the minutes. `wide_yesterday` is R8L's shape: decided half an hour
/// after the open on the base calendar, from the session before, in for the
/// day when that one's range was 20 points. `wide_today` decides at the
/// session's close: in at the next open after a wide session, out after a
/// narrow one. `wide_unanchored` is that program reading the views alone.
fn range_program(name: &str) -> abt_kernel::check::Program {
    let src = match name {
        "wide_yesterday" => {
            "strategy wide_yesterday {
  data { class future   need bars @1m from 2024-01-01   need sessions, point_value   require reviewed   prefer latest }
  uses calendar, bars
  calendars { session = sessions   es_days = sessions of \"ES\" }
  clock { decide on base at session + 30min }
  universe { universe(A, T) :- close(A, T, _). }
  params { wide : Price<USD> = 20 USD/contract }
  rules {
    rel rng(A: Future, @S: session, R: Price<USD>)
    rng(A, S, R) :- session(A, S, _), high@session(A, S, H), low@session(A, S, L), R = H - L.
  }
  decisions {
    silence flat
    orders  moo_moc
    decide(T, hold(A, 1 contracts)) :- universe(A, T), session_of(A, T, S), prev(S, S1), rng(A, S1, R), R >= wide.
  }
  execution futures_house
  report { calendar es_days   periods 252 per year }
}"
        }
        "wide_today" => {
            "strategy wide_today {
  data { class future   need bars @1m from 2024-01-01   need sessions, point_value   require reviewed   prefer latest }
  uses calendar, bars, book
  calendars { session = sessions }
  clock { decide on session }
  universe { universe(A, T) :- session(A, T, _). }
  params { wide : Price<USD> = 20 USD/contract }
  rules {
    rel rng(A: Future, @T, R: Price<USD>)
    rng(A, T, R) :- universe(A, T), high@session(A, T, H), low@session(A, T, L), R = H - L.
  }
  decisions {
    silence hold
    orders  moo
    decide(T, hold(A, 1 contracts)) :- rng(A, T, R), R >= wide, flat(A, T).
    decide(T, hold(A, 0 contracts)) :- held(A, T, Q), Q > 0 contracts, rng(A, T, R), R < wide.
  }
  execution futures_house with { orders moo }
  report { calendar session   periods 252 per year }
}"
        }
        // The same decisions from the views read with no anchor: the rule
        // takes every instrument the view has at the label.
        _ => {
            "strategy wide_unanchored {
  data { class future   need bars @1m from 2024-01-01   need sessions, point_value   require reviewed   prefer latest }
  uses calendar, bars, book
  calendars { session = sessions }
  clock { decide on session }
  universe { universe(A, T) :- session(A, T, _). }
  params { wide : Price<USD> = 20 USD/contract }
  rules {
    rel rng(A: Future, @T, R: Price<USD>)
    rng(A, T, R) :- high@session(A, T, H), low@session(A, T, L), R = H - L.
  }
  decisions {
    silence hold
    orders  moo
    decide(T, hold(A, 1 contracts)) :- rng(A, T, R), R >= wide, flat(A, T).
    decide(T, hold(A, 0 contracts)) :- held(A, T, Q), Q > 0 contracts, rng(A, T, R), R < wide.
  }
  execution futures_house with { orders moo }
  report { calendar session   periods 252 per year }
}"
        }
    };
    common::program(src, name)
}

/// A run on a store of its own (two runs of one program write the same
/// run's outputs), with the data layer's pass or without it.
fn run_two_closes(prog: &abt_kernel::check::Program, pushdown: bool) -> (RunResult, Vec<i64>) {
    let (svc, days) = two_closes();
    let client = DataClient::connect(inproc(&svc)).unwrap();
    let cfg = ExecConfig {
        pushdown,
        ..ExecConfig::from_program(prog)
    };
    (abt_kernel::kernel::run_on(prog, None, &client, cfg, &Replay::default()).unwrap_or_else(|e| panic!("{}", e)), days)
}

#[test]
fn a_session_aggregate_is_its_instruments_own_session_beside_one_that_closes_earlier() {
    let every: Vec<usize> = (0..12).collect();
    for (name, decided) in [("wide_yesterday", vec![1, 3, 5, 7, 9, 11]), ("wide_today", every.clone()), ("wide_unanchored", every.clone())] {
        let prog = range_program(name);
        let (pushed, days) = run_two_closes(&prog, true);
        let (local, _) = run_two_closes(&prog, false);
        // ES alone decides, on the dates its session (or the one before) was
        // wide: its range is the whole session's, not the hour after ZN's close.
        let on: Vec<usize> = pushed.decisions.iter().map(|d| days.iter().position(|&day| d.t.div_euclid(DAY) * DAY == day).unwrap()).collect();
        assert_eq!(on, decided, "{}: the dates decided on", name);
        for d in &pushed.decisions {
            let text = pushed.describe_decision(&d.decision);
            assert!(text.contains("ES") && !text.contains("ZN"), "{}: {}", name, text);
        }
        assert_eq!(digest(&pushed), digest(&local), "{}: with and without pushdown", name);
        assert_eq!(pushed.final_cash.to_bits(), local.final_cash.to_bits(), "{}", name);
        // On the session clock the pass still answers where its bucket is
        // the session: ZN's, which no other label falls inside.
        assert_eq!(local.stats.pushed_answers, 0, "{}", name);
        if name != "wide_yesterday" {
            assert!(pushed.stats.pushed_answers > 0, "{}: ZN's sessions are the pass's", name);
        }
    }
}

#[test]
fn sessions_of_a_root_are_those_of_the_instrument_carrying_its_ticker() {
    // The adapter's series of the root is the symbol `ES.v.0`, which carries
    // the ticker `ES`: an instruments table names it by the ticker, and so
    // does `sessions of "ES"`. A report on that calendar has ES's twelve
    // days for its periods, each as its first instant.
    let (reported, days) = run_two_closes(&range_program("wide_yesterday"), true);
    assert_eq!(reported.periods.days.as_deref(), Some(&days[..]), "the report's days");
    // And a clock on it decides at ES's closes: both roots bought at the
    // first, 21:00 UTC, and held.
    let src = "strategy at_es_close {
  data { class future   need bars @1m from 2024-01-01   need sessions, point_value   require reviewed   prefer latest }
  uses calendar, bars, book
  calendars { es_days = sessions of \"ES\" }
  clock { decide on es_days }
  universe { universe(A, T) :- close@es_days(A, T, _). }
  params { lot : Quantity<Contracts> = 1 contracts }
  rules {
    rel seen(A: Future, @T)
    seen(A, T) :- universe(A, T).
  }
  decisions {
    silence hold
    orders  moo
    decide(T, hold(A, lot)) :- seen(A, T), flat(A, T).
  }
  execution futures_house with { orders moo }
  report { calendar es_days   periods 252 per year }
}";
    let (r, days) = run_two_closes(&common::program(src, "at_es_close"), true);
    let at: Vec<i64> = r.decisions.iter().map(|d| d.t).collect();
    assert!(!at.is_empty() && at.iter().all(|&t| t == days[0] + 1260 * MIN), "decided at {:?}", at);
    let text: Vec<String> = r.decisions.iter().map(|d| r.describe_decision(&d.decision)).collect();
    assert!(text.iter().any(|d| d.contains("ES")) && text.iter().any(|d| d.contains("ZN")), "{:?}", text);
}

#[test]
fn a_daily_program_decides_the_same_on_session_bars_as_on_their_minutes() {
    let svc = serve();
    let minutes = run(&program("@1m"), &svc);
    let sessions = run(&program("@1d"), &svc);
    let (dm, fm) = digest(&minutes);
    let (ds, fs) = digest(&sessions);
    assert!(dm.len() >= 4, "the fixture decides: {:?}", dm);
    assert_eq!(dm, ds, "decisions");
    // Rolls are compared with the fills; neither run emits one here, as no
    // run over adapter-ingested contracts does (the finding of E-105).
    assert_eq!(fm, fs, "fills and rolls");
    assert_eq!(minutes.final_cash.to_bits(), sessions.final_cash.to_bits());
    // The session run bound one close a session where the minutes hold
    // eight. Before 08-levels the run on the minutes read every one of
    // them; it now reads their session levels (E-222), so neither run
    // receives a close at its base, and the run on the minutes receives no
    // more tuples than the run on the session bars does.
    let closes = |r: &RunResult| r.coverage.iter().find(|c| c.name == "close").map(|c| c.tuples).unwrap_or(0);
    assert_eq!((closes(&sessions), closes(&minutes)), (0, 0));
    assert!(
        minutes.stats.received_rows > 0 && minutes.stats.received_rows <= sessions.stats.received_rows,
        "{} tuples on the minutes against {} on the session bars",
        minutes.stats.received_rows,
        sessions.stats.received_rows
    );
}

/// The minute relations of a futures program's bars.
const MINUTES: [&str; 5] = ["open", "high", "low", "close", "volume"];

/// A run on a service of its own, with the tuples the stream delivered per
/// relation of the kernel (a relation the stream does not carry has none).
fn counting(prog: &abt_kernel::check::Program, svc: &Arc<DataService>, cfg: ExecConfig, opts: Replay) -> (RunResult, Vec<(String, u64)>) {
    let client = DataClient::connect(inproc(svc)).unwrap();
    abt_kernel::kernel::run_keeping(prog, None, &client, cfg, &opts, |_, k| {
        Ok(k.store_counts().into_iter().map(|(n, rows, _)| (n, rows)).collect::<Vec<_>>())
    })
    .unwrap_or_else(|e| panic!("{}", e))
}

/// The three runs of 08-levels' translation validation (L-8.1): the run
/// that reads levels, the run that keeps every relation's rows (the
/// answers delivered beside them), and the run with no pushdown.
fn three_runs(prog: &abt_kernel::check::Program, serve: &dyn Fn() -> Arc<DataService>, opts: &Replay) -> [(RunResult, Vec<(String, u64)>); 3] {
    let cfg = || ExecConfig::from_program(prog);
    let levels = counting(prog, &serve(), cfg(), opts.clone());
    let rows = counting(prog, &serve(), cfg(), Replay { keep_unread: true, ..opts.clone() });
    let local = counting(prog, &serve(), ExecConfig { pushdown: false, ..cfg() }, opts.clone());
    [levels, rows, local]
}

/// The runs are one run: every line of the digest (decisions, orders,
/// fills, marks, the book, the curve), bit for bit.
fn same_runs(what: &str, runs: &[(RunResult, Vec<(String, u64)>); 3]) {
    let reference = tv::digest(&runs[2].0);
    assert!(reference.len() > 10, "{}: the run has a digest", what);
    for (arm, (r, _)) in ["levels", "rows"].iter().zip(runs) {
        if let Some((line, x, y)) = tv::first_difference(&reference, &tv::digest(r)) {
            panic!("{}: {} changes line {}:\n  local: {}\n  {}: {}", what, arm, line, x, arm, y);
        }
        assert_eq!(r.final_cash.to_bits(), runs[2].0.final_cash.to_bits(), "{}: {}", what, arm);
    }
}

fn received(counts: &[(String, u64)], name: &str) -> u64 {
    counts.iter().filter(|(n, _)| n == name).map(|(_, r)| *r).sum()
}

#[test]
fn a_session_program_reads_its_bars_levels_and_no_minute_and_decides_the_same() {
    let prog = program("@1m");
    let runs = three_runs(&prog, &serve, &Replay::default());
    same_runs("double seven", &runs);
    assert!(runs[0].0.decisions.len() >= 4, "the fixture decides");
    let [(_, levels), (_, rows), (_, local)] = &runs;
    // The run on rows and the local run receive every minute of every bar
    // relation they read; the run on levels none of any.
    for name in MINUTES {
        assert_eq!(received(levels, name), 0, "`{}` came at the minute: {:?}", name, levels);
    }
    for name in ["open", "close", "volume"] {
        assert!(received(rows, name) >= 40 * 8 && received(local, name) >= 40 * 8, "`{}`: {:?} / {:?}", name, rows, local);
    }
    // What it reads instead: one row an instrument and session of each
    // level, the rules' views and the executor's roles (the fill at the
    // open, the mark at the close, the participation of the volume).
    let of = |prefix: &str| levels.iter().filter(|(n, _)| n.starts_with(prefix)).map(|(_, r)| *r).sum::<u64>();
    assert!(of("pushed.") > 0 && of("level.") > 0, "{:?}", levels);
    for (name, n) in levels.iter().filter(|(n, _)| n.starts_with("pushed.") || n.starts_with("level.")) {
        assert!(*n <= 3 * 40, "`{}` holds a row a contract and session at most: {}", name, n);
    }
    let total = |c: &[(String, u64)]| c.iter().map(|(_, r)| *r).sum::<u64>();
    assert!(total(levels) * 2 < total(rows), "{} tuples on levels against {} on rows", total(levels), total(rows));
}

#[test]
fn a_session_level_is_each_instruments_own_beside_one_that_closes_earlier() {
    let serve_two = || two_closes().0;
    for name in ["wide_today", "wide_unanchored"] {
        let prog = range_program(name);
        let runs = three_runs(&prog, &serve_two, &Replay::default());
        same_runs(name, &runs);
        assert_eq!(runs[0].0.decisions.len(), 12, "{}: ES decides on every date", name);
        let [(_, levels), (_, rows), _] = &runs;
        // ES's session holds ZN's close: the pass over the calendar's
        // labels together would cut it there (E-177). Asked each
        // instrument's own buckets, it answers both roots' sessions, and
        // the high and the low of every session come delivered: twelve
        // sessions of two roots each.
        for view in ["high@session", "low@session"] {
            let n: u64 = levels.iter().filter(|(n, _)| n.starts_with("pushed.") && n.contains(view)).map(|(_, r)| *r).sum();
            assert_eq!(n, 24, "{}: `{}` delivered: {:?}", name, view, levels);
        }
        for minute in ["high", "low"] {
            assert_eq!(received(levels, minute), 0, "{}: `{}` came at the minute: {:?}", name, minute, levels);
            assert!(received(rows, minute) > 24, "{}: {:?}", name, rows);
        }
    }
}

#[test]
fn a_run_cut_at_a_horizon_reads_levels_and_decides_what_the_run_on_rows_decides() {
    let prog = program("@1m");
    // The twentieth session's label: its close, 21:30 UTC (the last bar's
    // start at 21:30 is the session's last minute).
    let whole = run(&prog, &serve());
    let labels: Vec<i64> = whole.bars.clone();
    assert!(labels.len() >= 40, "{} decision bars", labels.len());
    let horizon = labels[19];
    let opts = Replay {
        horizon: Some(horizon),
        ..Default::default()
    };
    let runs = three_runs(&prog, &serve, &opts);
    same_runs("double seven to a horizon", &runs);
    let [(cut, levels), (_, rows), _] = &runs;
    assert_eq!(cut.bars.last().copied(), Some(horizon), "the run ends at its horizon");
    assert!(cut.bars.len() < whole.bars.len());
    // The cut is the barrier's seq in the stream that carries the answers
    // (E-224): the run reads levels under it, and no minute.
    for name in MINUTES {
        assert_eq!(received(levels, name), 0, "`{}` came at the minute: {:?}", name, levels);
    }
    assert!(received(rows, "close") > 0, "{:?}", rows);
    // And it is the whole run's prefix.
    let prefix: Vec<String> = whole
        .decisions
        .iter()
        .filter(|d| d.t <= horizon)
        .map(|d| format!("{} {}", d.t, whole.describe_decision(&d.decision)))
        .collect();
    let got: Vec<String> = cut.decisions.iter().map(|d| format!("{} {}", d.t, cut.describe_decision(&d.decision))).collect();
    assert_eq!(got, prefix);
}

/// Six winter trade dates of NQ, each a session from 23:00 UTC the evening
/// before to 21:30 UTC, six bars at fixed times: two before UTC midnight,
/// four after. The market is flat at 4800 but for one dip to 4700 at bar
/// `dip` of the third date; the bar after the dip stays under 4790 and the
/// one after that trades through it.
fn dipped(dip: usize) -> Arc<DataService> {
    common::init();
    let mut records = vec![def(3, "NQH4", "NQ", "2024-03-15T13:30:00")];
    let minutes = [-60, -30, 120, 540, 870, 1290];
    let day = t("2024-01-02");
    for n in 0..6 {
        for (k, m) in minutes.iter().enumerate() {
            let (open, close) = match (n * minutes.len() + k).checked_sub(2 * minutes.len() + dip) {
                Some(0) => (4800.0, 4700.0),
                Some(1) => (4700.0, 4760.0),
                Some(2) => (4780.0, 4800.0),
                _ => (4800.0, 4800.0),
            };
            records.push(bar(3, day + n as i64 * DAY + m * MIN, open, close, 500));
        }
    }
    let meta = Metadata {
        version: 3,
        dataset: "GLBX.MDP3".into(),
        schema: Some(6),
        start: t("2024-01-01") as u64,
        end: Some(t("2024-01-31") as u64),
        limit: None,
        stype_in: Some(1),
        stype_out: 0,
        ts_out: false,
        symbol_cstr_len: 71,
        symbols: vec![],
        partial: vec![],
        not_found: vec![],
        mappings: vec![],
    };
    let mut store = Store::temporary(&format!("day-order-{}-{}", dip, std::process::id())).unwrap();
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta, &records), "fixture").unwrap();
    let reviewed: BTreeMap<String, String> = [("reviewed".to_string(), "complete".to_string())].into_iter().collect();
    let (fetched, _) = futures(&raw, &Options::default()).unwrap();
    fetched.ingest(&mut store, "databento", "databento", &reviewed).unwrap();
    DataService::new(store)
}

/// E-207. A `day` order works for the session of the first bar it could
/// fill at (semantic model, orders), and a Globex session runs through UTC
/// midnight. The order's day was the UTC date: a stop sent in the evening
/// expired at midnight with most of its session ahead, and one sent before
/// the close was still working in the next session's evening.
#[test]
fn a_day_order_lives_for_its_session_not_for_the_utc_date() {
    let src = "strategy day_stop {
  data { class future   need bars @1m from 2024-01-01   need sessions, point_value   require reviewed   prefer latest }
  uses calendar, bars, book
  calendars { session = sessions }
  clock { decide on base }
  universe { universe(A, T) :- close(A, T, _). }
  params { low : Price<USD> = 4750 USD/contract   level : Price<USD> = 4790 USD/contract }
  rules {
    rel dip(A: Future, @T)
    dip(A, T) :- universe(A, T), close(A, T, P), P < low.
  }
  decisions {
    silence hold
    orders  moc
    decide(T, hold(A, 1 contracts, stop(level, day))) :- dip(A, T), flat(A, T).
  }
  execution futures_house with { orders moc }
  report { calendar session   periods 252 per year }
}";
    let prog = common::program(src, "day_stop");
    let expired = |r: &RunResult| r.dropped.iter().filter(|(_, _, why)| why.contains("expired")).count();
    // Sent at 23:01 UTC on the 3rd, the session's first bar; the level
    // trades at 02:00 on the 4th, in the same session.
    let evening = run(&prog, &dipped(0));
    assert_eq!(
        evening.decisions.len(),
        1,
        "{:?}",
        evening.decisions.iter().map(|d| evening.describe_decision(&d.decision)).collect::<Vec<_>>()
    );
    let at: Vec<(i64, f64)> = evening.fills.iter().map(|f| (f.t, f.price)).collect();
    assert_eq!(at.len(), 1, "the stop fills in its session: {:?}, {} expired", at, expired(&evening));
    assert!(at[0].0 > t("2024-01-04") && at[0].0 <= t("2024-01-04T02:01:00"), "filled at {}", at[0].0);
    assert!((at[0].1 - 4790.0).abs() < 5.0, "at {}", at[0].1);
    assert_eq!(expired(&evening), 0);
    // Sent at 14:31 on the 4th; its one bar left in the session, 21:30,
    // stays under the level, and the next session opens at 23:00 the same
    // UTC date and trades through it.
    let late = run(&prog, &dipped(4));
    assert_eq!(late.decisions.len(), 1);
    let at: Vec<(i64, f64)> = late.fills.iter().map(|f| (f.t, f.price)).collect();
    assert!(at.is_empty(), "the stop died with its session: {:?}", at);
    assert_eq!(expired(&late), 1);
}
