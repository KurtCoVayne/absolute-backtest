//! The second hunt on the engine's synthetic markets (Dec 10 to 11, 2026;
//! ERRATA E-202 to E-206): programs the checker passed and the run answered
//! wrongly. A stuck instance that a later literal excludes halted the run;
//! the optimised plan dropped rules that fire; a `prior_rows` window lost
//! the group's first row; a capital below zero and a combo leg that is no
//! number ran to the end; a recursion an override steps nowhere overflowed
//! the stack.

#![allow(clippy::result_large_err)]

use abt_kernel::check::{Code, Program};
use abt_kernel::compiler::{compile, CompileOptions};
use abt_kernel::data::synthetic_minute;
use abt_kernel::ir::{Duration, Lit};
use abt_kernel::kernel::{Dataset, ExecConfig, RunError, RunResult};
use abt_tests as common;

/// What a run that should have ended did instead.
fn outcome<T>(r: Result<T, RunError>) -> String {
    match r {
        Ok(_) => "the run ended".into(),
        Err(e) => format!("{:?}", e),
    }
}

/// The run's decisions in order: bar and decision.
fn decided(r: &RunResult) -> Vec<String> {
    r.decisions.iter().map(|d| format!("{} {}", d.t, r.describe_decision(&d.decision))).collect()
}

/// The decisions of the program as written and under the optimised plan.
fn both_plans(p: &Program, ds: &Dataset) -> (Vec<String>, Vec<String>) {
    let written = common::run(p, ds, ExecConfig::from_program(p)).unwrap_or_else(|e| panic!("as written: {}", e));
    let lowered = compile(p, &CompileOptions::default()).lowered;
    let optimised = common::run_planned(p, &lowered, ds, ExecConfig::from_program(p)).unwrap_or_else(|e| panic!("optimised: {}", e));
    (decided(&written), decided(&optimised))
}

/// Names that rise and fall on alternate days, out of step with one another.
fn alternating() -> Dataset {
    common::markets(
        (2024, 1, 8),
        &[
            ("AAA", &[10.0, 11.0, 10.0, 12.0, 11.0, 12.0, 11.5, 12.5]),
            ("BBB", &[20.0, 19.0, 21.0, 20.0, 22.0, 21.0, 23.0, 22.0]),
            ("CCC", &[30.0, 31.0, 30.5, 31.5, 31.0, 32.0, 31.5, 32.5]),
        ],
    )
}

const RET: &str = "    rel ret(A: Equity, @T, R: Scalar)\n    ret(A, T, R) :- universe(A, T), prev_row(A, T, T0), close(A, T, P), close(A, T0, P0), R = P / P0 - 1.";

/// E-202. The square root of a negative return leaves the instance stuck,
/// and the first window, which reads the root, is skipped. Its `T1` and `X`
/// are its own; counted as the rule's, they made the second window over
/// the same names skipped too, and with it the test that excludes the
/// instance: the run halted on the root. It ends, under every evaluator,
/// and decides on the days the return is not negative.
#[test]
fn a_window_after_a_skipped_one_still_excludes_the_instance() {
    let ds = alternating();
    let src = common::StrategyParts {
        name: "two_windows".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: RET.into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), ret(A, T, R), Y = sqrt(R), M1 = sum(X * Y) over (T1 in rows[2] min 1, close(A, T1, X)), M2 = sum(X * R) over (T1 in rows[2] min 1, close(A, T1, X)), M2 >= 0 USD/share, flat(A, T)."
            .into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "two_windows");
    let mut seen: Option<Vec<String>> = None;
    for (threads, block) in [(1, false), (1, true), (4, false), (4, true)] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.threads = threads;
        cfg.parallel_min_rows = 1;
        cfg.block_eval = block;
        cfg.block_identity = block;
        let r = common::run(&p, &ds, cfg).unwrap_or_else(|e| panic!("{} thread(s), block {}: {}", threads, block, e));
        let d = decided(&r);
        assert!(!d.is_empty(), "{} thread(s), block {}: the days of a return above zero decide", threads, block);
        match &seen {
            Some(first) => assert_eq!(first, &d, "{} thread(s), block {}", threads, block),
            None => seen = Some(d),
        }
    }
}

/// E-202. Over a block of 32 rows or more an atom is joined in one merge
/// pass, and the stuck instances were left where they stood: one the atom
/// does not hold for stayed, and the default run halted where the run a
/// row at a time excluded it. Five names give 125 rows a bar; `up` does not
/// hold for the one that falls, whose root is the stuck one.
#[test]
fn a_merge_joined_atom_excludes_a_stuck_instance() {
    let ds = common::markets(
        (2024, 1, 8),
        &[
            ("AAA", &[10.0, 11.0, 12.0, 13.0, 14.0, 15.0]),
            ("BBB", &[20.0, 21.0, 22.0, 23.0, 24.0, 25.0]),
            ("CCC", &[30.0, 31.0, 32.0, 33.0, 34.0, 35.0]),
            ("DDD", &[40.0, 41.0, 42.0, 43.0, 44.0, 45.0]),
            ("EEE", &[50.0, 49.0, 48.0, 47.0, 46.0, 45.0]),
        ],
    );
    let src = common::StrategyParts {
        name: "merge_exclude".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: format!("{}\n    rel up(A: Equity, @T)\n    up(A, T) :- ret(A, T, R), R >= 0.", RET),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), universe(B, T), universe(C, T), ret(A, T, R), Y = sqrt(R), up(A, T), Y >= 0, flat(A, T).".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "merge_exclude");
    let mut seen: Option<Vec<String>> = None;
    for block in [None, Some(false), Some(true)] {
        let mut cfg = ExecConfig::from_program(&p);
        if let Some(b) = block {
            cfg.block_eval = b;
            cfg.block_identity = b;
        }
        let r = common::run(&p, &ds, cfg).unwrap_or_else(|e| panic!("block {:?}: {}", block, e));
        let d = decided(&r);
        assert!(!d.is_empty(), "block {:?}: the names that rise are bought", block);
        match &seen {
            Some(first) => assert_eq!(first, &d, "block {:?}", block),
            None => seen = Some(d),
        }
    }
}

/// E-203. A comparison that never holds inside a case form's guard empties
/// that branch, and inside an aggregation's conjunction it empties the
/// group: the `else` still gives a value and a count of no row is 0. Taken
/// as a literal of the body, either had the optimised plan drop a rule
/// that fires, and every decision built on it.
#[test]
fn a_guard_that_never_holds_in_a_case_or_a_group_keeps_the_rule() {
    let ds = alternating();
    let case = common::StrategyParts {
        name: "caseflag".into(),
        params: "    w : Scalar = 0.1\n    levered : Scalar = 0".into(),
        rules: "    rel size(A: Equity, @T, X: Scalar)\n    size(A, T, X) :- universe(A, T), X = case { levered = 1 -> 2 * w ; else -> w }.".into(),
        decides: "    decide(T, hold(A, X)) :- size(A, T, X).".into(),
        ..Default::default()
    }
    .render();
    let group = common::StrategyParts {
        name: "groupflag".into(),
        params: "    w : Scalar = 0.1\n    levered : Scalar = 0".into(),
        rules: "    rel calm(@T, C: Count)\n    calm(T, C) :- bar(T), C = count(B) over (close(B, T, P), P > 0 USD/share, levered = 1) within (T).".into(),
        decides: "    decide(T, hold(A, w)) :- calm(T, C), universe(A, T).".into(),
        ..Default::default()
    }
    .render();
    for (name, src) in [("caseflag", case), ("groupflag", group)] {
        let p = common::program(&src, name);
        let (written, optimised) = both_plans(&p, &ds);
        assert!(!written.is_empty(), "{}: the rule fires as written", name);
        assert_eq!(written, optimised, "{}: the optimised plan decides as the program is written", name);
    }
}

/// E-203. The deviation of two rows of a 0/1 series is 0.7071: the kernel's
/// is the sample deviation, and the analysis bounded it by the
/// population's, 0.5, so a guard at 0.6 was never true and the rule was
/// dropped.
#[test]
fn a_deviation_the_sample_reaches_keeps_the_rule() {
    let ds = alternating();
    let src = common::StrategyParts {
        name: "stdself".into(),
        params: "    w : Scalar = 0.1\n    lim : Scalar = 0.6".into(),
        rules: "    rel up(A: Equity, @T, X: Scalar)\n    up(A, T, X) :- prev_row(A, T, T0), close(A, T, P), close(A, T0, P0), P > P0, X = 1.\n    up(A, T, X) :- prev_row(A, T, T0), close(A, T, P), close(A, T0, P0), P <= P0, X = 0.\n    rel flip(A: Equity, @T, S: Scalar)\n    flip(A, T, S) :- universe(A, T), S = std(X) over (T1 in rows[2], up(A, T1, X)), S > lim."
            .into(),
        decides: "    decide(T, hold(A, w)) :- flip(A, T, S).".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "stdself");
    let (written, optimised) = both_plans(&p, &ds);
    assert!(!written.is_empty(), "a name that rises one day and falls the next has a deviation of 0.7071");
    assert_eq!(written, optimised);
}

/// E-203. A window's bound counts bars, and bounds the rows only when a bar
/// holds one: with the name left free the window holds a row for every
/// name, and a count above the bars was judged out of reach.
#[test]
fn a_count_over_every_name_keeps_the_rule() {
    let ds = alternating();
    let src = common::StrategyParts {
        name: "xrows".into(),
        params: "    w : Scalar = 0.1\n    lim : Count = 5".into(),
        rules: "    rel wide(A: Equity, @T, K: Count)\n    wide(A, T, K) :- universe(A, T), K = count(X) over (T1 in rows[3], close(B, T1, X)), K > lim.".into(),
        decides: "    decide(T, hold(A, w)) :- wide(A, T, K).".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "xrows");
    let (written, optimised) = both_plans(&p, &ds);
    assert!(!written.is_empty(), "three rows of three names are nine");
    assert_eq!(written, optimised);
}

/// E-203. A day's window of 15-minute bars holds every bar of the day: the
/// analysis counted one bar a day for any calendar but the base, bounded
/// the count at 2, and dropped a rule that asks for more than 3.
#[test]
fn a_days_window_of_intraday_bars_keeps_the_rule() {
    let ds = synthetic_minute(&["AAA", "BBB"], (2023, 1, 3), 3, 60, 11);
    let src = common::StrategyParts {
        name: "mincount".into(),
        needs: "need bars @1m   need listing".into(),
        calendars: Some("half = minutes(15)".into()),
        clock: "decide on half".into(),
        universe: "universe(A, T) :- listed(A, T), traded@half(A, T).".into(),
        params: "    w : Scalar = 0.1\n    lim : Count = 3".into(),
        rules: "    rel busy(A: Equity, @T, K: Count)\n    busy(A, T, K) :- universe(A, T), K = count(X) over (T1 in window[1d] min 1, close@half(A, T1, X)), K > lim.".into(),
        decides: "    decide(T, hold(A, w)) :- busy(A, T, K).".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "mincount");
    let (written, optimised) = both_plans(&p, &ds);
    assert!(!written.is_empty(), "an hour of minute bars is four 15-minute bars");
    assert_eq!(written, optimised);
}

/// E-203. A `trade` is a signed delta. Read as positive, a rule that finds
/// yesterday's sells in `decided` was never true and was dropped: the buy
/// that follows a sell was never decided.
#[test]
fn a_rule_that_reads_the_sells_keeps_firing() {
    let ds = alternating();
    let src = common::StrategyParts {
        name: "soldsign".into(),
        params: "    q : Quantity<Shares> = 10 shares".into(),
        rules: "    rel up(A: Equity, @T)\n    up(A, T) :- prev_row(A, T, T0), close(A, T, P), close(A, T0, P0), P > P0.\n    rel down(A: Equity, @T)\n    down(A, T) :- prev_row(A, T, T0), close(A, T, P), close(A, T0, P0), P <= P0.\n    rel sold(A: Equity, @T)\n    sold(A, T) :- universe(A, T), prev(T, T0), decided(T0, trade(A, Q)), Q <= 0 shares - q."
            .into(),
        decides: "    decide(T, trade(A, q)) :- up(A, T), sold(A, T).\n    decide(T, trade(A, Q)) :- down(A, T), Q = 0 shares - q.".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "soldsign");
    let (written, optimised) = both_plans(&p, &ds);
    assert!(written.iter().any(|d| d.contains("trade(AAA, 10)")), "a rise after a sell is bought: {:?}", written);
    assert_eq!(written, optimised);
}

/// E-204. The sum of the two rows before a bar, by a `prior_rows` window
/// and by two steps back. The window's first walk, at the name's first
/// row, finds nothing and set its floor after that row, which the walk had
/// not examined: the row entered no later window, and the name's third bar
/// had no sum. Both hold from the third bar on.
#[test]
fn a_prior_rows_window_keeps_the_names_first_row() {
    let ds = common::markets((2024, 1, 8), &[("AAA", &[10.0, 11.0, 10.0, 12.0, 11.0, 12.0]), ("BBB", &[20.0, 21.0, 22.0, 21.0, 23.0, 24.0])]);
    let src = common::StrategyParts {
        name: "prior_sum".into(),
        params: "    qty : Quantity<Shares> = 100 shares".into(),
        rules: "    rel a(A: Equity, @T, X: Price<USD>)\n    a(A, T, X) :- universe(A, T), X = sum(V) over (T1 in prior_rows[2], close(A, T1, V)).\n    rel b(A: Equity, @T, X: Price<USD>)\n    b(A, T, X) :- prev_row(A, T, T1), prev_row(A, T1, T2), close(A, T1, V1), close(A, T2, V2), X = V1 + V2."
            .into(),
        decides: "    decide(T, hold(A, qty)) :- universe(A, T), a(A, T, X), b(A, T, Y).".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "prior_sum");
    let r = common::run(&p, &ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("{}", e));
    let third = r.bars[2];
    let at_third = r.decisions.iter().filter(|d| d.t == third).count();
    assert_eq!(at_third, 2, "both names have two rows before their third bar: {:?}", decided(&r));
    assert_eq!(r.decisions.len(), 2 * (r.bars.len() - 2), "{:?}", decided(&r));
}

/// E-205. A capital of zero or less, a participation below zero and a gross
/// limit of zero or less are refused by the checker; a capital above zero
/// checks.
#[test]
fn a_capital_or_a_cap_below_zero_is_refused_by_the_checker() {
    let with = |field: &str| {
        common::StrategyParts {
            name: "sized".into(),
            params: "    w : Scalar = 0.1".into(),
            decides: "    decide(T, hold(A, w)) :- universe(A, T).".into(),
            execution: format!("equity_default with {{ {} }}", field),
            ..Default::default()
        }
        .render()
    };
    for (field, said) in [
        ("capital -1_000_000 USD fixed", "is no capital"),
        ("capital 0 USD fixed", "is no capital"),
        ("participation -0.1 of bar volume", "is no cap"),
        ("leverage gross <= 0 reject", "is no limit"),
    ] {
        let (_, diags) = common::check(&with(field), "sized");
        assert!(common::errors(&diags).iter().any(|(c, m)| *c == Code::P && m.contains(said)), "{}: {}", field, common::text(&diags));
    }
    common::program(&with("capital 500_000 USD fixed"), "sized");
}

/// E-205. A combo's leg of a quantity that is no number (here infinity less
/// infinity) filled, and the run ended ok on a cash and an equity that were
/// no number. It halts on the decision, as an amount that is no number
/// does.
#[test]
fn a_combo_leg_that_is_no_number_halts_the_run() {
    let ds = common::markets((2024, 1, 8), &[("AAA", &[10.0, 11.0, 10.0, 12.0, 11.0, 12.0]), ("BBB", &[20.0, 21.0, 22.0, 21.0, 23.0, 24.0])]);
    let src = common::StrategyParts {
        name: "nan_leg".into(),
        params: "    big : Scalar = 1.5e308 in 0.0..1.7e308\n    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel q(@T, Q: Quantity<Shares>)\n    q(T, Q) :- bar(T), X = 3 * big, Q = (X - X) * qty.".into(),
        decides: "    decide(T, combo([leg(\"AAA\", qty), leg(\"BBB\", Q)])) :- q(T, Q).".into(),
        execution: "equity_default with { slippage none   impact none   participation none }".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "nan_leg");
    match common::run(&p, &ds, ExecConfig::from_program(&p)) {
        Err(RunError::BadDecision { message, .. }) => assert!(message.contains("leg"), "{}", message),
        other => panic!("{}", outcome(other)),
    }
}

/// E-206. A recursion stepped by a `lag` whose duration is a parameter
/// checks on the default, a day. At no time at all the `lag` gives the bar
/// itself and the relation asks for itself. As written the kernel knows
/// the default and refuses the override; the optimised plan runs the
/// program at the override's point, where the default is no longer known,
/// and the run died of a stack overflow. It is refused there too, in the
/// words of the rule the override broke; on the default it runs.
#[test]
fn a_recursion_an_override_steps_nowhere_is_refused() {
    let ds = common::markets((2024, 1, 8), &[("AAA", &[10.0, 11.0, 10.0, 12.0, 11.0, 12.0])]);
    let src = common::StrategyParts {
        name: "lag_step".into(),
        params: "    qty : Quantity<Shares> = 1000 shares\n    a : Scalar = 0.05\n    d : Duration = 1d".into(),
        rules: "    rel lvl(A: Equity, @T, X: Price<USD>)\n    lvl(A, T, X) :- first_row(A, T), close(A, T, X).\n    lvl(A, T, X) :- universe(A, T), not first_row(A, T), lag(T, d, T0), lvl(A, T0, X0), close(A, T, P), X = (1 - a) * X0 + a * P."
            .into(),
        decides: "    decide(T, hold(A, N)) :- universe(A, T), lvl(A, T, X), close(A, T, P), N = qty * (X / P).".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "lag_step");
    let r = common::run(&p, &ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("a lag of a day: {}", e));
    assert!(!r.decisions.is_empty());
    let zero = vec![("d".to_string(), Lit::Duration(Duration { months: 0, days: 0, nanos: 0 }))];
    let mut cfg = ExecConfig::from_program(&p);
    cfg.param_overrides = zero.clone();
    match common::run(&p, &ds, cfg) {
        Err(RunError::Request(m)) => assert!(m.contains("may not change whether it is zero"), "{}", m),
        other => panic!("as written: {}", outcome(other)),
    }
    let pointed = p.at_point(&zero);
    match common::run(&pointed, &ds, ExecConfig::from_program(&pointed)) {
        Err(RunError::Request(m)) => assert!(m.contains("depends on itself at the same bar") && m.contains("lvl"), "{}", m),
        other => panic!("at the override's point: {}", outcome(other)),
    }
}
