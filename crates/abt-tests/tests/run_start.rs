//! What the kernel settles before a run starts, found by the Oct 9 study: a
//! label the data never carries is warned; and the daily reading of the
//! average daily volume at a sub-daily resolution. And where a run with a
//! window ends (ERRATA E-183): at its window's last decision bar, with the
//! outputs of the run that read the stream to its end.

#![allow(clippy::result_large_err)]

use abt_tests as common;

use abt_kernel::check::Program;
use abt_kernel::data::synthetic_daily;
use abt_kernel::kernel::{Dataset, ExecConfig, Kernel, Replay, RunError, RunResult, SimExecutor, Value};
use abt_kernel::verify::tv;

/// Buy one share of a member of the list `list` when flat.
fn member_of(name: &str, list: &str) -> String {
    common::StrategyParts {
        name: name.into(),
        needs: format!("need bars @1d   need actions   need listing   need lists \"{list}\""),
        params: "    qty : Quantity<Shares> = 1 shares".into(),
        decides: format!("    decide(T, trade(A, qty)) :- universe(A, T), member(A, T, \"{list}\"), flat(A, T)."),
        ..Default::default()
    }
    .render()
}

/// The synthetic catalog's lists are `SPX` and `SP500`; a program naming
/// `SP400` (a list of the class's vocabulary the data happens not to carry)
/// decides nothing, and the run says so, naming the labels the data holds.
/// A warning and not a refusal: a vocabulary member the data happens not to
/// carry is a legitimate literal that is simply false on it.
#[test]
fn an_unknown_label_is_warned_at_run_start() {
    let prog = common::program(&member_of("wrong_label", "SP400"), "wrong_label");
    let ds = synthetic_daily(&["AAA", "BBB"], (2022, 1, 3), 40, 7);
    let result = abt_tests::run(&prog, &ds, ExecConfig::frictionless()).unwrap();
    assert!(result.decisions.is_empty());
    let w = result.warnings.iter().find(|w| w.bias == "vocabulary").expect("a vocabulary warning");
    assert!(w.message.contains("`SP400`") && w.message.contains("no relation of the data"), "{}", w.message);
    assert!(w.message.contains("SPX"), "{}", w.message);
    // The same program with the data's label runs without the warning.
    let prog = common::program(&member_of("right_label", "SPX"), "right_label");
    let result = abt_tests::run(&prog, &ds, ExecConfig::frictionless()).unwrap();
    assert!(result.warnings.iter().all(|w| w.bias != "vocabulary"));
}

/// Two days of three minute bars with a volume of 100 each: at a minute
/// resolution the ADV at a bar of the second day is the first day's summed
/// volume, 300, not the mean bar volume of 100.
#[test]
fn adv_at_a_minute_resolution_is_a_daily_volume() {
    // Buys above a price floor no bar reaches: never trades.
    let src = common::StrategyParts {
        name: "never_min".into(),
        needs: "need bars @1m   need listing".into(),
        params: "    qty : Quantity<Shares> = 1 shares\n    floor : Price<USD> = 100000 USD/share".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), close(A, T, P), P > floor.".into(),
        ..Default::default()
    }
    .render();
    let prog = common::program(&src, "never_min");
    let mut ds = Dataset::new();
    let x = ds.add_security("X", "X", common::day("2024-01-02"), None);
    for d in ["2024-01-02", "2024-01-03"] {
        ds.add("listed", vec![Value::Equity(x), Value::Time(common::day(d))]);
    }
    let bars = ["2024-01-02T09:31:00", "2024-01-02T09:32:00", "2024-01-02T09:33:00", "2024-01-03T09:31:00", "2024-01-03T09:32:00"];
    for b in bars {
        let t = common::day(b);
        for rel in ["open", "high", "low", "close"] {
            ds.add(rel, vec![Value::Equity(x), Value::Time(t), Value::Num(10.0)]);
        }
        ds.add("volume", vec![Value::Equity(x), Value::Time(t), Value::Num(100.0)]);
    }
    ds.derive_tickers();
    let k = abt_tests::loaded_kernel(&prog, &ds, ExecConfig::frictionless());
    let sym = k.symbols.get("X").unwrap();
    let bars = k.decision_bars();
    assert_eq!(bars.len(), 5);
    // On the second day: the previous day's 300 (the partial current day is left out).
    assert_eq!(k.adv(sym, &bars, 4), Some(300.0));
    // On the first day there is no previous day: the volume so far stands in.
    assert_eq!(k.adv(sym, &bars, 1), Some(200.0));
}

/// A run over a data service holding `ds`, read as `opts` says, with the
/// kernel it ends with.
fn replayed<'p>(p: &'p Program, ds: &Dataset, cfg: ExecConfig, opts: &Replay) -> Result<(RunResult, Kernel<'p>), RunError> {
    let client = common::client(p, ds);
    let mut exec = SimExecutor::new(cfg.clone());
    abt_kernel::kernel::replay(p, None, &client, cfg, &mut exec, opts, &mut |_| {})
}

/// Everything a run's stored rows are made from, less the parts named.
fn rows_of(r: &RunResult, less: &[&str]) -> serde_json::Value {
    let mut v = serde_json::to_value(r).expect("a run serialises");
    for part in less {
        v.as_object_mut().expect("a run is a record").remove(*part);
    }
    v
}

/// A run with an `end` reads nothing after its window's last decision
/// barrier (ERRATA E-183), and is the run that read the stream to its end:
/// the same bars, decisions, fills, book and events, on every corpus
/// program and both books, with an `end` alone and with a `start` too,
/// under the set evaluator on one thread and the block evaluator on four.
/// What may differ is what counts the stream: the tuples received (the
/// stats), the tuples in the data (the coverage) and the late tuples.
#[test]
fn a_run_stops_at_its_windows_last_decision_bar_and_equals_the_run_that_read_to_the_datas_end() {
    let to_the_end = Replay {
        whole_stream: true,
        ..Default::default()
    };
    let (mut programs, mut stopped_short) = (0, 0);
    for path in common::golden_programs() {
        let (p, ds) = common::golden_inputs(&path).unwrap();
        let Ok((all, _)) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()) else {
            continue;
        };
        let n = all.bars.len();
        assert!(n >= 8, "{}: {} bars", p.strategy, n);
        let mut short = false;
        for (start, end) in [(None, all.bars[n / 2]), (Some(all.bars[n / 4]), all.bars[n / 2])] {
            for (threads, block) in [(1, false), (4, true)] {
                let mut cfg = ExecConfig::from_program(&p);
                cfg.start = start;
                cfg.end = Some(end);
                cfg.threads = threads;
                cfg.parallel_min_rows = 1;
                cfg.block_eval = block;
                cfg.block_identity = block;
                let read_whole = replayed(&p, &ds, cfg.clone(), &to_the_end);
                let stopped = replayed(&p, &ds, cfg, &Replay::default());
                match (read_whole, stopped) {
                    (Ok((r0, k0)), Ok((r1, k1))) => {
                        let (d0, d1) = (tv::digest(&r0), tv::digest(&r1));
                        if d0 != d1 {
                            let (at, a, b) = tv::first_difference(&d0, &d1).unwrap_or((0, String::new(), String::new()));
                            panic!(
                                "{} (start {:?}, {} thread(s)): the run that stops differs at line {}:\n  to the end: {}\n  stopped:    {}",
                                p.strategy, start, threads, at, a, b
                            );
                        }
                        let less = ["stats", "coverage", "late"];
                        assert_eq!(rows_of(&r0, &less), rows_of(&r1, &less), "{} (start {:?}, {} thread(s))", p.strategy, start, threads);
                        assert_eq!(r1.bars.last(), Some(&end), "{}", p.strategy);
                        // The last bucket the stopped run opened is its last bar's.
                        assert_eq!(k1.bars_at(&p.decision_cal).last(), Some(&end), "{}", p.strategy);
                        assert!(k0.bars_at(&p.decision_cal).last() > Some(&end), "{}", p.strategy);
                        assert!(k1.stats().received_rows <= k0.stats().received_rows, "{}", p.strategy);
                        short |= k1.stats().received_rows < k0.stats().received_rows;
                    }
                    (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{}: the runs halt differently", p.strategy),
                    (a, b) => panic!("{}: one run halts and the other does not: {:?} against {:?}", p.strategy, a.err(), b.err()),
                }
            }
        }
        programs += 1;
        stopped_short += usize::from(short);
    }
    assert!(programs >= 24, "{} programs ran", programs);
    assert!(stopped_short >= programs - 2, "{} of {} programs read less than their stream", stopped_short, programs);
}

/// What a run keeps of the stream before its window opens follows the
/// history it keeps, and is no part of what it is (ERRATA E-183, E-133).
/// The same program over the same binding and window, made keeping only its
/// window on four threads and keeping its history on one, is one run: the
/// run that keeps only its window leaves out the tuples its window cannot
/// reach, the run that keeps its history (`--history all`, the run a plan
/// makes again when the first halts) leaves none out, both stop at the
/// window's last decision bar, and the second writing into the store the
/// first wrote is accepted row for row, in either order.
#[test]
fn the_run_that_keeps_its_history_leaves_no_tuple_out_and_is_the_run_that_keeps_only_its_window() {
    common::init();
    let p = common::corpus_program("sma_crossover");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB", "SPY", "DDD"], (2022, 1, 3), 400, 11);
    let (all, _) = replayed(&p, &ds, ExecConfig::from_program(&p), &Replay::default()).unwrap();
    let n = all.bars.len();
    let window = |cfg: &mut ExecConfig| {
        cfg.start = Some(all.bars[n / 2]);
        cfg.end = Some(all.bars[3 * n / 4]);
    };
    let opts = Replay {
        write_outputs: true,
        ..Default::default()
    };
    for order in [[(4, true), (1, false)], [(1, false), (4, true)]] {
        let svc = abt::serve_dataset(&ds, &p).unwrap();
        let client = abt_kernel::kernel::DataClient::connect(abt::connect_data(&svc).unwrap()).unwrap();
        let mut made = Vec::new();
        for (threads, window_only) in order {
            let mut cfg = ExecConfig::from_program(&p);
            window(&mut cfg);
            cfg.threads = threads;
            cfg.parallel_min_rows = 1;
            cfg.trim_stores = window_only;
            let mut exec = SimExecutor::new(cfg.clone());
            let (r, k) = abt_kernel::kernel::replay(&p, None, &client, cfg, &mut exec, &opts, &mut |_| {}).unwrap_or_else(|e| panic!("{} thread(s), its window only {}: {}", threads, window_only, e));
            let floors = k.window_floors_named();
            if window_only {
                assert!(floors.iter().any(|(name, _)| name == "close"), "`close` is bounded: {:?}", floors);
                assert!(k.stats().unreached_rows > 0);
            } else {
                assert_eq!((floors, k.stats().unreached_rows), (Vec::new(), 0), "the run that keeps its history bounds nothing");
            }
            assert_eq!(r.bars.last(), Some(&all.bars[3 * n / 4]));
            made.push((r.run_id.clone(), tv::digest(&r), k.stats().received_rows, common::run_rows(&client, &r.run_id)));
        }
        assert_eq!((&made[0].0, &made[0].1, made[0].2), (&made[1].0, &made[1].1, made[1].2));
        common::assert_same_run_rows("one run, held both ways", &made[0].3, &made[1].3);
    }
}
