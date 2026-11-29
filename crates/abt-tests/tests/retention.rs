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
//!
//! And before a run's window opens (ERRATA E-183): a run with a `start`
//! that keeps only its window keeps of each relation what the window can
//! reach, and is the run that kept the whole stream; a read behind what it
//! kept halts it, and the run that keeps its history, which leaves no tuple
//! out, is made in its place.

#![allow(clippy::result_large_err)]

use abt_kernel::compiler::{compile, CompileOptions};
use abt_kernel::kernel::{Dataset, ExecConfig, Kernel, Replay, RunError, RunResult, SimExecutor};
use abt_kernel::lower::{Lowered, Numerics};
use abt_kernel::verify::tv;
use abt_kernel::Program;
use abt_query::kernel::{History, RunRequest};
use abt_tests as common;
use abt_tests::{golden_inputs, golden_programs, run_kernel, run_writing};

const DAY: i64 = 86_400_000_000_000;

/// A run over a data service holding `ds`, read as `opts` says, with the
/// kernel it ends with.
fn replayed<'p>(p: &'p Program, ds: &Dataset, cfg: ExecConfig, opts: &Replay) -> Result<(RunResult, Kernel<'p>), RunError> {
    replayed_under(p, None, ds, cfg, opts)
}

/// `replayed` under a plan, as `abt run` and the kernel service make a run.
fn replayed_under<'p>(p: &'p Program, lowered: Option<&'p Lowered>, ds: &Dataset, cfg: ExecConfig, opts: &Replay) -> Result<(RunResult, Kernel<'p>), RunError> {
    let client = abt_tests::client(p, ds);
    let mut exec = SimExecutor::new(cfg.clone());
    abt_kernel::kernel::replay(p, lowered, &client, cfg, &mut exec, opts, &mut |_| {})
}

/// The whole stream kept, whatever the window.
fn whole_stream() -> Replay {
    Replay {
        whole_stream: true,
        ..Default::default()
    }
}

/// Everything a run's stored rows are made from, less its counters.
fn rows_of(r: &RunResult) -> serde_json::Value {
    let mut v = serde_json::to_value(r).expect("a run serialises");
    v.as_object_mut().expect("a run is a record").remove("stats");
    v
}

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

/// A run that opens late and keeps only its window keeps, of every
/// relation, only the tuples its window can reach, and is the run that kept
/// the whole stream: the same bars, decisions, fills, book, events, coverage
/// and late tuples, row for row against the run that trims the whole stream
/// it was given, and digest for digest against the run that keeps every row
/// of the whole stream, holding fewer rows wherever it left a tuple out, on
/// every corpus program and both books, for a start before
/// the lookbacks are filled, one in the middle and one long after, under the
/// set evaluator on one thread and the program as written, and under the
/// block evaluator on four and the optimised plan, whose bound is read from
/// the plan's own rules. The run that keeps its history leaves no tuple out
/// (`--history all`, the run made again when the window run halts): it
/// holds every row the whole stream holds, and is that run to the row.
#[test]
fn a_run_that_opens_late_keeps_what_its_window_reaches_and_equals_the_whole_run() {
    let (mut programs, mut bounded) = (0, Vec::new());
    for path in golden_programs() {
        let (p, ds) = golden_inputs(&path).unwrap();
        let Ok((all, _)) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()) else {
            continue;
        };
        let compiled = compile(
            &p,
            &CompileOptions {
                numerics: Numerics::from_running_sums(ExecConfig::from_program(&p).running_sums),
                ..CompileOptions::default()
            },
        );
        let n = all.bars.len();
        let mut left_out = 0;
        for start in [all.bars[n / 8], all.bars[n / 2], all.bars[7 * n / 8]] {
            let held = |threads: usize, block: bool, trim: bool| {
                let mut cfg = ExecConfig::from_program(&p);
                cfg.start = Some(start);
                cfg.threads = threads;
                cfg.parallel_min_rows = 1;
                cfg.block_eval = block;
                cfg.block_identity = block;
                cfg.trim_stores = trim;
                cfg
            };
            let plan = |block: bool| block.then_some(&compiled.lowered);
            let read = |r: Result<(RunResult, Kernel<'_>), RunError>| r.map(|(r, k)| (tv::digest(&r), rows_of(&r), k.store_rows(), k.stats().unreached_rows));
            // The run that keeps every row, given the whole stream, under
            // each evaluator: made first, and what the trimmed run under
            // that evaluator is held to as well.
            type Read = Result<(Vec<String>, serde_json::Value, usize, usize), RunError>;
            let mut untrimmed: Vec<(bool, Read)> = Vec::new();
            for (threads, block, trim) in [(1, false, false), (4, true, false), (1, false, true), (4, true, true)] {
                // The same run given the whole stream, held the same way.
                let whole = read(replayed_under(&p, plan(block), &ds, held(threads, block, trim), &whole_stream()));
                let kept = read(replayed_under(&p, plan(block), &ds, held(threads, block, trim), &Replay::default()));
                let how = format!(
                    "{} from bar {} of {} ({} thread(s), block {}, trimmed {})",
                    p.strategy,
                    all.bars.iter().position(|b| *b == start).unwrap_or(0),
                    n,
                    threads,
                    block,
                    trim
                );
                match (&whole, &kept) {
                    (Ok((d0, r0, rows0, none)), Ok((d1, r1, rows1, unreached))) => {
                        if d0 != d1 {
                            let (at, a, b) = tv::first_difference(d0, d1).unwrap_or((0, String::new(), String::new()));
                            panic!("{}: the run that keeps its reach differs at line {}:\n  whole: {}\n  reach: {}", how, at, a, b);
                        }
                        // It is that run to the row.
                        assert_eq!(r0, r1, "{}", how);
                        assert_eq!(*none, 0, "{}: the whole stream leaves nothing out", how);
                        if trim {
                            assert!(rows1 <= rows0, "{}: {} rows held, the whole stream {}", how, rows1, rows0);
                            left_out = left_out.max(*unreached);
                        } else {
                            // The run that keeps its history leaves nothing out.
                            assert_eq!((*unreached, rows1), (0, rows0), "{}", how);
                        }
                    }
                    (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{}: the runs halt differently", how),
                    _ => panic!("{}: one run halts and the other does not: {:?} against {:?}", how, whole.as_ref().err(), kept.as_ref().err()),
                }
                if trim {
                    // And it is the run that keeps every row (E-180, E-183):
                    // the same digest, holding fewer rows wherever it left a
                    // tuple out.
                    let every = &untrimmed.iter().find(|(b, _)| *b == block).expect("the evaluator's untrimmed run is made first").1;
                    match (every, &kept) {
                        (Ok((d0, _, rows0, _)), Ok((d1, _, rows1, unreached))) => {
                            if d0 != d1 {
                                let (at, a, b) = tv::first_difference(d0, d1).unwrap_or((0, String::new(), String::new()));
                                panic!(
                                    "{}: the trimmed run differs from the run that keeps every row at line {}:\n  every row: {}\n  trimmed:   {}",
                                    how, at, a, b
                                );
                            }
                            assert!(rows1 <= rows0, "{}: {} rows held, the run that keeps every row {}", how, rows1, rows0);
                            if *unreached > 0 {
                                assert!(rows1 < rows0, "{}: {} tuples left out but {} held of {}", how, unreached, rows1, rows0);
                            }
                        }
                        (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{}: the trimmed run and the run that keeps every row halt differently", how),
                        (a, b) => panic!(
                            "{}: of the run that keeps every row and the trimmed run, one halts and the other does not: {:?} against {:?}",
                            how,
                            a.as_ref().err(),
                            b.as_ref().err()
                        ),
                    }
                } else {
                    untrimmed.push((block, whole));
                }
            }
        }
        programs += 1;
        if left_out > 0 {
            bounded.push(p.strategy.clone());
        }
    }
    assert!(programs >= 24, "{} programs ran", programs);
    assert!(bounded.len() >= 8, "only {:?} left a tuple out: the test exercised little", bounded);
}

/// What a relation's reach is read from (ERRATA E-183). A moving average
/// over a calendar window reaches its duration back, and no further: the
/// bars before are left out. A relation read through a `rows` window, as of
/// a bar without a bucket, or by a temporal recursion has no bound, and
/// the corporate actions the executor reads from the start have none.
#[test]
fn a_window_bounds_a_dated_lookback_and_keeps_whole_what_has_none() {
    let syms = ["AAA", "XYZ", "BBB", "SPY", "DDD"];
    // `sma_crossover`: the slow mean looks 50 days back, and the decision a bar before.
    let p = abt_tests::corpus_program("sma_crossover");
    let ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2022, 1, 3), 400, 11);
    let (all, _) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()).unwrap();
    let start = all.bars[300];
    let mut cfg = ExecConfig::from_program(&p);
    cfg.start = Some(start);
    // The run that keeps its history bounds nothing.
    let (_, k) = replayed(&p, &ds, cfg.clone(), &Replay::default()).unwrap();
    assert_eq!((k.window_floors_named(), k.stats().unreached_rows), (Vec::new(), 0));
    cfg.trim_stores = true;
    let (_, k) = replayed(&p, &ds, cfg, &Replay::default()).unwrap();
    let floors = k.window_floors_named();
    let floor = |name: &str| floors.iter().find(|(n, _)| n == name).map(|(_, f)| *f);
    let close = floor("close").expect("`close` is bounded");
    assert!(
        close <= start - 50 * DAY && close >= start - 60 * DAY,
        "`close` is kept from {} days before the window",
        (start - close) / DAY
    );
    for action in ["split", "dividend", "delisted"] {
        assert_eq!(floor(action), None, "`{}` is kept whole", action);
    }
    assert!(k.stats().unreached_rows > 0);
    // MW14 reads its prices through `rows` windows, as of the bar and by
    // the recursion of its total-return index: all whole.
    let (p, ds) = golden_inputs(&abt_tests::corpus_dir().join("company/mw14.dsl")).unwrap();
    let (all, _) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()).unwrap();
    let mut cfg = ExecConfig::from_program(&p);
    cfg.start = Some(all.bars[all.bars.len() / 2]);
    cfg.trim_stores = true;
    let (_, k) = replayed(&p, &ds, cfg, &Replay::default()).unwrap();
    let floors = k.window_floors_named();
    for whole in ["close", "sp1500", "dividend", "split"] {
        assert!(floors.iter().all(|(n, _)| n != whole), "`{}` is kept whole: {:?}", whole, floors);
    }
}

/// A read behind what the window kept halts the run, naming the relation
/// and the bar (ERRATA E-183), in the words the query layer reads, saying
/// how to make it whole: with every reach taken forty days short, the slow
/// mean's first read lands on bars the run did not keep, and the run does
/// not answer as if they had never been. The run that keeps its history
/// leaves no tuple out, whatever the reach: it completes, and is the run
/// that was given the whole stream.
#[test]
fn a_read_behind_what_the_window_kept_halts_the_run() {
    let p = abt_tests::corpus_program("sma_crossover");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB", "SPY", "DDD"], (2022, 1, 3), 400, 11);
    let (all, _) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()).unwrap();
    for threads in [1, 4] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.start = Some(all.bars[300]);
        cfg.threads = threads;
        cfg.parallel_min_rows = 1;
        let short = Replay {
            shorten_reach: Some(40 * DAY),
            ..Default::default()
        };
        let (whole, _) = replayed(&p, &ds, cfg.clone(), &whole_stream()).unwrap();
        let (all_of_it, k) = replayed(&p, &ds, cfg.clone(), &short).unwrap_or_else(|e| panic!("the run that keeps its history halts: {}", e));
        assert_eq!(tv::digest(&whole), tv::digest(&all_of_it));
        assert_eq!((whole.run_id.as_str(), k.stats().unreached_rows), (all_of_it.run_id.as_str(), 0));
        cfg.trim_stores = true;
        let halt = replayed(&p, &ds, cfg, &short).err().expect("the run halts").to_string();
        assert!(
            halt.contains("was read at") && halt.contains(abt_wire::BEHIND_WINDOW) && halt.contains("--history all") && halt.contains("E-183"),
            "{}",
            halt
        );
        assert!(!halt.contains(abt_wire::LATE_BEHIND_WINDOW), "no tuple was late: {}", halt);
        assert!(halt.contains("`close`") || halt.contains("`volume`") || halt.contains("`listed`"), "{}", halt);
    }
}

/// A read over a range of keys is noted too (ERRATA E-183): a bucket's
/// bars read as of its label, and the executor's reading of the bucket's
/// prices and volumes, meet only the keys that were kept, and would answer
/// short without a word. A program that reads its half-hour bars in no
/// other way runs under its window's bound, and with every reach taken ten
/// minutes short it halts at its first bar.
#[test]
fn a_bucket_read_behind_what_the_window_kept_halts_the_run() {
    let src = abt_tests::StrategyParts {
        name: "half_hour_closes".into(),
        needs: "need bars @1m   need listing".into(),
        calendars: Some("m30 = minutes(30)".into()),
        clock: "decide on m30".into(),
        universe: "universe(A, T) :- close@m30(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 1 shares".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T).".into(),
        report: "calendar m30   periods 3276 per year".into(),
        ..Default::default()
    }
    .render();
    let p = abt_tests::program(&src, "half_hour_closes");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB"], (2022, 1, 3), 10, 11);
    let (all, _) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()).unwrap();
    let mut cfg = ExecConfig::from_program(&p);
    cfg.start = Some(all.bars[all.bars.len() / 2]);
    let (whole, _) = replayed(&p, &ds, cfg.clone(), &whole_stream()).unwrap();
    cfg.trim_stores = true;
    let (kept, k) = replayed(&p, &ds, cfg.clone(), &Replay::default()).unwrap();
    assert_eq!(tv::digest(&whole), tv::digest(&kept));
    assert!(k.window_floors_named().iter().any(|(n, _)| n == "close"), "`close` is bounded: {:?}", k.window_floors_named());
    assert!(k.stats().unreached_rows > 0);
    let short = Replay {
        shorten_reach: Some(10 * 60_000_000_000),
        ..Default::default()
    };
    let halt = replayed(&p, &ds, cfg, &short).err().expect("the run halts").to_string();
    assert!(
        halt.contains("was read at") && halt.contains(abt_wire::BEHIND_WINDOW) && halt.contains("--history all") && halt.contains("E-183"),
        "{}",
        halt
    );
    assert!(halt.contains("`close`") || halt.contains("`volume`"), "{}", halt);
}

/// A trimmed run of `p` is the run that keeps every row, from the first
/// bar and from a late start, on one thread and on four; it drops rows, and
/// every chain of its reads has an earliest bar.
fn trimmed_is_whole_from_the_first_bar_and_from_a_late_start(p: &Program, ds: &Dataset, late: usize) {
    let (all, _) = replayed(p, ds, ExecConfig::from_program(p), &Replay::default()).unwrap();
    assert!(all.fills.len() >= 6, "{}: {} fills", p.strategy, all.fills.len());
    for start in [None, Some(all.bars[late])] {
        let mut cfg = ExecConfig::from_program(p);
        cfg.start = start;
        let (whole, k0) = replayed(p, ds, cfg.clone(), &whole_stream()).unwrap();
        assert!(whole.fills.len() >= 2, "{} from {:?}: {} fills", p.strategy, start, whole.fills.len());
        for threads in [1, 4] {
            let mut cfg = cfg.clone();
            cfg.trim_stores = true;
            cfg.threads = threads;
            cfg.parallel_min_rows = 1;
            let (r, k) = replayed(p, ds, cfg, &Replay::default()).unwrap();
            let (d0, d1) = (tv::digest(&whole), tv::digest(&r));
            if d0 != d1 {
                let (at, a, b) = tv::first_difference(&d0, &d1).unwrap_or((0, String::new(), String::new()));
                panic!(
                    "{} from {:?} ({} thread(s)): the trimmed run differs at line {}:\n  whole:   {}\n  trimmed: {}",
                    p.strategy, start, threads, at, a, b
                );
            }
            assert!(
                k.stats().trimmed_rows > 0 && k.store_rows() < k0.store_rows(),
                "{}: nothing trimmed: {} rows held of {}",
                p.strategy,
                k.store_rows(),
                k0.store_rows()
            );
            assert_eq!(k.unbounded_reads(*r.bars.last().unwrap()), Vec::new());
        }
    }
}

/// The retention horizon keeps what a chain of reads reaches, not the
/// longest single lookback (ERRATA E-183, the exposure E-180 leaves open).
/// The mean of fifty days, and the close of fifty days before, are read
/// only as they stood a hundred and fifty days earlier: nothing asks for
/// them bar by bar, so each is derived at the earlier bar when the later
/// one asks, and reads its own lookback from there, two hundred days back
/// where the longest lookback is a hundred and fifty. A trimmed run is the
/// run that keeps every row, from the first bar and from a late start, on
/// one thread and on four.
#[test]
fn a_trimmed_run_keeps_what_a_lag_over_a_window_reaches() {
    let src = abt_tests::StrategyParts {
        name: "mean_as_it_was".into(),
        needs: "need bars @1d   need actions   need listing".into(),
        uses: "calendar, stat, book".into(),
        params: "    look : Duration = 50d\n    back : Duration = 150d\n    least : Count = 25\n    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel was(A: Equity, @T, M: Price<USD>)\n    was(A, T, M) :- lag(T, back, T1), mean_window[look, least, close](A, T1, M).\n    rel ago(A: Equity, @T, P: Price<USD>)\n    ago(A, T, P) :- lag(T, look, T1), close(A, T1, P).\n    rel far(A: Equity, @T, P: Price<USD>)\n    far(A, T, P) :- lag(T, back, T1), ago(A, T1, P).".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), was(A, T, M), far(A, T, P), close(A, T, C), C > M, C > P, flat(A, T).\n    decide(T, trade(A, Q)) :- was(A, T, M), close(A, T, C), C < M, held(A, T, Q0), Q = -Q0.".into(),
        ..Default::default()
    }
    .render();
    let p = abt_tests::program(&src, "mean_as_it_was");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB", "SPY", "DDD"], (2020, 1, 2), 700, 11);
    trimmed_is_whole_from_the_first_bar_and_from_a_late_start(&p, &ds, 450);
}

/// The same chain inside one rule (ERRATA E-183): a window of sixty days
/// whose rows each read the close of ninety days before, asked for at month
/// starts only, so that most of the window's bars are solved for the first
/// time long after they closed. The read lands a hundred and fifty days
/// back, where the longest lookback is ninety.
#[test]
fn a_trimmed_run_keeps_what_a_window_of_lagged_rows_reaches() {
    let src = abt_tests::StrategyParts {
        name: "mean_of_lagged_rows".into(),
        needs: "need bars @1d   need actions   need listing".into(),
        uses: "calendar, stat, book".into(),
        params: "    span : Duration = 60d\n    back : Duration = 90d\n    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel lagged(A: Equity, @T, M: Price<USD>)\n    lagged(A, T, M) :- universe(A, T), month_start(T), M = mean(P0) over (T1 in window[span] min 1, universe(A, T1), lag(T1, back, T0), close(A, T0, P0)).".into(),
        decides: "    decide(T, trade(A, qty)) :- lagged(A, T, M), close(A, T, C), C > M, flat(A, T).\n    decide(T, trade(A, Q)) :- lagged(A, T, M), close(A, T, C), C <= M, held(A, T, Q0), Q = -Q0.".into(),
        ..Default::default()
    }
    .render();
    let p = abt_tests::program(&src, "mean_of_lagged_rows");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB", "SPY", "DDD"], (2020, 1, 2), 700, 11);
    trimmed_is_whole_from_the_first_bar_and_from_a_late_start(&p, &ds, 450);
}

/// Until its first trim a trimmed run derives what the whole run derives
/// (ERRATA E-183, `Kernel::behind_horizon`). The memo is evicted from the
/// first barrier on, before the window opens too, and the stores are
/// trimmed only once the executor holds the bars its own windows wait for:
/// until then every row is held, and a key behind the eviction's cutoff is
/// derived from them, not answered from what the eviction kept. A mean over
/// twenty rows of a universe that holds on about one bar in four walks back
/// some eighty bars when the window opens, past the twenty-three the
/// eviction keeps for a `rows` window; the run that opens late, trimmed, is
/// the run that keeps every row, and so is the run from the first bar.
#[test]
fn until_its_first_trim_a_trimmed_run_derives_what_the_whole_run_derives() {
    let src = abt_tests::StrategyParts {
        name: "mean_of_its_up_days".into(),
        uses: "calendar, stat, book".into(),
        universe: "universe(A, T) :- listed(A, T), close(A, T, C), open(A, T, O), C > O * 1.002.".into(),
        params: "    n : Count = 20\n    qty : Quantity<Shares> = 10 shares".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), mean_rows[n, close](A, T, M), close(A, T, C), C > M, flat(A, T).\n    decide(T, trade(A, Q)) :- universe(A, T), mean_rows[n, close](A, T, M), close(A, T, C), C < M, held(A, T, Q0), Q = -Q0.".into(),
        ..Default::default()
    }
    .render();
    let p = abt_tests::program(&src, "mean_of_its_up_days");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB", "SPY", "DDD"], (2020, 1, 2), 700, 11);
    let (all, _) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()).unwrap();
    assert!(all.fills.len() >= 6, "{} fills", all.fills.len());
    for start in [None, Some(all.bars[450])] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.start = start;
        let (whole, k0) = replayed(&p, &ds, cfg.clone(), &whole_stream()).unwrap();
        assert!(whole.fills.len() >= 2, "from {:?}: {} fills", start, whole.fills.len());
        // The late window's first bars decide, on means that reach behind
        // the eviction's cutoff: what they read is what is compared.
        if let Some(first) = start {
            assert!(whole.decisions.iter().any(|d| d.t < first + 30 * DAY), "no decision in the window's first thirty days");
        }
        cfg.trim_stores = true;
        let (r, k) = replayed(&p, &ds, cfg, &Replay::default()).unwrap();
        let (d0, d1) = (tv::digest(&whole), tv::digest(&r));
        if d0 != d1 {
            let (at, a, b) = tv::first_difference(&d0, &d1).unwrap_or((0, String::new(), String::new()));
            panic!("from {:?}: the trimmed run differs at line {}:\n  whole:   {}\n  trimmed: {}", start, at, a, b);
        }
        assert!(
            k.stats().trimmed_rows > 0 && k.store_rows() < k0.store_rows(),
            "nothing trimmed: {} rows held of {}",
            k.store_rows(),
            k0.store_rows()
        );
    }
}

/// Before its window opens a run that keeps only its window holds its
/// reach, not its history (the memory a late-opening run needs, ERRATA
/// E-183): the rows held when the
/// window opens, read from a run that ends at its first bar, are about as
/// many over 1200 days of history as over 400, while the whole stream's
/// grow with it.
#[test]
fn before_its_window_opens_a_run_holds_its_reach_not_its_history() {
    let p = abt_tests::corpus_program("sma_crossover");
    let mut held = Vec::new();
    for days in [400, 1200] {
        let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB", "SPY", "DDD"], (2018, 1, 2), days, 11);
        let (all, _) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()).unwrap();
        let first = all.bars[all.bars.len() - 20];
        let mut cfg = ExecConfig::from_program(&p);
        cfg.start = Some(first);
        cfg.end = Some(first);
        let (_, k0) = replayed(&p, &ds, cfg.clone(), &whole_stream()).unwrap();
        cfg.trim_stores = true;
        let (r, k) = replayed(&p, &ds, cfg, &Replay::default()).unwrap();
        assert_eq!(r.bars, vec![first]);
        held.push((k.store_rows(), k0.store_rows()));
    }
    let ((reach_short, whole_short), (reach_long, whole_long)) = (held[0], held[1]);
    assert!(whole_long > 2 * whole_short, "the whole stream holds {} rows of 1200 days and {} of 400", whole_long, whole_short);
    assert!(reach_long * 4 < whole_long, "{} rows held of {}", reach_long, whole_long);
    // What grows with the history is what has no bound: the actions.
    assert!(
        (reach_long - reach_short) * 20 < whole_long - whole_short,
        "the reach holds {} rows over the long history and {} over the short",
        reach_long,
        reach_short
    );
}

/// A bucket's horizon is its calendar's, not a year (ERRATA E-183): a
/// program on half-hour bars of minute data keeps the memo for its longest
/// half-hour bucket and a week, so a trimmed run of thirty days drops rows
/// behind it, and is the whole run.
#[test]
fn a_minutes_buckets_horizon_is_its_calendars() {
    let src = abt_tests::StrategyParts {
        name: "half_hours".into(),
        needs: "need bars @1m   need listing".into(),
        calendars: Some("m30 = minutes(30)".into()),
        clock: "decide on m30".into(),
        universe: "universe(A, T) :- close@m30(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 1 shares".into(),
        rules: "    rel bar30(A: Equity, @T: m30, O: Price<USD>, C: Price<USD>)\n    bar30(A, T, O, C) :- open@m30(A, T, O), close@m30(A, T, C).".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), bar30(A, T, O, C), C > O, flat(A, T).\n    decide(T, trade(A, Q)) :- bar30(A, T, O, C), C < O, held(A, T, Q0), Q = -Q0.".into(),
        report: "calendar m30   periods 3276 per year".into(),
        ..Default::default()
    }
    .render();
    let p = abt_tests::program(&src, "half_hours");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB"], (2022, 1, 3), 30, 11);
    let (whole, k0) = run_kernel(&p, &ds, ExecConfig::from_program(&p)).unwrap();
    let horizon = k0.memo_horizon().expect("a bucket's lookback is bounded");
    assert!(horizon > 7 * DAY && horizon < 14 * DAY, "the memo is kept {} days", horizon / DAY);
    assert!(whole.fills.len() > 20, "{} fills", whole.fills.len());
    for threads in [1, 4] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.trim_stores = true;
        cfg.threads = threads;
        cfg.parallel_min_rows = 1;
        let (r, k) = run_kernel(&p, &ds, cfg).unwrap();
        let (d0, d1) = (tv::digest(&whole), tv::digest(&r));
        if d0 != d1 {
            let (at, a, b) = tv::first_difference(&d0, &d1).unwrap_or((0, String::new(), String::new()));
            panic!("half_hours ({} thread(s)): the trimmed run differs at line {}:\n  whole:   {}\n  trimmed: {}", threads, at, a, b);
        }
        assert!(
            k.stats().trimmed_rows > 0 && k.store_rows() < k0.store_rows(),
            "nothing trimmed: {} rows held of {}",
            k.store_rows(),
            k0.store_rows()
        );
    }
}

/// R8L's horizon is its sessions' and its minutes' calendars', not a year
/// (ERRATA E-183): over 75 days its memo is kept under thirty, and its
/// trimmed run, which drops rows, is the whole run, alone and on four
/// workers, under the set and the block evaluators (over 420 days, and the
/// run a plan makes: the E-180 test below).
#[test]
fn r8ls_horizon_is_its_calendars_and_not_a_year() {
    let src = abt_tests::corpus_source("company", "r8l");
    let (mut p, _) = abt_tests::golden_inputs_of(&src, "r8l").unwrap();
    for (name, v) in [("atr_rows", 3), ("med_rows", 6), ("med_min", 3)] {
        for params in p.params.values_mut() {
            if let Some(x) = params.get_mut(name) {
                x.value = abt_kernel::Lit::Int(v);
            }
        }
    }
    // The roots of its instruments table, as the golden market has them.
    let roots = [
        "ES", "NQ", "KC", "6J", "ZB", "ZF", "ZN", "RTY", "ZT", "CL", "GC", "HE", "HO", "LE", "NG", "PL", "RB", "SI", "ZC", "ZL", "ZM", "ZS", "ZW", "GF", "SB", "ETH",
    ];
    let ds = abt_kernel::data::synthetic_for_program(&p, &roots, (2022, 1, 3), 75, 11);
    // The seeded market ruins the book on April 1: the runs end before it.
    let window = |mut cfg: ExecConfig| {
        cfg.end = Some(abt_tests::day("2022-03-25"));
        cfg
    };
    let (whole, k0) = run_kernel(&p, &ds, window(ExecConfig::from_program(&p))).unwrap();
    let (d0, rows0) = (tv::digest(&whole), k0.store_rows());
    assert!(k0.memo_horizon().is_some_and(|h| h < 30 * DAY), "the memo is kept {:?} days", k0.memo_horizon().map(|h| h / DAY));
    assert!(whole.fills.len() > 20, "{} fills", whole.fills.len());
    for (threads, block) in [(1, false), (4, false), (1, true), (4, true)] {
        let mut cfg = window(ExecConfig::from_program(&p));
        cfg.trim_stores = true;
        cfg.threads = threads;
        cfg.block_eval = block;
        let (r, k) = run_kernel(&p, &ds, cfg).unwrap();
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
            dropped > 0 && k.store_rows() < rows0,
            "nothing trimmed: {} dropped, {} of {} rows held; no earliest bar for {:?}",
            dropped,
            k.store_rows(),
            rows0,
            k.unbounded_reads(*r.bars.last().unwrap())
        );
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
/// horizon keeps what the chains of lookbacks reach (`Kernel::chain_floor`,
/// ERRATA E-180, E-183; the longest single lookback dropped the rows `gain`
/// reads, and the window run decided nothing, saying nothing). The window run writes the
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
/// Nested lookbacks add up in the horizon (`Kernel::chain_floor`, E-180,
/// E-183).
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

/// `ds` without the tuples of any relation dated from `from` to `to`: the
/// market was closed, and its calendars have no label there.
fn closed(mut ds: Dataset, from: i64, to: i64) -> Dataset {
    for (rel, tuples) in ds.facts.iter_mut() {
        let open: Vec<bool> = tuples.iter().map(|tu| !tu.iter().any(|v| v.as_time().is_some_and(|t| (from..=to).contains(&t)))).collect();
        if let Some(at) = ds.available_at.get_mut(rel) {
            let mut keep = open.iter();
            at.retain(|_| *keep.next().unwrap());
        }
        let mut keep = open.iter();
        tuples.retain(|_| *keep.next().unwrap());
    }
    ds
}

/// A chain of lookbacks whose steps cross a closure longer than a week
/// (ERRATA E-183): the market is closed for thirty of its days. `past`
/// reads `gain` at a lagged bar, and `gain`, first asked for there, steps
/// back again: by `prev` from the first bar after the closure to the last
/// before it, or by a `lag` that lands in the closure and takes that same
/// bar. The horizon follows the chain on the calendar's own labels
/// (`Kernel::held_reach`) and holds the rows and the results each step
/// lands on. A week a step, which holds over weekends and holidays
/// (`chain_reach`, E-180, as it was), held neither: the window run halted
/// at the first bar whose lag landed in the closure, where `gain` was read
/// at the last bar before it, six weeks back and behind the horizon.
#[test]
fn a_plan_run_that_keeps_only_its_window_writes_what_the_whole_run_writes_when_a_chain_steps_back_over_a_closure_longer_than_a_week() {
    for (name, step) in [("closedprev", "prev(T, T0)"), ("closedlag", "lag(T, near, T0)")] {
        let gain = format!("    gain(A, T, G) :- universe(A, T), close(A, T, P1), {}, close(A, T0, P0), G = P1 / P0 - 1.", step);
        let src = review_book(
            name,
            "    skip : Duration = 40d\n    near : Duration = 3d\n    w : Scalar = 0.02",
            &[
                "    rel gain(A: Equity, @T, G: Scalar)",
                &gain,
                "    rel past(A: Equity, @T, G: Scalar)",
                "    past(A, T, G) :- universe(A, T), lag(T, skip, T1), gain(A, T1, G).",
                "    observe past",
            ],
            &[
                "    decide(T, hold(A, w)) :- past(A, T, G), G > 0.",
                "    decide(T, hold(A, 0)) :- held(A, T, _), past(A, T, G), G <= 0.",
            ],
        );
        let (p, ds, bars) = review_market(&src, name, 300, |_, _| false);
        assert!(bars[180] - bars[149] > 40 * DAY, "the closure is {} days", (bars[180] - bars[149]) / DAY);
        let ds = closed(ds, bars[150], bars[180] - 1);
        let pg = common::plan_program(&src, name);
        window_against_whole(&p, &ds, &pg, None, 50);
    }
}

/// The plan's kernel services over the market, as `plan_services_over`
/// makes them, whose window runs take their reach `short` nanoseconds
/// short (`KernelService::with_short_reach`).
fn short_services(prog: &Program, ds: &Dataset, short: i64) -> (abt_query::data::Data, Vec<abt_query::kernel::Kernel>, abt_kernel::kernel::DataClient) {
    let svc = abt::serve_dataset(ds, prog).unwrap();
    let data = abt_query::data::Data::connect(abt::connect_data(&svc).unwrap()).unwrap();
    let store = abt_kernel::kernel::DataClient::connect(abt::connect_data(&svc).unwrap()).unwrap();
    let s = svc.clone();
    let k = abt_kernel::kernel::service::KernelService::with_short_reach(
        std::sync::Arc::new(move || abt::connect_data(&s).map_err(RunError::Config).and_then(abt_kernel::kernel::DataClient::connect)),
        short,
    );
    let kernels = vec![abt_query::kernel::Kernel::connect(abt::connect_kernel(&k).unwrap()).unwrap()];
    (data, kernels, store)
}

/// A plan's run that reads a tuple before its window opens that it left out
/// (ERRATA E-183; here its reach is taken thirty days short) halts in the
/// words the query layer reads, and the plan executor makes it again with
/// its whole history under the same id, into the same store: that run
/// leaves no tuple out, completes, and the store holds what the plan
/// executed with `--history all` over a store of its own holds, with a
/// warning that says what happened; under `--history window` the run stays
/// halted, with the reason. On a book whose first read behind is refused
/// where it is made (a lagged row), and on one whose read is a range, noted
/// and halted on at the bar's end (a calendar window, which meets the rows
/// that were kept and would give a mean of fewer): the bar that halted
/// decided on that mean, and the halted run wrote none of that bar's rows
/// (`RunResult::cut_back`), or the whole run's would be refused beside
/// them.
#[test]
fn a_plan_makes_a_run_that_halts_on_a_tuple_its_window_left_out_again_with_its_whole_history() {
    use abt_query::plan::exec::{execute, Endpoints, Options};
    let lagged = "    ref(A, T, R) :- universe(A, T), lag(T, back, T0), close(A, T0, R).";
    // A mean the data layer does not answer for the kernel (two relations
    // in its conjunction): the kernel reads the window's rows itself.
    let mean = "    ref(A, T, R) :- universe(A, T), R = mean(P) over (T1 in window[back] min 1, close(A, T1, P), open(A, T1, O), P > O).";
    for (name, rule) in [("shortlag", lagged), ("shortmean", mean)] {
        let src = review_book(
            name,
            "    back : Duration = 40d\n    w : Scalar = 0.02",
            &["    rel ref(A: Equity, @T, R: Price<USD>)", rule, "    observe ref"],
            &[
                "    decide(T, hold(A, w)) :- ref(A, T, R), close(A, T, P), P > R.",
                "    decide(T, hold(A, 0)) :- held(A, T, _), ref(A, T, R), close(A, T, P), P <= R.",
            ],
        );
        let (p, ds, bars) = review_market(&src, name, 300, |_, _| false);
        let pg = common::plan_program(&src, name);
        let at = |t: i64| abt_kernel::kernel::time::format_timestamp(t);
        let text = format!("study {0} {{ program {0}\n window {1} .. {2}\n steps {{ run main }} }}", name, at(bars[150]), at(bars[280]));
        let study = abt_query::plan::plan(&abt_query::plan::parse(&text).unwrap(), name).unwrap();
        let executed = |short: Option<i64>, history: Option<History>| {
            let (data, kernels, store) = match short {
                Some(short) => short_services(&p, &ds, short),
                None => common::plan_services_over(&p, &ds, 1),
            };
            let opts = Options { history, ..Options::default() };
            let ex = execute(&study, &pg, &Endpoints { data: &data, kernels: &kernels }, &opts).unwrap_or_else(|e| panic!("{} ({:?}, {:?}): {}", name, short, history, e));
            let rows = common::run_rows(&store, &ex.outcomes[0].run_id);
            (ex, rows)
        };
        let again = |o: &abt_query::plan::exec::Outcome| -> Vec<String> { o.warnings.iter().map(|w| w.message.clone()).filter(|m| m.contains("made again with its whole history")).collect() };

        // The plan as it is executed with `--history all`, over a store of its own.
        let (all, rows0) = executed(None, Some(History::All));
        let a = &all.outcomes[0];
        assert_eq!(a.status, "completed", "{}", name);
        assert!(a.curve.len() > 100 && a.trading.fills > 50, "{}: {} bars of the curve, {} fills", name, a.curve.len(), a.trading.fills);

        // Its window run, whose reach holds: no halt, the same rows.
        let (kept, rows1) = executed(None, None);
        let k = &kept.outcomes[0];
        assert_eq!((k.status.as_str(), &k.run_id, again(k)), ("completed", &a.run_id, Vec::new()), "{}", name);
        common::assert_same_run_rows(&format!("{}, its window run", name), &rows0, &rows1);

        // Its reach thirty days short: halted, and made again whole.
        let (made, rows2) = executed(Some(30 * DAY), None);
        let o = &made.outcomes[0];
        assert_eq!((o.status.as_str(), &o.run_id), ("completed", &a.run_id), "{}: {:?}", name, o.warnings);
        let said = again(o);
        assert!(
            said.len() == 1 && said[0].contains(abt_wire::BEHIND_WINDOW) && said[0].contains("E-183") && !said[0].contains(abt_wire::LATE_BEHIND_WINDOW),
            "{}: {:?}",
            name,
            o.warnings
        );
        common::assert_same_run_rows(&format!("{}, made whole after its window run halted on a tuple it left out", name), &rows0, &rows2);

        // Asked for the window, the run stays halted.
        let (window, _) = executed(Some(30 * DAY), Some(History::Window));
        let w = &window.outcomes[0];
        assert!(
            w.status.starts_with("halted(") && w.status.contains(abt_wire::BEHIND_WINDOW) && w.status.contains("--history all") && w.status.contains("`close`"),
            "{}: {}",
            name,
            w.status
        );
    }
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

/// A lookback first derived at a key a rule took from a tuple (ERRATA
/// E-180, E-183): `back` reads at each name's previous row a mean of forty
/// days that nothing asks for at its own bar. The horizon holds what the
/// chains of reads reach from the bar decided, and a previous row is a bar
/// back. S007 alone has a bar on one day and none for the twenty after, so
/// the mean at that day is first derived four weeks behind, when S007 is
/// back, and would read forty days before it from stores trimmed since.
/// The run that keeps only its window follows the reads of that one
/// derivation from its bar (`Kernel::reads_dropped`, `reach_from`), finds
/// they start before the trim, and halts naming the relation; the whole
/// run follows. (The mean has two relations in its conjunction, so the
/// kernel reads the window's rows itself.)
#[test]
fn a_plan_run_that_keeps_only_its_window_halts_on_a_lookback_first_derived_at_the_previous_row_of_a_name_back_after_an_absence() {
    let src = review_book(
        "slowback",
        "    span : Duration = 40d\n    w : Scalar = 0.02",
        &[
            "    rel slow(A: Equity, @T, M: Price<USD>)",
            "    slow(A, T, M) :- universe(A, T), M = mean(P) over (T1 in window[span] min 1, close(A, T1, P), open(A, T1, O), P > O * 0.5).",
            "    rel back(A: Equity, @T, T0: Timestamp, M0: Price<USD>)",
            "    back(A, T, T0, M0) :- universe(A, T), prev_row(A, T, T0), slow(A, T0, M0).",
            "    observe back",
        ],
        &[
            "    decide(T, hold(A, w)) :- back(A, T, T0, M0), close(A, T, P), P > M0.",
            "    decide(T, hold(A, 0)) :- held(A, T, _), back(A, T, T0, M0), close(A, T, P), P <= M0.",
        ],
    );
    let alone = |e: u32, i: usize| if e == 7 { (150..170).contains(&i) } else { i == 149 };
    let (p, ds, _) = review_market(&src, "slowback", 300, alone);
    let pg = common::plan_program(&src, "slowback");
    let why = window_halts_and_the_whole_run_follows(&p, &ds, &pg, 50);
    assert!(why.contains("`slow`"), "the halt names the relation whose lookback starts before the trim: {}", why);
}

/// The same derivation in its calendar's first bucket (ERRATA E-180,
/// E-183): `back` reads at each name's previous row, when that row ends a
/// month, the month's mean. At the calendar's first label a bucket reaches
/// back to the data's first bar, a chain with no earliest bar
/// (`reach::WHOLE`). S007 alone has a bar on January's last day, and none
/// in the weeks after, so its January mean is first derived late in
/// February, after the eviction's cutoff and once the trim has dropped
/// January's first rows. The run that keeps only its window follows that
/// derivation's reads (`Kernel::reads_dropped`), finds they start at the
/// data's first bar, and halts naming the relation; the whole run follows.
/// (Taken for a chain whose reads were all held, the mean was derived
/// silently from the rows the trim left.)
#[test]
fn a_plan_run_that_keeps_only_its_window_halts_on_a_months_mean_first_derived_in_the_first_month_at_the_previous_row_of_a_name_back_after_an_absence() {
    let src = common::StrategyParts {
        name: "firstmonth".into(),
        calendars: Some("monthly = months(1)".into()),
        params: "    w : Scalar = 0.02".into(),
        rules: [
            "    rel mmean(A: Equity, @T: monthly, M: Price<USD>)",
            "    mmean(A, T, M) :- close@monthly(A, T, _), M = mean(P) over (T1 in bucket(monthly, T), close(A, T1, P), open(A, T1, O), P > O * 0.5).",
            "    rel back(A: Equity, @T, T0: Timestamp, M0: Price<USD>)",
            "    back(A, T, T0, M0) :- universe(A, T), prev_row(A, T, T0), mmean(A, T0, M0).",
            "    observe back",
        ]
        .join("\n"),
        decides: [
            "    decide(T, hold(A, w)) :- back(A, T, T0, M0), close(A, T, P), P > M0.",
            "    decide(T, hold(A, 0)) :- held(A, T, _), back(A, T, T0, M0), close(A, T, P), P <= M0.",
        ]
        .join("\n"),
        execution: common::FRICTIONLESS.replace("numerics running", "numerics two_pass"),
        ..Default::default()
    }
    .render();
    // January's last bar, and S007's first bar back, late in February.
    let (_, _, all) = review_market(&src, "firstmonth", 300, |_, _| false);
    let february = abt_tests::day("2018-02-01");
    let last = all.partition_point(|&b| b < february) - 1;
    let back = all.partition_point(|&b| b < february + 25 * DAY);
    assert!(
        all[last] >= february - 3 * DAY && all[back] < february + 30 * DAY,
        "{} and {} days",
        (february - all[last]) / DAY,
        (all[back] - february) / DAY
    );
    let alone = |e: u32, i: usize| if e == 7 { (last + 1..back).contains(&i) } else { i == last };
    let (p, ds, _) = review_market(&src, "firstmonth", 300, alone);
    let pg = common::plan_program(&src, "firstmonth");
    let why = window_halts_and_the_whole_run_follows(&p, &ds, &pg, 50);
    assert!(why.contains("`mmean`"), "the halt names the relation whose bucket starts with the data: {}", why);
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
