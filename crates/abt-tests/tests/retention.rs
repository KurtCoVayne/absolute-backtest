//! The retention horizon (06-performance 3.1, `Kernel::trim_stores`): a run
//! that drops the stored rows behind its lookback at every barrier decides,
//! fills and holds what the run keeping every row does, on every corpus
//! program and both books, alone and with the worker kernels, under the set
//! evaluator and the block evaluator (ERRATA E-150: no plan runs and no
//! relation is read as columns behind the horizon); and it holds fewer rows
//! wherever the market is longer than the lookback. A run a plan makes
//! through the kernel service keeps only its window when asked to (a run
//! request's `history`, ERRATA E-180) and writes what the run keeping its
//! history writes, from the market's first bar or from its middle. And a
//! tuple received after its bar (ERRATA E-181): the run that keeps only its
//! window derives again what the tuple contradicts and writes what the
//! whole run writes, or halts where it no longer holds what that takes.

#![allow(clippy::result_large_err)]

use abt_kernel::kernel::{DataClient, Dataset, ExecConfig, Replay, RunError, RunResult};
use abt_kernel::verify::tv;
use abt_kernel::Program;
use abt_query::kernel::{History, RunRequest};
use abt_tests as common;
use abt_tests::{golden_inputs, golden_programs, run_kernel};

#[test]
fn a_trimmed_run_equals_the_whole_run_on_every_corpus_program_and_both_books() {
    let mut programs = 0;
    let mut trimmed_somewhere = false;
    for path in golden_programs() {
        let (p, ds) = golden_inputs(&path).unwrap();
        let whole = run_kernel(&p, &ds, ExecConfig::from_program(&p)).map(|(r, k)| (tv::digest(&r), k.store_rows()));
        for (threads, block) in [(1, false), (4, false), (1, true), (4, true)] {
            let mut cfg = ExecConfig::from_program(&p);
            cfg.trim_stores = true;
            cfg.threads = threads;
            cfg.parallel_min_rows = 1;
            cfg.block_eval = block;
            cfg.block_identity = block;
            let trimmed = run_kernel(&p, &ds, cfg).map(|(r, k)| (tv::digest(&r), k.store_rows(), k.stats().trimmed_rows));
            match (&whole, &trimmed) {
                (Ok((d0, rows0)), Ok((d1, rows1, dropped))) => {
                    if d0 != d1 {
                        let (at, a, b) = tv::first_difference(d0, d1).unwrap_or((0, String::new(), String::new()));
                        panic!(
                            "{} ({} thread(s), block {}): the trimmed run differs at line {}:\n  whole:   {}\n  trimmed: {}",
                            p.strategy, threads, block, at, a, b
                        );
                    }
                    assert!(rows1 <= rows0, "{}: trimmed holds {} rows, whole {}", p.strategy, rows1, rows0);
                    if *dropped > 0 {
                        trimmed_somewhere = true;
                        assert!(rows1 < rows0, "{}: {} rows dropped but {} held of {}", p.strategy, dropped, rows1, rows0);
                    }
                }
                (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{}: the runs halt differently", p.strategy),
                _ => panic!("{}: one run halts and the other does not: {:?} against {:?}", p.strategy, whole.as_ref().err(), trimmed.as_ref().err()),
            }
        }
        programs += 1;
    }
    assert!(programs >= 24, "{} programs ran", programs);
    assert!(trimmed_somewhere, "no program had rows behind its horizon: the test exercised nothing");
}

/// MW14 over a market longer than its horizon (the golden market's 80 weekly
/// bars are under the 71 the book looks back over, so the corpus gate never
/// trims it): 120 names over six years, so that most names are first priced
/// long after their first row (the total-return index is a recursion back
/// to it, E-126); whole against trimmed, alone and on four workers, under
/// the set and the block evaluators.
#[test]
fn mw14_over_a_market_longer_than_its_horizon_is_trimmed_and_equal() {
    let names: Vec<String> = (0..120).map(|i| format!("S{:03}", i)).collect();
    let syms: Vec<&str> = names.iter().map(String::as_str).collect();
    let p = abt_tests::program(&abt_tests::corpus_source("company", "mw14"), "mw14");
    let ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2010, 1, 4), 1500, 11);
    let (whole, k0) = run_kernel(&p, &ds, ExecConfig::from_program(&p)).unwrap();
    let (d0, rows0) = (tv::digest(&whole), k0.store_rows());
    assert!(whole.bars.len() > 200, "{} bars", whole.bars.len());
    assert!(whole.fills.len() > 100, "{} fills", whole.fills.len());
    for (threads, block) in [(1, false), (4, false), (1, true), (4, true)] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.trim_stores = true;
        cfg.threads = threads;
        cfg.block_eval = block;
        let (r, k) = run_kernel(&p, &ds, cfg).unwrap();
        let d1 = tv::digest(&r);
        if d0 != d1 {
            let (at, a, b) = tv::first_difference(&d0, &d1).unwrap_or((0, String::new(), String::new()));
            panic!(
                "mw14 ({} thread(s), block {}): the trimmed run differs at line {}:\n  whole:   {}\n  trimmed: {}",
                threads, block, at, a, b
            );
        }
        if block {
            assert!(k.plan_counts().iter().any(|c| c.1 && c.2 > 0), "no plan ran: {:?}", k.plan_counts());
        }
        let dropped = k.stats().trimmed_rows;
        assert!(dropped > 0 && k.store_rows() < rows0, "nothing trimmed: {} dropped, {} of {} rows held", dropped, k.store_rows(), rows0);
    }
}

/// One run through a kernel service over a data service of its own holding
/// `ds`: its last frame and what it wrote.
fn made(p: &Program, ds: &Dataset, pg: &abt_query::kernel::Program, point: &[(String, String)], history: History, start: Option<i64>) -> (abt_query::kernel::Ran, common::RunRows) {
    let (_data, kernels, store) = common::plan_services_over(p, ds, 1);
    let req = RunRequest {
        point: point.to_vec(),
        start,
        history: Some(history),
        ..Default::default()
    };
    let ran = kernels[0].run(pg, &req).unwrap_or_else(|e| panic!("{}: {}", p.strategy, e));
    let rows = common::run_rows(&store, &ran.run_id);
    (ran, rows)
}

/// The run keeping its history against the run keeping only its window,
/// both through the service: the same run (its id), the same last frame and
/// the same rows written. The rows the window run dropped and held.
fn window_equals_whole(p: &Program, ds: &Dataset, pg: &abt_query::kernel::Program, point: &[(String, String)], start: Option<i64>) -> (u64, u64, u64) {
    let what = format!(
        "{} from {}",
        p.strategy,
        start.map(abt_kernel::kernel::time::format_timestamp).unwrap_or_else(|| "its first bar".into())
    );
    let (whole, rows0) = made(p, ds, pg, point, History::All, start);
    let (window, rows1) = made(p, ds, pg, point, History::Window, start);
    assert_eq!(whole.run_id, window.run_id, "{}: the history a run keeps is no part of its id", what);
    assert_eq!(whole.status, window.status, "{}", what);
    common::assert_same_run_rows(&what, &rows0, &rows1);
    if whole.status != "completed" {
        return (0, 0, 0);
    }
    assert_eq!(
        (&whole.report["history"], &window.report["history"]),
        (&serde_json::json!("all"), &serde_json::json!("window")),
        "{}",
        what
    );
    for k in ["bars", "decisions", "fills"] {
        assert_eq!(whole.report[k], window.report[k], "{}: the report's `{}`", what, k);
    }
    assert_eq!(
        whole.report["final_cash"].as_f64().map(f64::to_bits),
        window.report["final_cash"].as_f64().map(f64::to_bits),
        "{}",
        what
    );
    assert_eq!(whole.report["rows_dropped"], serde_json::json!(0), "{}: the run keeping its history dropped rows", what);
    let n = |r: &abt_query::kernel::Ran, k: &str| r.report[k].as_u64().unwrap_or_else(|| panic!("{}: the report's `{}`", what, k));
    (n(&window, "rows_dropped"), n(&window, "rows_held"), n(&whole, "rows_held"))
}

/// A run a plan makes (through the kernel service, its outputs written to
/// the data service) that keeps only its window writes what the run keeping
/// its whole history writes (ERRATA E-180), on every corpus program and
/// both books: every relation of the run but the counts that follow the way
/// it was made. From the market's first bar and from the middle of its
/// decision bars, where the run that trims is as warm as the one that does
/// not (the horizon is the eviction's own cutoff and there is none before a
/// row is dropped, E-181; E-146's hole).
#[test]
fn a_plan_run_that_keeps_only_its_window_writes_what_the_whole_run_writes_on_every_corpus_program_and_both_books() {
    let mut programs = 0;
    let mut dropped: Vec<String> = Vec::new();
    for path in golden_programs() {
        let src = std::fs::read_to_string(&path).unwrap();
        let (p, ds) = golden_inputs(&path).unwrap();
        let pg = common::plan_program(&src, &p.strategy);
        // R8L over the short windows `golden_inputs` gives it, as a point.
        let point: Vec<(String, String)> = if p.strategy == "r8l" {
            [("atr_rows", "3"), ("med_rows", "6"), ("med_min", "3")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
        } else {
            Vec::new()
        };
        let middle = {
            let (_data, kernels, _store) = common::plan_services_over(&p, &ds, 1);
            let s = kernels[0].sample(&pg, &point).unwrap_or_else(|e| panic!("{}: {}", p.strategy, e));
            s.first.zip(s.last).map(|(a, b)| a + (b - a) / 2)
        };
        for start in [None, middle] {
            let (gone, held, of) = window_equals_whole(&p, &ds, &pg, &point, start);
            if gone > 0 {
                assert!(held < of, "{}: {} rows dropped but {} held of {}", p.strategy, gone, held, of);
                dropped.push(format!("{}{}", p.strategy, if start.is_some() { " (from the middle)" } else { "" }));
            }
        }
        programs += 1;
    }
    eprintln!("rows dropped in: {}", dropped.join(", "));
    assert!(programs >= 24, "{} programs ran", programs);
    assert!(dropped.len() > 4, "rows were behind the horizon only in: {:?}", dropped);
}

/// MW14 through the service over a market longer than its horizon (the
/// golden market never trims it): the run keeping only its window drops
/// most of its rows and writes what the whole run writes, from the market's
/// first bar and from its middle.
#[test]
fn mw14_made_by_a_plan_over_a_market_longer_than_its_horizon_keeps_only_its_window_and_writes_the_whole_runs_rows() {
    let names: Vec<String> = (0..120).map(|i| format!("S{:03}", i)).collect();
    let syms: Vec<&str> = names.iter().map(String::as_str).collect();
    let src = abt_tests::corpus_source("company", "mw14");
    let p = abt_tests::program(&src, "mw14");
    let ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2010, 1, 4), 1500, 11);
    let pg = common::plan_program(&src, "mw14");
    let middle = {
        let (_data, kernels, _store) = common::plan_services_over(&p, &ds, 1);
        let s = kernels[0].sample(&pg, &Vec::new()).unwrap();
        s.first.zip(s.last).map(|(a, b)| a + (b - a) / 2)
    };
    assert!(middle.is_some());
    for start in [None, middle] {
        let (gone, held, of) = window_equals_whole(&p, &ds, &pg, &[], start);
        assert!(gone > 0 && 2 * held < of, "mw14 from {:?}: {} rows dropped, {} held of {}", start, gone, held, of);
    }
}

/// R8L over a market longer than its horizon (a session's window is taken
/// to span up to a year of base bars, so the golden market's thirty days of
/// minute bars are never trimmed by the corpus gates): the roots of the
/// golden market over 420 days. The run that drops what is behind its
/// horizon decides and fills as the whole run, under the set evaluator
/// alone and the block evaluator on four workers; and through the kernel service
/// the run keeping only its window writes what the whole run writes, from
/// the market's first bar and from its middle (ERRATA E-180).
#[test]
fn r8l_over_a_market_longer_than_its_horizon_is_trimmed_and_equal_in_process_and_made_by_a_plan() {
    // The seeded market ruins the book in its second month: it goes on
    // (`ruin continue`), the rest of the book as it is written.
    let src = abt_tests::corpus_source("company", "r8l").replace("execution futures_fixed_base", "execution futures_fixed_base with { ruin continue }");
    assert!(src.contains("ruin continue"));
    let (p, _) = common::golden_inputs_of(&src, "r8l").unwrap();
    let syms = [
        "ES", "NQ", "KC", "6J", "ZB", "ZF", "ZN", "RTY", "ZT", "CL", "GC", "HE", "HO", "LE", "NG", "PL", "RB", "SI", "ZC", "ZL", "ZM", "ZS", "ZW", "GF", "SB", "ETH",
    ];
    let ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2022, 1, 3), 420, 11);
    let started = std::time::Instant::now();
    let (whole, k0) = run_kernel(&p, &ds, ExecConfig::from_program(&p)).unwrap();
    let (d0, rows0) = (tv::digest(&whole), k0.store_rows());
    drop(k0);
    eprintln!(
        "r8l whole: {:.1} s, {} bars, {} decisions, {} fills, {} rows",
        started.elapsed().as_secs_f64(),
        whole.bars.len(),
        whole.decisions.len(),
        whole.fills.len(),
        rows0
    );
    assert!(whole.decisions.len() > 50 && whole.fills.len() > 20, "{} decisions, {} fills", whole.decisions.len(), whole.fills.len());
    // The set evaluator alone and the block evaluator on four workers: a
    // run of this market is a quarter of a minute.
    for (threads, block) in [(1, false), (4, true)] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.trim_stores = true;
        cfg.threads = threads;
        cfg.parallel_min_rows = 1;
        cfg.block_eval = block;
        cfg.block_identity = block;
        let started = std::time::Instant::now();
        let (r, k) = run_kernel(&p, &ds, cfg).unwrap();
        eprintln!(
            "r8l trimmed ({} thread(s), block {}): {:.1} s, {} rows dropped, {} held",
            threads,
            block,
            started.elapsed().as_secs_f64(),
            k.stats().trimmed_rows,
            k.store_rows()
        );
        let d1 = tv::digest(&r);
        if d0 != d1 {
            let (at, a, b) = tv::first_difference(&d0, &d1).unwrap_or((0, String::new(), String::new()));
            panic!(
                "r8l ({} thread(s), block {}): the trimmed run differs at line {}:\n  whole:   {}\n  trimmed: {}",
                threads, block, at, a, b
            );
        }
        let dropped = k.stats().trimmed_rows;
        assert!(
            dropped > 1_000_000 && k.store_rows() + dropped <= rows0,
            "r8l: {} rows dropped, {} of {} held",
            dropped,
            k.store_rows(),
            rows0
        );
    }
    let pg = common::plan_program(&src, "r8l");
    let point: Vec<(String, String)> = [("atr_rows", "3"), ("med_rows", "6"), ("med_min", "3")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    let middle = whole.bars.first().zip(whole.bars.last()).map(|(a, b)| a + (b - a) / 2);
    for start in [None, middle] {
        let (gone, held, of) = window_equals_whole(&p, &ds, &pg, &point, start);
        assert!(gone > 0 && held < of, "r8l from {:?}: {} rows dropped, {} held of {}", start, gone, held, of);
    }
}

/// A book whose relations read a name's close through every kind of
/// window: its last `k` rows by a running group (`win`'s mean), its `k`
/// rows before the bar under a test, which the general path walks (bars
/// the anchor holds at and the conjunction does not), a month of the
/// calendar (`cal`), its previous row (`back`), and a latch over them, a
/// recursion down each name's rows (`kept`). All four are observed.
fn late_book(clock: Option<&str>, numerics: &str, lo: f64) -> String {
    let weekly = clock.is_some();
    let rules = [
        "    rel px(A: Equity, @T, P: Price<USD>)",
        if weekly {
            "    px(A, T, P) :- close@weekly(A, T, P)."
        } else {
            "    px(A, T, P) :- close(A, T, P)."
        },
        "    rel win(A: Equity, @T, M: Price<USD>, N: Count)",
        "    win(A, T, M, N) :- px(A, T, P),",
        "        M = mean(Q) over (T1 in rows[k], px(A, T1, Q)),",
        "        N = count(Q) over (T1 in prior_rows[k] min 0, px(A, T1, Q), Q >= lo).",
        "    rel cal(A: Equity, @T, S: Price<USD>)",
        "    cal(A, T, S) :- universe(A, T), S = mean(Q) over (T1 in window[1mo] min 1, px(A, T1, Q)).",
        "    rel back(A: Equity, @T, T0: Timestamp, P0: Price<USD>)",
        "    back(A, T, T0, P0) :- universe(A, T), prev_row(A, T, T0), px(A, T0, P0).",
        "    rel hot(A: Equity, @T)",
        "    hot(A, T) :- win(A, T, M, N), px(A, T, P), P > M, N > 2.",
        "    rel warm(A: Equity, @T)",
        "    warm(A, T) :- cal(A, T, S), back(A, T, T0, P0), P0 >= S * 0.98.",
        "    rel kept(A: Equity, @T)",
        "    kept(A, T) :- latch[hot, warm](A, T).",
        "    observe win",
        "    observe cal",
        "    observe back",
        "    observe kept",
    ]
    .join("\n");
    common::StrategyParts {
        name: "latebook".into(),
        needs: "need bars @1d complete   need listing".into(),
        uses: "calendar, bars, state, book".into(),
        calendars: clock.map(|_| "weekly = weeks(1)".to_string()),
        clock: clock.unwrap_or("decide on base").into(),
        universe: if weekly {
            "universe(A, T) :- traded@weekly(A, T).".into()
        } else {
            common::StrategyParts::default().universe
        },
        params: format!("    k : Count = 6\n    lo : Price<USD> = {:.2} USD/share\n    w : Scalar = 0.02", lo),
        rules,
        decides: "    decide(T, hold(A, w)) :- kept(A, T).\n    decide(T, hold(A, 0)) :- held(A, T, _), not kept(A, T).".into(),
        execution: common::FRICTIONLESS.replace("numerics running", numerics),
        report: if weekly {
            "calendar weekly   periods 52 per year".into()
        } else {
            common::StrategyParts::default().report
        },
        ..Default::default()
    }
    .render()
}

/// The late book's program and market: 24 names over `days` days, two of
/// them missing a bar every few days, the book's floor at the median close.
fn late_market(clock: Option<&str>, numerics: &str, days: usize) -> (Program, Dataset) {
    let names: Vec<String> = (0..24).map(|i| format!("S{:03}", i)).collect();
    let syms: Vec<&str> = names.iter().map(String::as_str).collect();
    let first = common::program(&late_book(clock, numerics, 100.0), "latebook");
    let mut ds = abt_kernel::data::synthetic_for_program(&first, &syms, (2018, 1, 2), days, 29);
    let mut closes: Vec<f64> = ds.facts["close"].iter().filter_map(|tu| tu[2].as_f64()).collect();
    closes.sort_by(f64::total_cmp);
    let lo = closes[closes.len() / 2];
    let mut bars: Vec<i64> = ds.facts["close"].iter().filter_map(|tu| tu[1].as_time()).collect();
    bars.sort_unstable();
    bars.dedup();
    for rel in ["open", "high", "low", "close", "volume"] {
        ds.facts.get_mut(rel).unwrap().retain(|tu| {
            let (Some(e), Some(t)) = (tu[0].as_equity(), tu[1].as_time()) else { return true };
            let i = bars.partition_point(|&d| d < t);
            !((e == 3 && i % 5 == 2) || (e == 17 && i % 7 == 4))
        });
    }
    (common::program(&late_book(clock, numerics, lo), "latebook"), ds)
}

/// `ds` with the closes `late` picks (by name and by the bar's place among
/// the market's bars) received that many days after their bars; how many.
fn with_late_closes(mut ds: Dataset, late: impl Fn(u32, usize) -> Option<i64>) -> (Dataset, usize) {
    const DAY: i64 = 86_400_000_000_000;
    let mut bars: Vec<i64> = ds.facts["close"].iter().filter_map(|tu| tu[1].as_time()).collect();
    bars.sort_unstable();
    bars.dedup();
    let closes = std::mem::take(ds.facts.get_mut("close").unwrap());
    let mut n = 0;
    for tu in closes {
        let (e, t) = (tu[0].as_equity().unwrap(), tu[1].as_time().unwrap());
        match late(e, bars.partition_point(|&d| d < t)) {
            Some(days) => {
                ds.add_available("close", tu, t + days * DAY);
                n += 1;
            }
            None => ds.add("close", tu),
        }
    }
    (ds, n)
}

/// A run over a data service that writes its outputs there.
fn run_writing(p: &Program, client: &DataClient, cfg: ExecConfig) -> Result<RunResult, RunError> {
    let opts = Replay {
        write_outputs: true,
        ..Default::default()
    };
    abt_kernel::kernel::run_on(p, None, client, cfg, &opts)
}

/// A tuple received after its bar was decided (ERRATA E-181): the run that
/// drops what is behind its horizon keeps what it derived before the
/// tuple's bar, derives again what it derived from there on, and reads its
/// ledgers there again; it writes what the run keeping its whole history
/// writes, which forgets every result and derives again what it is asked.
/// On the late book under a daily and a weekly clock, running sums and two
/// passes: closes of three names received three days late through the
/// market, on a name that misses bars among them; the trimmed run under the
/// set and the block evaluators, alone and on four workers. The whole run
/// is the same with its window caches and without them (a bar a window's
/// anchor holds at keeps counting after a late tuple), and under the block
/// evaluator.
#[test]
fn a_trimmed_run_that_receives_tuples_late_writes_what_the_whole_run_receiving_them_writes() {
    for (clock, numerics) in [(None, "numerics running"), (None, "numerics two_pass"), (Some("decide on weekly"), "numerics two_pass")] {
        let (p, ds) = late_market(clock, numerics, 320);
        let (ds, late) = with_late_closes(ds, |e, i| ([3, 7, 11].contains(&e) && (i + e as usize).is_multiple_of(37)).then_some(3));
        assert!(late > 15, "{} late closes", late);
        let name = format!("the late book ({}, {})", clock.unwrap_or("decide on base"), numerics);
        let run = |trim: bool, block: bool, threads: usize, cache: bool| {
            let client = common::client(&p, &ds);
            let mut cfg = ExecConfig::from_program(&p);
            cfg.trim_stores = trim;
            cfg.block_eval = block;
            cfg.block_identity = block;
            cfg.threads = threads;
            cfg.parallel_min_rows = 1;
            cfg.window_cache = cache;
            let r = run_writing(&p, &client, cfg).unwrap_or_else(|e| panic!("{}: {}", name, e));
            let rows = common::run_rows(&client, &r.run_id);
            (r, rows)
        };
        let (whole, rows0) = run(false, false, 1, true);
        assert!(whole.late.len() > 5, "{}: {} tuples were late", name, whole.late.len());
        assert!(
            whole.decisions.len() > 20 && whole.fills.len() > 5,
            "{}: {} decisions, {} fills",
            name,
            whole.decisions.len(),
            whole.fills.len()
        );
        for (ledger, least) in [("ledger.win", 200), ("ledger.cal", 200), ("ledger.back", 200), ("ledger.kept", 20)] {
            let n = rows0.iter().find(|(n, _)| n == ledger).map(|(_, r)| r.len()).unwrap_or(0);
            assert!(n > least, "{}: {} rows of `{}`", name, n, ledger);
        }
        if clock.is_none() && numerics.ends_with("two_pass") {
            // The caches are a part of the configuration the binding
            // records: every other relation is held equal.
            let (_, uncached) = run(false, false, 1, false);
            let but_binding = |rows: &common::RunRows| -> common::RunRows { rows.iter().filter(|(n, _)| n != "binding").cloned().collect() };
            common::assert_same_run_rows(&format!("{}, whole without its window caches", name), &but_binding(&rows0), &but_binding(&uncached));
        }
        let (_, by_block) = run(false, true, 1, true);
        common::assert_same_run_rows(&format!("{}, whole under the block evaluator", name), &rows0, &by_block);
        for (block, threads) in [(false, 1), (false, 4), (true, 1), (true, 4)] {
            let (trimmed, rows1) = run(true, block, threads, true);
            let what = format!("{}, trimmed ({} evaluator, {} thread(s))", name, if block { "block" } else { "set" }, threads);
            assert_eq!(whole.run_id, trimmed.run_id, "{}", what);
            assert_eq!(whole.late.len(), trimmed.late.len(), "{}", what);
            assert!(trimmed.stats.trimmed_rows > 0, "{}: nothing was behind the horizon", what);
            common::assert_same_run_rows(&what, &rows0, &rows1);
        }
    }
}

/// A tuple received so long after its bar that the run keeping only its
/// window no longer holds what the bar read (ERRATA E-181): the run halts
/// and says so, in the words the query layer reads; it does not go on over
/// results it cannot derive again. The rows it wrote are the whole run's
/// first rows: the whole run is then made into the same store, and holds
/// what it holds in a store of its own.
#[test]
fn a_trimmed_run_halts_on_a_tuple_received_behind_its_window_and_the_whole_run_is_made_into_the_same_store() {
    let (p, ds) = late_market(None, "numerics two_pass", 460);
    let (ds, late) = with_late_closes(ds, |e, i| (e == 7 && i == 300).then_some(45));
    assert_eq!(late, 1);
    let cfg = |trim: bool| {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.trim_stores = trim;
        cfg
    };
    let store = common::client(&p, &ds);
    let halted = run_writing(&p, &store, cfg(true)).map(|r| r.decisions.len()).expect_err("the run halts");
    let why = halted.to_string();
    assert!(why.contains(abt_wire::LATE_BEHIND_WINDOW) && why.contains("--history all"), "{}", why);
    let again = run_writing(&p, &store, cfg(false)).unwrap_or_else(|e| panic!("the whole run into the halted run's store: {}", e));
    assert_eq!(again.late.len(), 1);
    let alone = common::client(&p, &ds);
    let whole = run_writing(&p, &alone, cfg(false)).unwrap();
    assert_eq!(again.run_id, whole.run_id);
    assert_eq!(tv::digest(&again), tv::digest(&whole));
    common::assert_same_run_rows("the whole run made after the halt", &common::run_rows(&alone, &whole.run_id), &common::run_rows(&store, &again.run_id));
}
