//! 08-levels end to end on minute bars. A strategy on a calendar coarser
//! than the bars it asks reads the bars of its calendar: the three-minute
//! strategy over a minute store receives three-minute rows and no minute;
//! five three-minute bars accumulated in a fifteen-minute strategy are read
//! as three-minute rows (a finer calendar's view is delivered where the
//! decision calendar's periods are unions of its own, E-225). Each run is
//! the run on the minutes and the run with no pushdown, bit for bit
//! (Theorem L-6.1), with every bar present and with holes in the bars,
//! whole, cut at a horizon and under a bounded window.

#![allow(clippy::result_large_err)]

use abt_tests as common;

use abt_kernel::analysis::analyse;
use abt_kernel::check::Program;
use abt_kernel::compiler::normalise;
use abt_kernel::kernel::{Dataset, ExecConfig, Replay, RunResult};
use abt_kernel::verify::tv;

const SYMS: [&str; 4] = ["AAA", "BBB", "CCC", "XYZ"];
const BARS: [&str; 5] = ["open", "high", "low", "close", "volume"];

/// Twelve days of minute bars; with `holes`, one name misses a minute in
/// seven and another twenty minutes of every hour, so that whole buckets
/// of the finer calendars are empty for it.
fn market(p: &Program, holes: bool) -> Dataset {
    let mut ds = abt_kernel::data::synthetic_for_program(p, &SYMS, (2022, 1, 3), 12, 7);
    if holes {
        let mut minutes: Vec<i64> = ds.facts["close"].iter().filter_map(|tu| tu[1].as_time()).collect();
        minutes.sort_unstable();
        minutes.dedup();
        let index = |t: i64| minutes.partition_point(|&m| m < t);
        let mut names: Vec<u32> = ds.facts["close"].iter().filter_map(|tu| tu[0].as_equity()).collect();
        names.sort_unstable();
        names.dedup();
        for rel in BARS {
            ds.facts.get_mut(rel).unwrap().retain(|tu| {
                let (Some(e), Some(t)) = (tu[0].as_equity(), tu[1].as_time()) else { return true };
                let i = index(t);
                !((e == names[1] && i % 7 == 3) || (e == names[2] && (20..40).contains(&(i % 60))))
            });
        }
    }
    ds
}

type Counts = Vec<(String, u64)>;

fn counting(p: &Program, ds: &Dataset, cfg: ExecConfig, opts: &Replay) -> (RunResult, Counts) {
    common::run_keeping(p, None, ds, cfg, opts, |_, k| Ok(k.store_counts().into_iter().map(|(n, rows, _)| (n, rows)).collect::<Counts>())).unwrap_or_else(|e| panic!("{}: {}", p.strategy, e))
}

/// The run on levels, the run that keeps every relation's rows, and the
/// run with no pushdown.
fn three(p: &Program, ds: &Dataset, cfg: &ExecConfig, opts: &Replay) -> [(RunResult, Counts); 3] {
    let levels = counting(p, ds, cfg.clone(), opts);
    let rows = counting(p, ds, cfg.clone(), &Replay { keep_unread: true, ..opts.clone() });
    let local = counting(p, ds, ExecConfig { pushdown: false, ..cfg.clone() }, opts);
    [levels, rows, local]
}

fn same(what: &str, runs: &[(RunResult, Counts); 3]) {
    let reference = tv::digest(&runs[2].0);
    for (arm, (r, _)) in ["levels", "rows"].iter().zip(runs) {
        if let Some((line, x, y)) = tv::first_difference(&reference, &tv::digest(r)) {
            panic!("{}: {} changes line {}:\n  local: {}\n  {}: {}", what, arm, line, x, arm, y);
        }
        assert_eq!(r.final_cash.to_bits(), runs[2].0.final_cash.to_bits(), "{}: {}", what, arm);
    }
}

fn received(counts: &Counts, name: &str) -> u64 {
    counts.iter().filter(|(n, _)| n == name).map(|(_, r)| *r).sum()
}

fn total(counts: &Counts) -> u64 {
    counts.iter().map(|(_, r)| *r).sum()
}

/// A three-minute strategy on minute bars: it buys a name whose bar closed
/// above its open on volume, and sells it when a bar closes below; the
/// volume is the last five bars' (fifteen minutes of it).
fn three_minute() -> Program {
    let src = common::StrategyParts {
        name: "three_minute".into(),
        needs: "need bars @1m   need listing".into(),
        calendars: Some("m3 = minutes(3)".into()),
        clock: "decide on m3".into(),
        universe: "universe(A, T) :- close@m3(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel acc(A: Equity, @T, V: Quantity<Shares>)\n    acc(A, T, V) :- universe(A, T), V = sum(X) over (T1 in rows[5], volume@m3(A, T1, X)).".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), close@m3(A, T, P), open@m3(A, T, O), P > O, acc(A, T, V), V > 0 shares, flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), close@m3(A, T, P), open@m3(A, T, O), P < O, Q = -Q0.".into(),
        report: "calendar m3   periods 32760 per year".into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "three_minute")
}

/// A fifteen-minute strategy that accumulates five three-minute bars: the
/// accumulation is a rule on the three-minute calendar, read as of the
/// fifteen-minute bar.
fn fifteen_of_threes() -> Program {
    let src = common::StrategyParts {
        name: "fifteen_of_threes".into(),
        needs: "need bars @1m   need listing".into(),
        calendars: Some("m15 = minutes(15)\n    m3 = minutes(3)".into()),
        clock: "decide on m15".into(),
        universe: "universe(A, T) :- close@m15(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel acc(A: Equity, @T: m3, V: Quantity<Shares>)\n    acc(A, T, V) :- volume@m3(A, T, _), V = sum(X) over (T1 in rows[5], volume@m3(A, T1, X)).\n    rel peak(A: Equity, @T: m3, H: Price<USD>)\n    peak(A, T, H) :- high@m3(A, T, _), H = max(X) over (T1 in rows[5], high@m3(A, T1, X)).".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), acc(A, T0, V) asof T, V > 0 shares, peak(A, T1, H) asof T, close@m15(A, T, P), open@m15(A, T, O), P > O, H >= P, flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), close@m15(A, T, P), open@m15(A, T, O), P < O, Q = -Q0.".into(),
        report: "calendar m15   periods 6552 per year".into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "fifteen_of_threes")
}

#[test]
fn a_three_minute_strategy_over_a_minute_store_reads_three_minute_bars() {
    let p = three_minute();
    for holes in [false, true] {
        let ds = market(&p, holes);
        let runs = three(&p, &ds, &ExecConfig::from_program(&p), &Replay::default());
        same(&format!("three_minute (holes {})", holes), &runs);
        let [(r, levels), (_, rows), (_, local)] = &runs;
        assert!(r.fills.len() > 50, "the book trades: {} fills", r.fills.len());
        // No minute of any bar relation comes to the run on levels; every
        // minute of those it reads comes to the other two.
        for name in BARS {
            assert_eq!(received(levels, name), 0, "`{}` came at the minute: {:?}", name, levels);
        }
        for name in ["open", "close", "volume"] {
            assert!(received(rows, name) > 2000 && received(rows, name) == received(local, name), "`{}`: {:?}", name, rows);
        }
        // What comes instead is a row a name and three-minute bar of each
        // level: a third of the minutes with every bar present, never more.
        let minutes = received(rows, "close");
        for (name, n) in levels.iter().filter(|(n, _)| n.starts_with("pushed.") || n.starts_with("level.")) {
            assert!(
                *n > 0 && *n * 3 <= minutes + 3 * SYMS.len() as u64 * 12 * (1 + holes as u64 * 20),
                "`{}`: {} rows for {} minutes",
                name,
                n,
                minutes
            );
        }
        if !holes {
            assert_eq!(received(levels, "pushed.view::close@m3#1.0") * 3, minutes, "{:?}", levels);
        }
        assert!(total(levels) * 2 < total(rows), "{} tuples on levels against {} on rows", total(levels), total(rows));
    }
}

/// L-4.3: a level answers at the decision calendar's labels alone. In a run
/// that reads the volume of a bar from its level, a read at a decision bar
/// is the level's row; a read at a minute inside a bar finds no row, and is
/// noted as the error the fold halts on at the bar's end, not passed off as
/// a bar with no volume.
#[test]
fn a_bar_read_off_the_decision_labels_of_a_run_on_levels_is_noted_for_the_halt() {
    let p = three_minute();
    let ds = market(&p, false);
    let (_, (on, off)) = common::run_keeping(&p, None, &ds, ExecConfig::from_program(&p), &Replay::default(), |r, k| {
        let sym = k.parse_binding("AAA").ok().and_then(|v| v.as_equity()).expect("AAA is an instrument");
        let label = *r.bars.last().expect("the run has bars");
        let on = (k.bar_volume(sym, label), k.off_level_read().map(|e| e.to_string()));
        let off = (k.bar_volume(sym, label - 60_000_000_000), k.off_level_read().map(|e| e.to_string()));
        Ok((on, off))
    })
    .unwrap_or_else(|e| panic!("{}", e));
    assert!(on.0.is_some_and(|v| v > 0.0) && on.1.is_none(), "a decision bar's volume is its level's row: {:?}", on);
    assert_eq!(off.0, None, "no level row a minute before the label");
    let halt = off.1.expect("the read off the labels is noted");
    assert!(halt.contains("volume") && halt.contains("2022-01-18T10:29:00, which is no bar of the decision calendar"), "{}", halt);
}

#[test]
fn five_three_minute_bars_accumulated_on_a_fifteen_minute_clock_are_read_as_three_minute_bars() {
    let p = fifteen_of_threes();
    // The compiler says so: the volume and the high are read on `m3` (the
    // accumulations' inputs) and on `m15` (the execution's), and no minute.
    let a = analyse(&p, &normalise(&p), None, -40);
    assert_eq!(a.levels.on_levels(), vec!["close", "high", "open", "volume"], "{}", a.levels.text());
    let volume = a.warnings.iter().find(|w| w.code == "A012" && w.message.starts_with("`volume` ")).expect("A012 of the volume");
    assert!(
        !volume.note && volume.message.contains("sum on `m3` (rule view::volume@m3#1)") && volume.message.contains("sum on `m15` (execution)"),
        "{}",
        volume.message
    );
    // And the rewritten form shows the accumulation over the level (R8).
    let c = abt_kernel::compiler::compile(&p, &Default::default());
    let r8: Vec<(&str, &str, &str)> = c
        .rewritten
        .log
        .entries
        .iter()
        .filter(|e| e.rewrite == "R8")
        .map(|e| (e.rule.as_str(), e.before.as_str(), e.after.as_str()))
        .collect();
    assert_eq!(
        r8,
        vec![
            (
                "fifteen_of_threes::acc#1",
                "V = sum(X) over (universe@m3(A, T1), T1 in rows[5] min 5, volume@m3(A, T1, X))",
                "sum over rows[5] min 5 of pushed.view::volume@m3#1.0  [sum of level (volume, m3, sum)]"
            ),
            (
                "fifteen_of_threes::peak#1",
                "H = max(X) over (universe@m3(A, T1), T1 in rows[5] min 5, high@m3(A, T1, X))",
                "max over rows[5] min 5 of pushed.view::high@m3#1.0  [max of level (high, m3, max)]"
            ),
        ]
    );
    for holes in [false, true] {
        let ds = market(&p, holes);
        let runs = three(&p, &ds, &ExecConfig::from_program(&p), &Replay::default());
        same(&format!("fifteen_of_threes (holes {})", holes), &runs);
        let [(r, levels), (_, rows), _] = &runs;
        assert!(r.fills.len() > 20, "the book trades: {} fills", r.fills.len());
        for name in BARS {
            assert_eq!(received(levels, name), 0, "`{}` came at the minute: {:?}", name, levels);
        }
        let minutes = received(rows, "volume");
        assert!(minutes > 2000, "{:?}", rows);
        // The accumulations read three-minute rows; the clock's own views
        // and the execution fifteen-minute rows.
        let threes = received(levels, "pushed.view::volume@m3#1.0");
        let fifteens = received(levels, "level.volume.sum");
        assert!(threes > 0 && fifteens > 0, "{:?}", levels);
        if !holes {
            assert_eq!((threes * 3, fifteens * 15), (minutes, minutes), "{:?}", levels);
        } else {
            assert!(threes * 3 >= minutes && threes < minutes && fifteens < threes, "{:?}", levels);
        }
        assert!(total(levels) * 2 < total(rows), "{} tuples on levels against {} on rows", total(levels), total(rows));
    }
}

#[test]
fn a_run_on_levels_cut_at_a_horizon_or_held_in_a_window_is_the_run_on_rows() {
    for p in [three_minute(), fifteen_of_threes()] {
        let ds = market(&p, true);
        let cfg = ExecConfig::from_program(&p);
        let whole = counting(&p, &ds, cfg.clone(), &Replay::default()).0;
        // Cut at a decision bar two thirds in: the cut is the barrier's seq
        // in the stream that carries the levels (E-224).
        let horizon = whole.bars[whole.bars.len() * 2 / 3];
        let runs = three(
            &p,
            &ds,
            &cfg,
            &Replay {
                horizon: Some(horizon),
                ..Default::default()
            },
        );
        same(&format!("{} to a horizon", p.strategy), &runs);
        assert_eq!(runs[0].0.bars.last().copied(), Some(horizon), "{}", p.strategy);
        for name in BARS {
            assert_eq!(received(&runs[0].1, name), 0, "{}: `{}` came at the minute under the cut", p.strategy, name);
        }
        // Opened late and holding only what its window reaches
        // (`History::Window`): the run on levels is the whole-history run.
        let mut late = cfg.clone();
        late.start = Some(whole.bars[whole.bars.len() / 2]);
        let reference = counting(
            &p,
            &ds,
            late.clone(),
            &Replay {
                keep_unread: true,
                ..Default::default()
            },
        )
        .0;
        late.trim_stores = true;
        let (trimmed, counts) = counting(&p, &ds, late, &Replay::default());
        if let Some((line, x, y)) = tv::first_difference(&tv::digest(&reference), &tv::digest(&trimmed)) {
            panic!("{}: the trimmed run on levels changes line {}:\n  whole: {}\n  trimmed: {}", p.strategy, line, x, y);
        }
        for name in BARS {
            assert_eq!(received(&counts, name), 0, "{}: `{}` came at the minute in the trimmed run", p.strategy, name);
        }
    }
}

/// A twenty-minute close read as of a half-hour clock: a half-hour bar can
/// fall inside a twenty-minute bucket, which the rule then reads open, from
/// the minutes received so far (Proposition L-4.2 does not hold: 30 is no
/// multiple of 20). Its window is answered from the minutes, and the run is
/// the run with no pushdown.
#[test]
fn a_view_on_a_calendar_a_decision_bar_can_fall_inside_is_read_from_the_minutes() {
    let src = common::StrategyParts {
        name: "thirty_of_twenties".into(),
        needs: "need bars @1m   need listing".into(),
        calendars: Some("m30 = minutes(30)\n    m20 = minutes(20)".into()),
        clock: "decide on m30".into(),
        universe: "universe(A, T) :- close@m30(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel c20(A: Equity, @T: m20, P: Price<USD>)\n    c20(A, T, P) :- close@m20(A, T, _), P = mean(X) over (T1 in rows[3], close@m20(A, T1, X)).".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), c20(A, T0, P0) asof T, close@m30(A, T, P), P > P0, flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), c20(A, T0, P0) asof T, close@m30(A, T, P), P < P0, Q = -Q0.".into(),
        report: "calendar m30   periods 3276 per year".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "thirty_of_twenties");
    for holes in [false, true] {
        let ds = market(&p, holes);
        let runs = three(&p, &ds, &ExecConfig::from_program(&p), &Replay::default());
        same(&format!("thirty_of_twenties (holes {})", holes), &runs);
        let [(r, levels), (_, rows), _] = &runs;
        assert!(r.fills.len() > 20, "the book trades: {} fills", r.fills.len());
        // The close stays at the minute for the twenty-minute view, whose
        // answers are not delivered; the volume is read on its level.
        assert_eq!(received(levels, "close"), received(rows, "close"), "{:?}", levels);
        assert_eq!(received(levels, "pushed.view::close@m20#1.0"), 0, "{:?}", levels);
        assert_eq!(received(levels, "volume"), 0, "{:?}", levels);
    }
}

// ---- E-219: the civil calendars of futures are of trade dates ----

const MIN: i64 = 60_000_000_000;
const HOUR: i64 = 60 * MIN;
const DAY: i64 = 24 * HOUR;

/// A Globex market: two roots' sessions for 30 trade dates from Monday
/// 2024-02-26, each from 18:00 New York the evening before to 17:00 New
/// York (23:00 to 22:00 UTC in winter, 22:00 to 21:00 from 2024-03-10), a
/// bar every fifteen minutes labelled at its close, and a session row
/// labelled at its last bar. Its trade dates cross three month ends inside
/// a session: Thursday 2024-02-29's evening opens March 1's session,
/// Sunday 2024-03-31's April 1's. `sessions` holds each trade date's
/// 00:00 UTC, its session's first bar and its last; `bars` each root's
/// (open, close) by bar.
struct Globex {
    ds: Dataset,
    sessions: Vec<(i64, i64, i64)>,
    bars: std::collections::BTreeMap<(String, i64), (f64, f64)>,
}

fn globex() -> Globex {
    use abt_kernel::kernel::{Contract, Value};
    let ny = |day: i64, clock: i64| day + clock + abt_wire::scalar::new_york_offset_on(day.div_euclid(DAY));
    let dates = abt_kernel::data::business_days((2024, 2, 26), 30);
    let mut ds = Dataset::new();
    let mut bars = std::collections::BTreeMap::new();
    let mut sessions = Vec::new();
    for (i, root) in ["ES", "NQ"].iter().enumerate() {
        let sym = ds.add_security(root, root, dates[0] - 3 * DAY, None);
        ds.contracts.insert(
            sym,
            Contract {
                multiplier: 50.0,
                future: true,
                commission_per_contract: Some(2.0),
                ..Default::default()
            },
        );
        let base = 4800.0 + 10_000.0 * i as f64;
        let mut g = 0i64;
        for &d in &dates {
            let (open, close) = (ny(d - DAY, 18 * HOUR), ny(d, 17 * HOUR));
            let day_row = d - DAY;
            ds.add("point_value", vec![Value::Equity(sym), Value::Time(day_row), Value::Num(50.0)]);
            ds.add("commission", vec![Value::Equity(sym), Value::Time(day_row), Value::Num(2.0)]);
            ds.add("usable", vec![Value::Equity(sym), Value::Time(day_row)]);
            let mut t = open + 15 * MIN;
            let first = t;
            while t <= close {
                let price = |x: f64| ((base + 40.0 * (x * 0.013 + i as f64).sin() + 3.0 * (x * 0.9).sin()) * 4.0).round() / 4.0;
                let (o, c) = (price(g as f64), price(g as f64 + 0.6));
                for (rel, v) in [
                    ("open", o),
                    ("high", o.max(c) + 0.25),
                    ("low", o.min(c) - 0.25),
                    ("close", c),
                    ("volume", (100 + (g * 37) % 400) as f64),
                ] {
                    ds.add(rel, vec![Value::Equity(sym), Value::Time(t), Value::Num(v)]);
                }
                bars.insert((root.to_string(), t), (o, c));
                g += 1;
                t += 15 * MIN;
            }
            let last = t - 15 * MIN;
            ds.add("session", vec![Value::Equity(sym), Value::Time(last), Value::Time(open)]);
            if i == 0 {
                sessions.push((d, first, last));
            }
        }
    }
    Globex { ds, sessions, bars }
}

/// A futures program on the trade days that reads each day's, week's and
/// month's first open and last close.
fn trade_dates_program() -> Program {
    let src = "strategy trade_dates {
  data { class future   need bars @1m   need sessions, point_value, commission   require reviewed   prefer latest }
  uses calendar, bars, book
  calendars { d = days   w = weeks(1)   m = months(1) }
  clock { decide on d }
  universe { universe(A, T) :- close@d(A, T, _). }
  params { qty : Quantity<Contracts> = 1 contracts }
  rules {
    rel dbar(A: Future, @T: d, O: Price<USD>, C: Price<USD>)
    dbar(A, T, O, C) :- open@d(A, T, O), close@d(A, T, C).
    rel wbar(A: Future, @T: w, O: Price<USD>, C: Price<USD>)
    wbar(A, T, O, C) :- open@w(A, T, O), close@w(A, T, C).
    rel mbar(A: Future, @T: m, O: Price<USD>, C: Price<USD>)
    mbar(A, T, O, C) :- open@m(A, T, O), close@m(A, T, C).
    observe wbar
    observe mbar
  }
  decisions {
    silence hold
    orders  market
    decide(T, trade(A, qty)) :- universe(A, T), dbar(A, T, O, C), C > O, flat(A, T).
    decide(T, trade(A, Q)) :- held(A, T, Q0), dbar(A, T, O, C), C < O, Q = -Q0.
  }
  execution futures_fixed_base
  report { calendar d   periods 252 per year }
}
";
    common::program(src, "trade_dates")
}

/// The (open, close) pairs a rule holds at `label`, sorted.
fn pairs(k: &mut abt_kernel::kernel::Kernel<'_>, rel: &str, label: i64) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = k
        .query(rel, label, &[])
        .unwrap_or_else(|e| panic!("{}: {}", rel, e))
        .into_iter()
        .map(|tu| {
            let x: Vec<f64> = tu.iter().filter_map(|v| v.as_f64()).collect();
            (x[0], x[1])
        })
        .collect();
    out.sort_by(|a, b| a.partial_cmp(b).unwrap());
    out
}

/// Both roots' first open at `first` and last close at `last`, sorted.
fn expected(g: &Globex, first: i64, last: i64) -> Vec<(f64, f64)> {
    let mut out: Vec<(f64, f64)> = ["ES", "NQ"].iter().map(|r| (g.bars[&(r.to_string(), first)].0, g.bars[&(r.to_string(), last)].1)).collect();
    out.sort_by(|a, b| a.partial_cmp(b).unwrap());
    out
}

/// E-219: on futures a day is a trade date, a week the trade dates of one
/// Monday-based week and a month those of one month. A Sunday-evening bar
/// is Monday's, in Monday's week; a month turns inside the session that
/// opens on its last evening; a day's close is its session's last close
/// and its open the session's first open.
#[test]
fn a_futures_day_week_and_month_are_of_trade_dates() {
    let g = globex();
    let p = trade_dates_program();
    assert!(p.trade_dates, "the future class trades in sessions");
    let (r, mut k) = common::run_kernel(&p, &g.ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("{}", e));
    // The days: one label a session, its last bar, decided at.
    let lasts: Vec<i64> = g.sessions.iter().map(|s| s.2).collect();
    assert_eq!(k.labels_of("d"), lasts);
    assert_eq!(r.bars, lasts);
    assert!(!r.fills.is_empty(), "the book trades");
    for &(_, first, last) in &g.sessions {
        assert_eq!(pairs(&mut k, "dbar", last), expected(&g, first, last), "the day of {}", last);
    }
    // The weeks: each ends at Friday's session; Monday's session, opened on
    // Sunday evening, starts it.
    let mut weeks: Vec<(i64, i64, i64)> = Vec::new();
    for &(d, first, last) in &g.sessions {
        let week = (d.div_euclid(DAY) + 3).div_euclid(7);
        match weeks.last_mut() {
            Some(w) if w.0 == week => w.2 = last,
            _ => weeks.push((week, first, last)),
        }
    }
    let week_labels: Vec<i64> = weeks.iter().map(|w| w.2).collect();
    assert_eq!(k.labels_of("w"), week_labels);
    assert_eq!(week_labels.len(), 6);
    for &(_, first, last) in &weeks {
        assert_eq!((last.div_euclid(DAY) + 3).rem_euclid(7), 4, "a week ends on a Friday");
        assert_eq!((first.div_euclid(DAY) + 3).rem_euclid(7), 6, "a week starts on a Sunday evening");
        assert_eq!(pairs(&mut k, "wbar", last), expected(&g, first, last), "the week to {}", last);
    }
    // The months: February ends with Thursday the 29th's session, March
    // with Friday the 29th's; March starts on February 29's evening and
    // April on March 31's.
    let at = |s: &str| abt_wire::scalar::parse_timestamp(s).unwrap();
    let session_of = |date: &str| *g.sessions.iter().find(|s| s.0 == at(date)).unwrap();
    let months = [("2024-02-26", "2024-02-29"), ("2024-03-01", "2024-03-29"), ("2024-04-01", "2024-04-05")];
    let month_labels: Vec<i64> = months.iter().map(|(_, to)| session_of(to).2).collect();
    assert_eq!(k.labels_of("m"), month_labels);
    assert_eq!(session_of("2024-03-01").1, at("2024-02-29T23:15:00"));
    assert_eq!(session_of("2024-04-01").1, at("2024-03-31T22:15:00"));
    for (from, to) in months {
        assert_eq!(pairs(&mut k, "mbar", session_of(to).2), expected(&g, session_of(from).1, session_of(to).2), "the month from {}", from);
    }
}

/// `day_start` and `month_start` on futures are of trade dates too (E-219),
/// as `days` and `months(1)` are: a day starts at the session's first bar,
/// on the evening before, and March at the session that opens on February
/// 29's evening, April at the one that opens on March 31's.
#[test]
fn day_start_and_month_start_on_futures_are_of_trade_dates() {
    let g = globex();
    let at = |s: &str| abt_wire::scalar::parse_timestamp(s).unwrap();
    for (builtin, want) in [
        ("day_start", g.sessions.iter().map(|s| s.1).collect::<Vec<i64>>()),
        ("month_start", vec![at("2024-02-25T23:15:00"), at("2024-02-29T23:15:00"), at("2024-03-31T22:15:00")]),
    ] {
        let name = format!("on_{}", builtin);
        let src = format!(
            "strategy {name} {{
  data {{ class future   need bars @1m   need sessions, point_value, commission   require reviewed   prefer latest }}
  uses calendar, bars, book
  clock {{ decide on base }}
  universe {{ universe(A, T) :- close(A, T, _). }}
  params {{ qty : Quantity<Contracts> = 1 contracts }}
  rules {{
    rel starts(@T)
    starts(T) :- bar(T), {builtin}(T).
  }}
  decisions {{
    silence hold
    orders  market
    decide(T, trade(A, qty)) :- universe(A, T), starts(T).
  }}
  execution futures_fixed_base
  report {{ calendar base   periods 252 per year }}
}}
"
        );
        let p = common::program(&src, &name);
        let r = common::run(&p, &g.ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("{}: {}", name, e));
        let mut got: Vec<i64> = r.decisions.iter().map(|d| d.t).collect();
        got.dedup();
        assert_eq!(got, want, "{}", builtin);
    }
}

/// A futures book on a calendar of trade dates: in on a bar that closed
/// above its open on volume, out on one that closed below.
fn futures_on(cal: &str) -> Program {
    let src = format!(
        "strategy on_{name} {{
  data {{ class future   need bars @1m   need sessions, point_value, commission   require reviewed   prefer latest }}
  uses calendar, bars, book
  calendars {{ c = {cal} }}
  clock {{ decide on c }}
  universe {{ universe(A, T) :- close@c(A, T, _). }}
  params {{ qty : Quantity<Contracts> = 1 contracts }}
  rules {{
    rel acc(A: Future, @T, V: Quantity<Contracts>)
    acc(A, T, V) :- universe(A, T), V = sum(X) over (T1 in rows[2], volume@c(A, T1, X)).
  }}
  decisions {{
    silence hold
    orders  market
    decide(T, trade(A, qty)) :- universe(A, T), close@c(A, T, P), open@c(A, T, O), P > O, acc(A, T, V), V > 0 contracts, flat(A, T).
    decide(T, trade(A, Q)) :- held(A, T, Q0), close@c(A, T, P), open@c(A, T, O), P < O, Q = -Q0.
  }}
  execution futures_fixed_base
  report {{ calendar c   periods 252 per year }}
}}
",
        name = cal.replace(['(', ')'], ""),
    );
    common::program(&src, &format!("on_{}", cal.replace(['(', ')'], "")))
}

/// L-6.1 on trade dates (E-219): a futures book deciding on `days`,
/// `weeks(1)` or `months(1)` reads its bars as levels, each bucket a trade
/// date's session or sessions across the UTC days and months the store
/// partitions its minutes by (a session from 22:00 UTC on Sunday 2024-03-31
/// to Monday's 21:00 is April's), and is the run on the minutes and the
/// run with no pushdown, bit for bit; so it is cut at that Monday's label.
#[test]
fn a_futures_run_on_trade_dates_reads_levels_as_the_rows() {
    let g = globex();
    for cal in ["days", "weeks(1)", "months(1)"] {
        let p = futures_on(cal);
        let cfg = ExecConfig::from_program(&p);
        let runs = three(&p, &g.ds, &cfg, &Replay::default());
        same(&format!("futures on {}", cal), &runs);
        let [(r, levels), (_, rows), _] = &runs;
        assert!(!r.bars.is_empty(), "{}", cal);
        for name in BARS {
            assert_eq!(received(levels, name), 0, "{}: `{}` came at the minute: {:?}", cal, name, levels);
        }
        assert!(received(rows, "close") > 5000, "{}: {:?}", cal, rows);
        if cal == "days" {
            assert!(r.fills.len() > 4, "{}: {} fills", cal, r.fills.len());
            let monday = g.sessions.iter().find(|s| s.0 == abt_wire::scalar::parse_timestamp("2024-04-01").unwrap()).unwrap().2;
            let cut = three(
                &p,
                &g.ds,
                &cfg,
                &Replay {
                    horizon: Some(monday),
                    ..Default::default()
                },
            );
            same("futures on days to April 1", &cut);
            assert_eq!(cut[0].0.bars.last().copied(), Some(monday));
        }
    }
}

/// E-219 leaves equities as they were: their days, weeks and months are
/// UTC dates, which are their trade dates too, so the run with the trade
/// dates' keys is the run, byte for byte.
#[test]
fn an_equity_run_keeps_its_civil_periods() {
    let src = common::StrategyParts {
        name: "equity_days".into(),
        needs: "need bars @1m   need listing".into(),
        calendars: Some("d = days\n    w = weeks(1)\n    m = months(1)".into()),
        clock: "decide on d".into(),
        universe: "universe(A, T) :- close@d(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel wk(A: Equity, @T: w, C: Price<USD>)\n    wk(A, T, C) :- close@w(A, T, C).\n    rel mo(A: Equity, @T: m, C: Price<USD>)\n    mo(A, T, C) :- close@m(A, T, C).".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), close@d(A, T, P), wk(A, T0, W) asof T, P > W, flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), close@d(A, T, P), mo(A, T1, M) asof T, P < M, Q = -Q0.".into(),
        report: "calendar d   periods 252 per year".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "equity_days");
    assert!(!p.trade_dates, "an equity class has no sessions");
    let ds = abt_kernel::data::synthetic_for_program(&p, &SYMS, (2022, 1, 24), 15, 7);
    let mut traded = p.clone();
    traded.trade_dates = true;
    let cfg = ExecConfig::from_program(&p);
    let (utc, k) = common::run_kernel(&p, &ds, cfg.clone()).unwrap_or_else(|e| panic!("{}", e));
    let (keyed, k2) = common::run_kernel(&traded, &ds, cfg).unwrap_or_else(|e| panic!("{}", e));
    assert!(!utc.fills.is_empty(), "the book trades");
    if let Some((line, x, y)) = tv::first_difference(&tv::digest(&utc), &tv::digest(&keyed)) {
        panic!("the trade dates' keys change line {}:\n  UTC: {}\n  trade dates: {}", line, x, y);
    }
    assert_eq!(utc.final_cash.to_bits(), keyed.final_cash.to_bits());
    for cal in ["d", "w", "m"] {
        assert_eq!(k.labels_of(cal), k2.labels_of(cal), "{}", cal);
    }
    // The weeks end on Fridays; the months on January's last business day
    // and the market's last.
    let weeks = k.labels_of("w");
    assert!(weeks.len() == 3 && weeks.iter().all(|w| (w.div_euclid(DAY) + 3).rem_euclid(7) == 4), "{:?}", weeks);
    let months: Vec<i64> = k.labels_of("m").iter().map(|t| t.div_euclid(DAY) * DAY).collect();
    assert_eq!(
        months,
        vec![abt_wire::scalar::parse_timestamp("2022-01-31").unwrap(), abt_wire::scalar::parse_timestamp("2022-02-11").unwrap()]
    );
}
