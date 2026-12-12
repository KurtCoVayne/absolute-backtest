//! A rows window asked at a bar behind its group's last bar (06-performance
//! 3.5, ERRATA E-237): served from the group's own state, extended below
//! its first bar where the walk a new group makes from that bar would reach
//! further, the window is the walk's, bit for bit, and halts where the walk
//! halts. Debug builds (these tests) make the walk beside every such request
//! and compare (`Kernel::rows_served_walking`); the tests below make sure
//! the requests happen, compare whole runs with the switch on and off, and
//! hold the cases the guard leaves to the walk.

use abt_kernel::compiler::{compile, CompileOptions};
use abt_kernel::kernel::{Dataset, ExecConfig, Replay, RunResult, SimExecutor};
use abt_kernel::lower::Numerics;
use abt_kernel::verify::tv;
use abt_kernel::{Lit, Program};
use abt_tests as common;

fn set_param(p: &mut Program, name: &str, value: Lit) -> bool {
    let mut found = false;
    for params in p.params.values_mut() {
        if let Some(x) = params.get_mut(name) {
            x.value = value.clone();
            found = true;
        }
    }
    found
}

/// The program's configuration with the two-pass reduction (`numerics
/// two_pass`, MW14's), which the guard asks, and the switch.
fn config(p: &Program, backward: bool) -> ExecConfig {
    let mut cfg = ExecConfig::from_program(p);
    cfg.running_sums = false;
    cfg.rows_backward = backward;
    cfg
}

/// The run and its kernel's counters.
fn ran(p: &Program, ds: &Dataset, cfg: ExecConfig) -> (Result<RunResult, String>, abt_kernel::kernel::KernelStats) {
    match common::run_kernel(p, ds, cfg) {
        Ok((r, k)) => (Ok(r), k.stats()),
        Err(e) => (Err(e.to_string()), Default::default()),
    }
}

/// The run as `abt run --evaluator block` makes it: under the compiled
/// plan, whose rewrites put a rule's test of its bar first.
fn ran_planned(p: &Program, ds: &Dataset, backward: bool) -> (Result<RunResult, String>, abt_kernel::kernel::KernelStats) {
    let mut cfg = config(p, backward);
    cfg.block_eval = true;
    cfg.block_identity = true;
    let compiled = compile(
        p,
        &CompileOptions {
            numerics: Numerics::from_running_sums(cfg.running_sums),
            ..CompileOptions::default()
        },
    );
    let client = common::client(p, ds);
    let mut exec = SimExecutor::new(cfg.clone());
    let opts = Replay {
        read_after_any: true,
        ..Default::default()
    };
    match abt_kernel::kernel::replay(p, Some(&compiled.lowered), &client, cfg, &mut exec, &opts, &mut |_| {}) {
        Ok((r, k)) => (Ok(r), k.stats()),
        Err(e) => (Err(e.to_string()), Default::default()),
    }
}

/// MW14 on a synthetic market whose book trades from its second year: at
/// its first trading week the latch reaches back over the first year, whose
/// weeks `clenow`, `ma` and `eligible` are then asked at one after another,
/// each behind the state its first trading week opened (the 27 seconds of
/// one barrier of the real run). Served from the states the run is the run
/// that walks, and it walks far fewer bars.
#[test]
fn mw14_trading_from_its_second_year_is_the_run_that_walks_and_walks_less() {
    let names: Vec<String> = (0..60).map(|i| format!("S{:03}", i)).collect();
    let syms: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut p = common::program(&common::corpus_source("company", "mw14"), "mw14");
    let ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2010, 1, 4), 700, 11);
    assert!(set_param(&mut p, "first_trade", Lit::Time(common::day("2011-01-07"))), "mw14 has no `first_trade`");
    // As the benchmark runs it (`--evaluator block`, the compiled plan).
    let (walked, s0) = ran_planned(&p, &ds, false);
    let (served, s1) = ran_planned(&p, &ds, true);
    let (walked, served) = (walked.expect("the run that walks"), served.expect("the run served from its states"));
    assert!(walked.fills.len() > 50, "{} fills", walked.fills.len());
    assert_eq!(tv::digest(&walked), tv::digest(&served), "the run served from its states is not the run that walks");
    assert!(s0.window_backward > 1000, "{} requests behind a group's last bar", s0.window_backward);
    assert_eq!(s0.window_backward, s1.window_backward, "the requests behind a group's last bar are the run's");
    assert!(
        3 * s1.rows_walked_bars < s0.rows_walked_bars,
        "served from its states the run walks {} bars, the run that walks {}",
        s1.rows_walked_bars,
        s0.rows_walked_bars
    );
}

/// A book with a rows window `lg` (a mean of log prices, which halts on a
/// non-positive close) read by a recursion over each name's rows.
fn late_recursion(from: i64) -> Program {
    let src = common::StrategyParts {
        name: "late_recursion".into(),
        universe: "universe(A, T) :- close(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 1 shares\n    from_t : Timestamp = 2000-01-03".into(),
        rules: [
            "    rel lg(A: Equity, @T, V: Scalar)",
            "    lg(A, T, V) :- universe(A, T), P0 = 1 USD/share, V = mean(log(P / P0)) over (T1 in rows[3] min 1, close(A, T1, P)).",
            "    rel up(A: Equity, @T)",
            "    up(A, T) :- first_row(A, T).",
            "    up(A, T) :- lg(A, T, V), V > -1000, prev_row(A, T, T1), up(A, T1).",
        ]
        .join("\n"),
        decides: "    decide(T, trade(A, qty)) :- T >= from_t, up(A, T), flat(A, T).".into(),
        ..Default::default()
    }
    .render();
    let mut p = common::program(&src, "late_recursion");
    assert!(set_param(&mut p, "from_t", Lit::Time(from)));
    p
}

/// The closes of one instrument, in time order.
fn times_of(ds: &Dataset, id: &str) -> Vec<i64> {
    let sym = abt_kernel::kernel::Value::Equity(ds.symbols.get(id).unwrap());
    let mut times: Vec<i64> = ds.facts["close"].iter().filter(|tu| tu[0] == sym).filter_map(|tu| tu[1].as_time()).collect();
    times.sort_unstable();
    times
}

/// The close of `id` at `t` set to `price`.
fn with_close(mut ds: Dataset, id: &str, t: i64, price: f64) -> Dataset {
    let sym = abt_kernel::kernel::Value::Equity(ds.symbols.get(id).unwrap());
    for tu in ds.facts.get_mut("close").unwrap() {
        if tu[0] == sym && tu[1].as_time() == Some(t) {
            tu[2] = abt_kernel::kernel::Value::Num(price);
        }
    }
    ds
}

/// The anchored bars a group of a `rows[3]` window keeps and a new group's
/// walk reaches: 3, a checkpoint's span of 8, and 16 of slack.
const KEPT: usize = 3 + 8 + 16;

/// `lg` asked of a kernel loaded whole at `u`, then at each bar below it
/// down to `down`, as a recursion reaching back asks it: each answer, or
/// the halt, as text.
fn asked_down(p: &Program, ds: &Dataset, times: &[i64], u: usize, down: usize, backward: bool) -> Vec<String> {
    let mut k = common::loaded_kernel(p, ds, config(p, backward));
    (down..=u)
        .rev()
        .map(|i| match k.query("lg", times[i], &[]) {
            Ok(rows) => format!("{} {:?}", i, rows),
            Err(e) => format!("{} halt {}", i, e),
        })
        .collect()
}

/// A window asked at a bar and then one bar lower each time, as a
/// recursion reaching back asks it: served from the group's state each
/// answer is the walk's, and so is each halt. One bad close (a log of
/// zero) is put at four places relative to the state the first request
/// opens, which reaches `KEPT` anchored bars down from `u`: inside it but
/// outside every window asked (the state's own walk halts, the first
/// request with it); just below it, inside the walk of the next request
/// (the window there does not hold the bar: the walk of a new group solves
/// its N′ anchored bars, not its N, and halts on it; served from the state,
/// the extension below solves it in the walk's order and halts the same);
/// further below, reached a few requests later; and below every walk, where
/// nothing reads it.
#[test]
fn a_window_asked_one_bar_lower_each_time_is_the_walks_and_halts_where_it_halts() {
    let ds = abt_kernel::data::synthetic_for_program(&late_recursion(0), &["AAA", "BBB"], (2020, 1, 6), 160, 7);
    let times = times_of(&ds, "E1");
    let p = late_recursion(0);
    let (u, down) = (120, 100);
    let walked = asked_down(&p, &ds, &times, u, down, false);
    let served = asked_down(&p, &ds, &times, u, down, true);
    assert!(walked.iter().all(|a| !a.contains("halt")), "{:?}", walked);
    assert_eq!(walked, served);
    // The state opened at `u` holds bars `u - KEPT + 1` to `u`; the walk of
    // the request at `t` reaches `t - KEPT + 1`; the lowest request is at
    // `down`, whose walk reaches `down - KEPT + 1`.
    let cases = [(u - 10, Some(u)), (u - KEPT, Some(u - 1)), (u - KEPT - 5, Some(u - 6)), (down - KEPT - 5, None)];
    for (bad, first_halt) in cases {
        let ds = with_close(ds.clone(), "E1", times[bad], 0.0);
        let walked = asked_down(&p, &ds, &times, u, down, false);
        let served = asked_down(&p, &ds, &times, u, down, true);
        assert_eq!(walked, served, "bad close at bar {}", bad);
        let halted = walked.iter().find(|a| a.contains("halt")).map(|a| a.split(' ').next().unwrap().parse::<usize>().unwrap());
        assert_eq!(halted, first_halt, "bad close at bar {}: {:?}", bad, walked);
    }
}

/// A request below the bars a group's state holds (its first anchored
/// bar) is the walk's: the state is neither read nor extended, and the
/// request walks as a new group does, as many bars as with the switch off.
#[test]
fn a_request_below_a_groups_state_walks() {
    let ds = abt_kernel::data::synthetic_for_program(&late_recursion(0), &["AAA", "BBB"], (2020, 1, 6), 160, 7);
    let times = times_of(&ds, "E1");
    let p = late_recursion(0);
    let asked = |backward: bool| {
        let mut k = common::loaded_kernel(&p, &ds, config(&p, backward));
        let at = |k: &mut abt_kernel::kernel::Kernel<'_>, i: usize| format!("{:?}", k.query("lg", times[i], &[]).unwrap());
        let top = at(&mut k, 150);
        let before = k.stats();
        // Below the state opened at 150, which holds KEPT anchored bars.
        let low = at(&mut k, 150 - 2 * KEPT);
        let after = k.stats();
        (
            top,
            low,
            after.rows_walks - before.rows_walks,
            after.rows_walked_bars - before.rows_walked_bars,
            after.window_backward - before.window_backward,
        )
    };
    let (walked, served) = (asked(false), asked(true));
    assert!(walked.4 >= 1, "the request below is not behind its groups' last bars");
    assert_eq!(walked, served);
    // A bad close between the request and the state's first bar: the walk
    // from the request does not reach it, so neither does the request;
    // served from the state (extended down from its first bar) it would.
    let low = 150 - 2 * KEPT;
    let ds = with_close(ds.clone(), "E1", times[low + 10], 0.0);
    let (walked, _) = asked_at(&p, &ds, &times, 150, &[low], false);
    let (served, _) = asked_at(&p, &ds, &times, 150, &[low], true);
    assert!(!walked[0].contains("halt"), "{:?}", walked);
    assert_eq!(walked, served);
}

/// `lg` asked of a kernel loaded whole at `top`, then at each of `asked`
/// in turn: each answer, or the halt, as text; and the walks made after
/// the first request.
fn asked_at(p: &Program, ds: &Dataset, times: &[i64], top: usize, asked: &[usize], backward: bool) -> (Vec<String>, usize) {
    let mut k = common::loaded_kernel(p, ds, config(p, backward));
    let _ = k.query("lg", times[top], &[]).unwrap();
    let before = k.stats().rows_walks;
    let answers = asked
        .iter()
        .map(|&i| match k.query("lg", times[i], &[]) {
            Ok(rows) => format!("{} {:?}", i, rows),
            Err(e) => format!("{} halt {}", i, e),
        })
        .collect();
    (answers, k.stats().rows_walks - before)
}

/// Requests below the bars a group's state holds, in time order, as the
/// observed relations' ledger asks them after a run (MW14's 1990 weeks):
/// served from the group's second state, brought up a bar at a time, each
/// answer the walk's, with one walk where the switch off makes one a
/// request; a request then below the second state walks again; and with a
/// bad close among the bars brought up, each request halts where the walk
/// from it halts, and the request after it too (06-performance 3.5,
/// Proposition 3.5).
#[test]
fn requests_below_a_groups_state_in_time_order_are_the_walks() {
    let ds = abt_kernel::data::synthetic_for_program(&late_recursion(0), &["AAA", "BBB"], (2020, 1, 6), 160, 7);
    let times = times_of(&ds, "E1");
    let p = late_recursion(0);
    // In time order, then below the second state, then a jump of more than
    // N′ anchored bars past it (the walk lies within the new bars).
    let asked: Vec<usize> = (5..40).chain([2, 3, 4]).chain([90, 91, 92]).collect();
    let (walked, w0) = asked_at(&p, &ds, &times, 150, &asked, false);
    let (served, w1) = asked_at(&p, &ds, &times, 150, &asked, true);
    assert!(walked.iter().all(|a| !a.contains("halt")), "{:?}", walked);
    assert_eq!(walked, served);
    assert!(w0 >= asked.len(), "{} walks for {} requests", w0, asked.len());
    assert!(4 * w1 <= w0, "served from the second state the requests walk {} times, {} with the switch off", w1, w0);
    // A jump past the second state over a bad close the walk from the
    // request does not reach (the walk lies within the bars after the state):
    // no halt, as no halt for the walk.
    let ds_jump = with_close(ds.clone(), "E1", times[30], 0.0);
    let jump: Vec<usize> = (5..21).chain([70, 71]).collect();
    let (walked, _) = asked_at(&p, &ds_jump, &times, 150, &jump, false);
    let (served, _) = asked_at(&p, &ds_jump, &times, 150, &jump, true);
    assert!(walked.iter().all(|a| !a.contains("halt")), "{:?}", walked);
    assert_eq!(walked, served);
    for bad in [12, 39] {
        let ds = with_close(ds.clone(), "E1", times[bad], 0.0);
        let (walked, _) = asked_at(&p, &ds, &times, 150, &asked, false);
        let (served, _) = asked_at(&p, &ds, &times, 150, &asked, true);
        assert_eq!(walked, served, "bad close at bar {}", bad);
        assert!(walked.iter().any(|a| a.contains("halt")), "bad close at bar {}: {:?}", bad, walked);
    }
}

/// The guard: under running sums (`numerics running`) a moment aggregate is
/// served from its sums along the walk's checkpoints, which the proof does
/// not cover; the walk is kept, so the switch changes nothing such a run
/// does.
#[test]
fn under_running_sums_a_request_behind_its_group_walks() {
    let ds = abt_kernel::data::synthetic_for_program(&late_recursion(0), &["AAA", "BBB"], (2020, 1, 6), 160, 7);
    let times = times_of(&ds, "E1");
    let p = late_recursion(times[120]);
    for (running, trimmed) in [(true, false)] {
        let mut stats = Vec::new();
        let mut digests = Vec::new();
        for backward in [false, true] {
            let mut cfg = config(&p, backward);
            cfg.running_sums = running;
            cfg.trim_stores = trimmed;
            let (r, s) = ran(&p, &ds, cfg);
            digests.push(tv::digest(&r.expect("the run")));
            stats.push(s);
        }
        assert_eq!(digests[0], digests[1]);
        assert!(stats[0].window_backward > 0, "running {} trimmed {}: no request behind a group's last bar", running, trimmed);
        assert_eq!(
            (stats[0].rows_walks, stats[0].rows_walked_bars),
            (stats[1].rows_walks, stats[1].rows_walked_bars),
            "running {} trimmed {}: the switch changed the walks",
            running,
            trimmed
        );
    }
}
