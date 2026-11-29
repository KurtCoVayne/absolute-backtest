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

use abt_kernel::kernel::{Dataset, ExecConfig};
use abt_kernel::verify::tv;
use abt_kernel::Program;
use abt_query::kernel::{History, RunRequest};
use abt_tests as common;
use abt_tests::{golden_inputs, golden_programs, run_kernel, run_writing};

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
    eprintln!(
        "{}: {} rows dropped, {} reads behind the horizon, {} answered with nothing",
        what,
        n(&window, "rows_dropped"),
        n(&window, "horizon_reads"),
        n(&window, "horizon_misses")
    );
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

/// A tuple received after its bar was decided (ERRATA E-181): the run that
/// drops what is behind its horizon keeps what it derived before the
/// tuple's bar, derives again what it derived from there on, and reads its
/// ledgers there again; it writes what the run keeping its whole history
/// writes, which forgets every result and derives again what it is asked.
/// On the late book under a daily and a weekly clock, running sums and two
/// passes: closes of three names received three days late through the
/// market, on a name that misses bars among them; the trimmed run under the
/// set and the block evaluators, alone and on four workers (where a run
/// whose bars derived again read behind its horizon halts instead, which no
/// run on one thread does: `Fold::settle_late`). The whole run
/// is the same with its window caches and without them (a bar a window's
/// anchor holds at keeps counting after a late tuple), and under the block
/// evaluator.
#[test]
fn a_trimmed_run_that_receives_tuples_late_writes_what_the_whole_run_receiving_them_writes() {
    let (mut went_on, mut halted): (Vec<String>, Vec<String>) = (Vec::new(), Vec::new());
    for (clock, numerics) in [(None, "numerics running"), (None, "numerics two_pass"), (Some("decide on weekly"), "numerics two_pass")] {
        let (p, ds) = late_market(clock, numerics, 320);
        let (ds, late) = with_late_closes(ds, |e, i| ([3, 7, 11].contains(&e) && (i + e as usize).is_multiple_of(37)).then_some(3));
        assert!(late > 15, "{} late closes", late);
        let name = format!("the late book ({}, {})", clock.unwrap_or("decide on base"), numerics);
        let made = |trim: bool, block: bool, threads: usize, cache: bool| {
            let client = common::client(&p, &ds);
            let mut cfg = ExecConfig::from_program(&p);
            cfg.trim_stores = trim;
            cfg.block_eval = block;
            cfg.block_identity = block;
            cfg.threads = threads;
            cfg.parallel_min_rows = 1;
            cfg.window_cache = cache;
            run_writing(&p, &client, cfg).map(|r| {
                let rows = common::run_rows(&client, &r.run_id);
                (r, rows)
            })
        };
        let run = |trim: bool, block: bool, threads: usize, cache: bool| made(trim, block, threads, cache).unwrap_or_else(|e| panic!("{}: {}", name, e));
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
            let what = format!("{}, trimmed ({} evaluator, {} thread(s))", name, if block { "block" } else { "set" }, threads);
            match made(true, block, threads, true) {
                Ok((trimmed, rows1)) => {
                    eprintln!(
                        "{}: goes on over {} late tuples, {} rows dropped, {} reads behind the horizon, {} answered with nothing",
                        what,
                        trimmed.late.len(),
                        trimmed.stats.trimmed_rows,
                        trimmed.stats.horizon_reads,
                        trimmed.stats.horizon_misses
                    );
                    assert_eq!(whole.run_id, trimmed.run_id, "{}", what);
                    assert_eq!(whole.late.len(), trimmed.late.len(), "{}", what);
                    assert!(trimmed.stats.trimmed_rows > 0, "{}: nothing was behind the horizon", what);
                    common::assert_same_run_rows(&what, &rows0, &rows1);
                    went_on.push(what);
                }
                // What the bars derived again read was behind the horizon
                // (`Fold::settle_late`): the run does not go on over it.
                // Met on the workers alone, under the set evaluator: a
                // worker derives the bars again over a `rows` window it
                // walks back for, a bar past what the memo holds.
                Err(e) => {
                    let e = e.to_string();
                    eprintln!("{}: halts ({})", what, e);
                    assert!(threads > 1, "{}: {}", what, e);
                    assert!(e.contains(abt_wire::LATE_BEHIND_WINDOW) && e.contains("--history all"), "{}: {}", what, e);
                    halted.push(what);
                }
            }
        }
    }
    eprintln!("went on: {:?}\nhalted: {:?}", went_on, halted);
    assert!(went_on.len() >= 8, "the trimmed run went on over its late tuples in {:?} alone", went_on);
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

// ---------------------------------------------------------------------
// The review of E-180 and E-181 (Nov 28): a run that keeps only its window
// held against the run that keeps its history where the tests above do not
// look. A chain of lookbacks is inside the horizon (the horizon is the
// longest chain's); what no constant bounds (a `rows` window first asked
// for in mid-run, a name back after a long absence, a tuple received at
// the horizon's edge) halts the window run, in the words the query layer
// reads, and the plan executor makes the run again with its whole history.
// ---------------------------------------------------------------------

/// A daily book around the given parameters, rules and decide rules, its
/// aggregates in two passes.
fn review_book(name: &str, params: &str, rules: &[&str], decides: &[&str]) -> String {
    review_book_under(name, "numerics two_pass", params, rules, decides)
}

/// `review_book` under the given numerics.
fn review_book_under(name: &str, numerics: &str, params: &str, rules: &[&str], decides: &[&str]) -> String {
    common::StrategyParts {
        name: name.into(),
        params: params.into(),
        rules: rules.join("\n"),
        decides: decides.join("\n"),
        execution: common::FRICTIONLESS.replace("numerics running", numerics),
        ..Default::default()
    }
    .render()
}

/// The late market's gaps: S003 misses one bar in five and S017 one in
/// seven.
fn late_gaps(e: u32, i: usize) -> bool {
    (e == 3 && i % 5 == 2) || (e == 17 && i % 7 == 4)
}

/// What two makings of one run differ in, but for the counts
/// `assert_same_run_rows` leaves out: each relation that differs, with its
/// rows' counts and the first row that does.
fn unlike(a: &common::RunRows, b: &common::RunRows) -> Vec<String> {
    if a.iter().map(|(n, _)| n).ne(b.iter().map(|(n, _)| n)) {
        return vec!["the relations written".into()];
    }
    let mut out = Vec::new();
    for ((n, x), (_, y)) in a.iter().zip(b) {
        if x == y || ["report", "coverage", "plans"].contains(&n.as_str()) {
            continue;
        }
        let first = (0..x.len().max(y.len())).find(|&i| x.get(i) != y.get(i));
        let row = |rows: &[Vec<String>]| {
            first
                .and_then(|i| rows.get(i))
                .map(|r| r.iter().map(|v| v.chars().take(24).collect::<String>()).collect::<Vec<_>>().join(" "))
                .unwrap_or_else(|| "no row".into())
        };
        out.push(format!("{} ({} rows against {}; first [{}] against [{}])", n, x.len(), y.len(), row(x), row(y)));
    }
    out
}

/// The book's program and its market: 24 names over `days` days from
/// 2018-01-02, less the bars `gap` picks (by name and by the bar's place
/// among the market's bars), and the market's bars.
fn review_market(src: &str, name: &str, days: usize, gap: impl Fn(u32, usize) -> bool) -> (Program, Dataset, Vec<i64>) {
    let names: Vec<String> = (0..24).map(|i| format!("S{:03}", i)).collect();
    let syms: Vec<&str> = names.iter().map(String::as_str).collect();
    let p = common::program(src, name);
    let mut ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2018, 1, 2), days, 29);
    let mut bars: Vec<i64> = ds.facts["close"].iter().filter_map(|tu| tu[1].as_time()).collect();
    bars.sort_unstable();
    bars.dedup();
    for rel in ["open", "high", "low", "close", "volume"] {
        ds.facts.get_mut(rel).unwrap().retain(|tu| {
            let (Some(e), Some(t)) = (tu[0].as_equity(), tu[1].as_time()) else { return true };
            !gap(e, bars.partition_point(|&d| d < t))
        });
    }
    (p, ds, bars)
}

/// The run keeping its history against the run keeping only its window,
/// each through a kernel service over a store of its own: what each
/// decided and what the window run dropped and read behind its horizon,
/// printed; then the same rows written.
fn window_against_whole(p: &Program, ds: &Dataset, pg: &abt_query::kernel::Program, start: Option<i64>, least_decisions: u64) {
    let differs = window_unlike_whole(p, ds, pg, start, least_decisions);
    assert!(differs.is_empty(), "{}, its window against its history:\n  {}", p.strategy, differs.join("\n  "));
}

/// `window_against_whole` without its last assertion: what the two runs'
/// rows differ in.
fn window_unlike_whole(p: &Program, ds: &Dataset, pg: &abt_query::kernel::Program, start: Option<i64>, least_decisions: u64) -> Vec<String> {
    let (whole, rows0) = made(p, ds, pg, &[], History::All, start);
    let (window, rows1) = made(p, ds, pg, &[], History::Window, start);
    for (history, r) in [("all", &whole), ("window", &window)] {
        eprintln!(
            "{} with history {}: {}, {} decisions, {} fills, {} rows dropped, {} held, {} reads behind the horizon, {} answered with nothing",
            p.strategy, history, r.status, r.report["decisions"], r.report["fills"], r.report["rows_dropped"], r.report["rows_held"], r.report["horizon_reads"], r.report["horizon_misses"]
        );
    }
    assert_eq!(whole.status, "completed", "{}", p.strategy);
    assert!(
        whole.report["decisions"].as_u64().unwrap_or(0) >= least_decisions,
        "{}: the whole run decided {}",
        p.strategy,
        whole.report["decisions"]
    );
    assert!(window.report["rows_dropped"].as_u64().unwrap_or(0) > 0, "{}: nothing was behind the horizon", p.strategy);
    assert_eq!(whole.run_id, window.run_id, "{}", p.strategy);
    let differs = unlike(&rows0, &rows1);
    for d in &differs {
        eprintln!("{}: the window run differs in {}", p.strategy, d);
    }
    differs
}

/// A relation with a calendar lookback of its own that another rule reads
/// through a lag is first asked for at a bar already `skip` old, and reads
/// `back` before that: `skip + back` behind the bar decided. The retention
/// horizon is the longest chain of lookbacks (`chain_reach`, ERRATA E-180;
/// the longest single lookback dropped the rows `gain` reads, and the
/// window run decided nothing, saying nothing). The window run writes the
/// whole run's rows, and the whole run made afterwards into the store that
/// holds the window run's rows completes there.
#[test]
fn a_plan_run_that_keeps_only_its_window_writes_what_the_whole_run_writes_when_a_lag_reads_a_relation_with_a_lag_of_its_own() {
    let src = review_book(
        "chained",
        "    back : Duration = 40d\n    skip : Duration = 40d\n    w : Scalar = 0.02",
        &[
            "    rel gain(A: Equity, @T, G: Scalar)",
            "    gain(A, T, G) :- universe(A, T), close(A, T, P1), lag(T, back, T0), close(A, T0, P0), G = P1 / P0 - 1.",
            "    rel past(A: Equity, @T, G: Scalar)",
            "    past(A, T, G) :- universe(A, T), lag(T, skip, T1), gain(A, T1, G).",
            "    observe past",
        ],
        &[
            "    decide(T, hold(A, w)) :- past(A, T, G), G > 0.",
            "    decide(T, hold(A, 0)) :- held(A, T, _), past(A, T, G), G <= 0.",
        ],
    );
    let (p, ds, _) = review_market(&src, "chained", 300, |_, _| false);
    let pg = common::plan_program(&src, "chained");
    {
        let (_data, kernels, _store) = common::plan_services_over(&p, &ds, 1);
        let req = |history| RunRequest {
            history: Some(history),
            ..Default::default()
        };
        let first = kernels[0].run(&pg, &req(History::Window)).unwrap();
        assert_eq!(first.status, "completed");
        let _ = kernels[0].release(&first.run_id);
        let again = kernels[0]
            .run(&pg, &req(History::All))
            .unwrap_or_else(|e| panic!("chained: the whole run into the window run's store is refused: {}", e));
        assert_eq!(
            (again.status.as_str(), &again.run_id),
            ("completed", &first.run_id),
            "chained: the whole run into the window run's store"
        );
    }
    window_against_whole(&p, &ds, &pg, None, 50);
}

/// The same chain inside one rule: a calendar window whose rows read a
/// lagged row, asked for at month starts only, so that most of the
/// window's bars are solved for the first time `span` after they closed.
/// Nested lookbacks add up in the horizon (`chain_reach`, E-180).
#[test]
fn a_plan_run_that_keeps_only_its_window_writes_what_the_whole_run_writes_when_a_calendar_window_reads_a_lagged_row() {
    let src = review_book(
        "nested",
        "    span : Duration = 40d\n    back : Duration = 40d\n    w : Scalar = 0.02",
        &[
            "    rel lagged(A: Equity, @T, M: Price<USD>)",
            "    lagged(A, T, M) :- universe(A, T), month_start(T), M = mean(P0) over (T1 in window[span] min 1, universe(A, T1), lag(T1, back, T0), close(A, T0, P0)).",
            "    observe lagged",
        ],
        &[
            "    decide(T, hold(A, w)) :- lagged(A, T, M), close(A, T, P), P > M.",
            "    decide(T, hold(A, 0)) :- held(A, T, _), lagged(A, T, M), close(A, T, P), P <= M.",
        ],
    );
    let (p, ds, _) = review_market(&src, "nested", 300, |_, _| false);
    let pg = common::plan_program(&src, "nested");
    window_against_whole(&p, &ds, &pg, None, 20);
}

/// A window run through a kernel service that meets a read behind its
/// window it cannot answer as its whole history would (ERRATA E-180): it
/// halts, in the words the query layer reads (not a late tuple's), saying
/// how to make it whole; it does not go on and write other rows. The rows
/// it wrote are the whole run's first rows: the run made again with its
/// whole history into the same store completes, and holds there what it
/// holds in a store of its own. The halt's reason.
fn window_halts_and_the_whole_run_follows(p: &Program, ds: &Dataset, pg: &abt_query::kernel::Program, least_decisions: u64) -> String {
    let (_data, kernels, store) = common::plan_services_over(p, ds, 1);
    let req = |history| RunRequest {
        history: Some(history),
        ..Default::default()
    };
    let halted = kernels[0].run(pg, &req(History::Window)).unwrap_or_else(|e| panic!("{}: {}", p.strategy, e));
    eprintln!("{} with history window: {}", p.strategy, halted.status);
    assert!(
        halted.status.starts_with("halted(") && halted.status.contains(abt_wire::BEHIND_WINDOW) && halted.status.contains("--history all"),
        "{}: the window run did not halt on a read behind its window: {}",
        p.strategy,
        halted.status
    );
    assert!(!halted.status.contains(abt_wire::LATE_BEHIND_WINDOW), "{}: no tuple was late: {}", p.strategy, halted.status);
    let again = kernels[0]
        .run(pg, &req(History::All))
        .unwrap_or_else(|e| panic!("{}: the whole run into the halted run's store: {}", p.strategy, e));
    assert_eq!(again.status, "completed", "{}: the whole run into the halted run's store", p.strategy);
    let (whole, rows0) = made(p, ds, pg, &[], History::All, None);
    assert_eq!((whole.status.as_str(), &whole.run_id), ("completed", &again.run_id), "{}", p.strategy);
    assert!(
        whole.report["decisions"].as_u64().unwrap_or(0) >= least_decisions,
        "{}: the whole run decided {}",
        p.strategy,
        whole.report["decisions"]
    );
    common::assert_same_run_rows(&format!("{}, made whole after its window run halted", p.strategy), &rows0, &common::run_rows(&store, &again.run_id));
    halted.status
}

/// A book whose `win` is each name's mean close over its last `k` rows,
/// asked for only from `first` on when a date is given.
fn rows_book(name: &str, k: usize, numerics: &str, first: Option<&str>) -> String {
    let win = format!(
        "    win(A, T, M) :- px(A, T, P),{} M = mean(Q) over (T1 in rows[k], px(A, T1, Q)).",
        if first.is_some() { " T >= first," } else { "" }
    );
    let params = format!(
        "    k : Count = {}\n    w : Scalar = 0.02{}",
        k,
        first.map(|d| format!("\n    first : Timestamp = {}", d)).unwrap_or_default()
    );
    review_book_under(
        name,
        numerics,
        &params,
        &[
            "    rel px(A: Equity, @T, P: Price<USD>)",
            "    px(A, T, P) :- universe(A, T), close(A, T, P).",
            "    rel win(A: Equity, @T, M: Price<USD>)",
            &win,
            "    observe win",
        ],
        &[
            "    decide(T, hold(A, w)) :- win(A, T, M), px(A, T, P), P > M.",
            "    decide(T, hold(A, 0)) :- held(A, T, _), win(A, T, M), px(A, T, P), P <= M.",
        ],
    )
}

/// A `rows` window group is fed forward bar by bar from its first call,
/// and the first call walks back for the rows before it
/// (`Kernel::rows_walk`: N anchored bars, a checkpoint's span and slack).
/// A group first called after the stores were trimmed (here a rule that
/// asks for the window only from a date on; a guard that first holds for a
/// name in mid-run is the same call) walks over what the horizon left: the
/// derived rows of N + 3 bars of the calendar (`Kernel::evict_memo`). That
/// is fewer rows than N for a name that has a row every other bar, and no
/// window at the checkpoint the group's sums are rebuilt at, so that a name
/// with every row would have its mean by another order of additions. The
/// run that keeps only its window halts at the walk's first bar behind its
/// horizon (ERRATA E-180), and the whole run follows. (A run from the
/// middle of its market does not meet it over its first bars: nothing is
/// trimmed before the executor has its own windows' bars.)
#[test]
fn a_plan_run_that_keeps_only_its_window_halts_on_a_rows_window_first_asked_for_in_mid_run() {
    // S005 has a row at every other bar.
    let sparse = |e: u32, i: usize| e == 5 && i % 2 == 1;
    // From the market's first bar, the window asked for from a date on:
    // every name's group is first called there. The 220th bar is 40 bars
    // after the checkpoint of a window of 60.
    for (name, k, numerics, at, gaps) in [("guardsparse", 30, "numerics two_pass", 201, true), ("guardsums", 60, "numerics running", 220, false)] {
        let gap = |e: u32, i: usize| gaps && sparse(e, i);
        let (_, ds, bars) = review_market(&rows_book(name, k, numerics, None), name, 300, gap);
        let first = abt_kernel::kernel::time::format_timestamp(bars[at]);
        let src = rows_book(name, k, numerics, Some(&first));
        let p = common::program(&src, name);
        let pg = common::plan_program(&src, name);
        let why = window_halts_and_the_whole_run_follows(&p, &ds, &pg, 50);
        assert!(why.contains("`win`"), "{}: the halt names the relation whose window walked back: {}", name, why);
    }
}

/// ERRATA E-134: a name absent for longer than the horizon. At its first
/// bar back, the library's `prev_row` walks `universe` back for the name's
/// previous row (`universe(A, T1) asof T0`). Behind the horizon the run
/// holds of a relation that is not temporally recursive its latest result
/// alone, so the walk finds no row where the whole run finds the name's
/// last bar before its absence, and `back` would have no row for it. The
/// run that keeps only its window halts at the walk's first bar it cannot
/// answer (E-180), naming the relation, and the whole run follows. S007
/// has no bar from the 120th to the 180th. (A name listed in mid-run meets
/// the same walk, where the whole run finds nothing either: the run cannot
/// tell the two apart and halts on both.)
#[test]
fn a_plan_run_that_keeps_only_its_window_halts_on_the_previous_row_of_a_name_absent_for_longer_than_its_horizon() {
    let src = prev_book("absent", None);
    let (p, ds, _) = review_market(&src, "absent", 300, |e, i| e == 7 && (120..=180).contains(&i));
    let pg = common::plan_program(&src, "absent");
    let why = window_halts_and_the_whole_run_follows(&p, &ds, &pg, 50);
    assert!(why.contains("`universe`"), "the halt names the relation read behind the horizon: {}", why);
}

/// The plan executor over the same book and market (ERRATA E-180): the run
/// it asked to keep only its window halts at the read behind it, and is
/// made again with its whole history under the same id, into the same
/// store. The outcome is the one of the plan executed with `--history
/// all`, with a warning that says what happened; under `--history window`
/// the run stays halted, with the reason.
#[test]
fn a_plan_makes_a_run_that_halts_on_a_read_behind_its_window_again_with_its_whole_history() {
    use abt_query::plan::exec::{execute, Endpoints, Options};
    let src = prev_book("absent", None);
    let (p, ds, _) = review_market(&src, "absent", 300, |e, i| e == 7 && (120..=180).contains(&i));
    let pg = common::plan_program(&src, "absent");
    let study = abt_query::plan::plan(&abt_query::plan::parse("study absent { program absent\n steps { run main } }").unwrap(), "absent").unwrap();
    let executed = |history: Option<History>| {
        let (data, kernels) = common::plan_services(&p, &ds, 1);
        let opts = Options { history, ..Options::default() };
        let ex = execute(&study, &pg, &Endpoints { data: &data, kernels: &kernels }, &opts).unwrap_or_else(|e| panic!("{:?}: {}", history, e));
        (data, ex)
    };
    let dropped = |data: &abt_query::data::Data, run: &str| abt_query::run::Run::read(data, run).unwrap().report["stats"]["trimmed_rows"].as_u64();

    let (data, ex) = executed(None);
    let o = &ex.outcomes[0];
    assert_eq!(o.status, "completed", "{:?}", o.warnings);
    assert_eq!(dropped(&data, &o.run_id), Some(0), "the run was made again with its whole history");
    let said: Vec<&str> = o.warnings.iter().map(|w| w.message.as_str()).filter(|m| m.contains("made again with its whole history")).collect();
    assert!(
        said.len() == 1 && said[0].contains(abt_wire::BEHIND_WINDOW) && !said[0].contains(abt_wire::LATE_BEHIND_WINDOW),
        "{:?}",
        o.warnings
    );

    let (_, all) = executed(Some(History::All));
    let a = &all.outcomes[0];
    assert!(a.warnings.iter().all(|w| !w.message.contains("made again")), "{:?}", a.warnings);
    assert_eq!((&o.run_id, &o.binding), (&a.run_id, &a.binding));
    assert_eq!((json(&o.returns), json(&o.trading), json(&o.trades)), (json(&a.returns), json(&a.trading), json(&a.trades)));
    assert_eq!(
        o.curve.iter().map(|(t, v)| (*t, v.to_bits())).collect::<Vec<_>>(),
        a.curve.iter().map(|(t, v)| (*t, v.to_bits())).collect::<Vec<_>>()
    );
    assert!(o.curve.len() > 250 && a.trading.fills > 50, "{} bars of the curve, {} fills", o.curve.len(), a.trading.fills);

    let (_, window) = executed(Some(History::Window));
    let w = &window.outcomes[0];
    assert!(
        w.status.starts_with("halted(") && w.status.contains(abt_wire::BEHIND_WINDOW) && w.status.contains("--history all"),
        "{}",
        w.status
    );
}

fn json<T: serde::Serialize>(x: &T) -> String {
    serde_json::to_string(x).unwrap()
}

/// A book that reads each name's previous row through a derived relation
/// (`back`), alone or beside a `rows` window of `k` rows.
fn prev_book(name: &str, k: Option<usize>) -> String {
    let mut rules = vec![
        "    rel px(A: Equity, @T, P: Price<USD>)".to_string(),
        "    px(A, T, P) :- universe(A, T), close(A, T, P).".to_string(),
        "    rel back(A: Equity, @T, T0: Timestamp, P0: Price<USD>)".to_string(),
        "    back(A, T, T0, P0) :- universe(A, T), prev_row(A, T, T0), px(A, T0, P0).".to_string(),
        "    rel up(A: Equity, @T)".to_string(),
    ];
    match k {
        Some(_) => {
            rules.push("    rel win(A: Equity, @T, M: Price<USD>)".into());
            rules.push("    win(A, T, M) :- px(A, T, P), M = mean(Q) over (T1 in rows[k], px(A, T1, Q)).".into());
            rules.push("    up(A, T) :- back(A, T, T0, P0), px(A, T, P), P > P0, win(A, T, M), P > M.".into());
        }
        None => rules.push("    up(A, T) :- back(A, T, T0, P0), px(A, T, P), P > P0.".into()),
    }
    rules.push("    observe back".into());
    let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
    review_book(
        name,
        &format!("    k : Count = {}\n    w : Scalar = 0.02", k.unwrap_or(1)),
        &rules,
        &[
            "    decide(T, hold(A, w)) :- up(A, T).",
            "    decide(T, hold(A, 0)) :- held(A, T, _), back(A, T, T0, P0), px(A, T, P), P <= P0.",
        ],
    )
}

/// The boundary of `Kernel::recomputable` (ERRATA E-181): closes received
/// 5 to 16 days after their bars. A trimmed run either halts in the words
/// the query layer reads or goes on, and one that goes on writes what the
/// whole run writes: it may not go on over a result it can no longer
/// derive. On a book without a calendar lookback, where the memo's horizon
/// is its week of slack alone (and, with a `rows` window, the window's
/// bars): the tuple's bar can then be the oldest the memo holds, and what
/// that bar reads at the name's previous row is already evicted. No
/// constant bounds that read, so `recomputable` lets the tuple through and
/// the bars derived again meet it: a read behind the horizon answered with
/// nothing while they are derived again halts the run (`Fold::settle_late`).
/// Both outcomes are met on each book, and a tuple late enough halts.
#[test]
fn a_trimmed_run_that_goes_on_over_a_tuple_received_late_writes_what_the_whole_run_writes_however_late_the_tuple() {
    let mut differs: Vec<String> = Vec::new();
    for (name, k) in [("prevbook", None), ("prevrows", Some(6))] {
        let src = prev_book(name, k);
        for days in 5..=16i64 {
            let (p, ds, _) = review_market(&src, name, 220, late_gaps);
            let (ds, late) = with_late_closes(ds, |e, i| ([3, 7, 11].contains(&e) && i > 60 && (i + e as usize).is_multiple_of(37)).then_some(days));
            assert!(late > 5, "{}: {} late closes", name, late);
            let run = |trim: bool| {
                let client = common::client(&p, &ds);
                let mut cfg = ExecConfig::from_program(&p);
                cfg.trim_stores = trim;
                run_writing(&p, &client, cfg).map(|r| {
                    let rows = common::run_rows(&client, &r.run_id);
                    (r, rows)
                })
            };
            let (whole, rows0) = run(false).unwrap_or_else(|e| panic!("{}, {} days late, whole: {}", name, days, e));
            assert!(
                whole.late.len() > 5 && whole.decisions.len() > 20,
                "{}: {} late, {} decisions",
                name,
                whole.late.len(),
                whole.decisions.len()
            );
            match run(true) {
                Err(e) => {
                    let why = e.to_string();
                    assert!(why.contains(abt_wire::LATE_BEHIND_WINDOW), "{}, {} days late: {}", name, days, why);
                    eprintln!("{}, closes {} days late: the trimmed run halts ({})", name, days, why.chars().take(90).collect::<String>());
                }
                Ok((trimmed, rows1)) => {
                    let unlike: Vec<String> = unlike(&rows0, &rows1);
                    eprintln!(
                        "{}, closes {} days late: the trimmed run goes on ({} late, {} rows dropped, {} reads behind the horizon, {} answered with nothing){}",
                        name,
                        days,
                        trimmed.late.len(),
                        trimmed.stats.trimmed_rows,
                        trimmed.stats.horizon_reads,
                        trimmed.stats.horizon_misses,
                        if unlike.is_empty() {
                            " and writes the whole run's rows".to_string()
                        } else {
                            format!(" and differs in {}", unlike.join(", "))
                        }
                    );
                    if !unlike.is_empty() {
                        differs.push(format!("{}, {} days late: {}", name, days, unlike.join(", ")));
                    }
                }
            }
        }
    }
    assert!(
        differs.is_empty(),
        "a trimmed run went on over a late tuple and differs from the whole run:\n  {}",
        differs.join("\n  ")
    );
}
