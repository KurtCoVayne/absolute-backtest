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
