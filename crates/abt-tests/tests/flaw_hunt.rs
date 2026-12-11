//! Programs the checker passed and the run answered wrongly, or in words
//! that blamed the wrong thing, found on the engine's synthetic markets
//! (Dec 10, 2026; ERRATA E-195 to E-201): a partial operation reported as
//! an internal error, a row window of no row read as the whole history,
//! `why` and `why not` that denied or affirmed the wrong tuple, an order at
//! a price that is no number, an order of half a share that left no trace,
//! a cost below zero, and a run window that holds no bar.

#![allow(clippy::result_large_err)]

use abt_kernel::check::{check_program, Code};
use abt_kernel::data::synthetic_minute;
use abt_kernel::kernel::time::format_timestamp;
use abt_kernel::kernel::{Dataset, ExecConfig, Replay, RunError};
use abt_kernel::query::{self, Answer, Query};
use abt_tests as common;

/// What a run that should have halted did instead.
fn outcome<T>(r: Result<T, RunError>) -> String {
    match r {
        Ok(_) => "the run ended".into(),
        Err(e) => format!("{:?}", e),
    }
}

/// `go` by two rules, one over a square root, read first by the decision
/// with the name unbound, which then tests two values the later atoms bind.
fn partial_behind(off: &str) -> String {
    common::StrategyParts {
        name: "partial_behind".into(),
        params: format!("    off : Scalar = {} in -5.0..5.0\n    qty : Quantity<Shares> = 10 shares", off),
        rules: "    rel ret(A: Equity, @T, R: Scalar)\n    ret(A, T, R) :- universe(A, T), prev_row(A, T, T0), close(A, T, P), close(A, T0, P0), R = P / P0 - 1.\n    rel q(A: Equity, @T, X: Scalar)\n    q(A, T, X) :- ret(A, T, R), X = R + 1.\n    rel sq(A: Equity, @T, X: Scalar)\n    sq(A, T, X) :- ret(A, T, R), X = sqrt(R + off).\n    rel go(A: Equity, @T)\n    go(A, T) :- q(A, T, X), X > 0.\n    go(A, T) :- sq(A, T, X), X > 0."
            .into(),
        decides: "    decide(T, trade(A, qty)) :- go(A, T), q(A, T, X), close(A, T, P), P * X > 0 USD/share.".into(),
        ..Default::default()
    }
    .render()
}

/// E-195. The square root of a negative return leaves `go`'s second rule
/// stuck, and the decision's instance with it: the atoms after `go(A, T)`
/// mention the name, so they are skipped, and the test of `P * X` read two
/// slots none of them had bound. The run ended on "internal kernel error:
/// variable `P` unbound in rule ...::decide#1". It halts on the partial
/// operation, naming the rule that holds it, under every evaluator; with
/// the root's argument kept positive it runs.
#[test]
fn a_partial_operation_behind_a_skipped_literal_halts_in_its_own_words() {
    let ds = common::markets((2024, 1, 8), &[("AAA", &[10.0, 11.0, 10.0, 12.0, 11.0, 12.0]), ("BBB", &[20.0, 21.0, 22.0, 21.0, 23.0, 24.0])]);
    let p = common::program(&partial_behind("0.0"), "partial_behind");
    for (threads, block) in [(1, false), (1, true), (4, false), (4, true)] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.threads = threads;
        cfg.parallel_min_rows = 1;
        cfg.block_eval = block;
        cfg.block_identity = block;
        match common::run(&p, &ds, cfg) {
            Err(RunError::Arithmetic { rule, .. }) => assert!(rule.contains("sq"), "{} thread(s), block {}: halted in {}", threads, block, rule),
            other => panic!("{} thread(s), block {}: {}", threads, block, outcome(other)),
        }
    }
    let p = common::program(&partial_behind("2.0"), "partial_behind");
    let r = common::run(&p, &ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("the root of a positive number: {}", e));
    assert!(!r.decisions.is_empty(), "the run with a positive argument decides");
}

/// A mean over a row window, written in the rule or taken from the library.
fn windowed(params: &str, rule: &str) -> String {
    common::StrategyParts {
        name: "windowed".into(),
        uses: "calendar, bars, stat, book".into(),
        params: format!("    qty : Quantity<Shares> = 10 shares{}", params),
        rules: format!("    rel m(A: Equity, @T, M: Price<USD>)\n    {}", rule),
        decides: "    decide(T, trade(A, qty)) :- m(A, T, M), close(A, T, P), P > M, flat(A, T).".into(),
        ..Default::default()
    }
    .render()
}

/// E-196. `rows[N]` is the entity's last N rows, the bar's own among them:
/// a window of no row read as every row from the first, so a mean over
/// `rows[0]` was the mean of the whole history. The checker refuses the
/// literal and the parameter's default; `prior_rows[0]`, the empty window
/// before the bar, stays; a window of three rows runs.
#[test]
fn a_row_window_of_no_row_is_refused_by_the_checker() {
    let own = |n: &str| format!("m(A, T, M) :- universe(A, T), M = mean(X) over (T1 in rows[{}], close(A, T1, X)).", n);
    for (what, src) in [("a literal", windowed("", &own("0"))), ("a parameter's default", windowed("\n    w : Count = 0", &own("w")))] {
        let (_, diags) = common::check(&src, "windowed");
        let errors = common::errors(&diags);
        assert!(errors.iter().any(|(c, m)| *c == Code::T && m.contains("is a window of 0 rows")), "{}: {}", what, common::text(&diags));
    }
    let before = windowed("", "m(A, T, M) :- universe(A, T), M = mean(X) over (T1 in prior_rows[0] min 0, close(A, T1, X)).");
    let (_, diags) = common::check(&before, "windowed");
    assert!(
        !common::errors(&diags).iter().any(|(_, m)| m.contains("is a window of")),
        "`prior_rows[0]` is the empty window before the bar: {}",
        common::text(&diags)
    );
    let ds = common::market("AAA", &[10.0, 11.0, 12.0, 11.0, 13.0, 14.0]);
    let p = common::program(&windowed("", &own("3")), "windowed");
    common::run(&p, &ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("a window of three rows: {}", e));
}

/// E-196, where the checker cannot see the count: the library's
/// `mean_rows[N, R]` given 0, and a parameter overridden to 0 for the run.
/// The run is refused before its first bar, in the window's words.
#[test]
fn a_row_window_of_no_row_is_refused_by_the_run() {
    let ds = common::market("AAA", &[10.0, 11.0, 12.0, 11.0, 13.0, 14.0]);
    let library = windowed("", "m(A, T, M) :- mean_rows[0, close](A, T, M).");
    let overridden = windowed("\n    w : Count = 3", "m(A, T, M) :- universe(A, T), M = mean(X) over (T1 in rows[w], close(A, T1, X)).");
    for (what, src, zero) in [("the library's window", library, false), ("an override", overridden, true)] {
        let (p, diags) = common::check(&src, "windowed");
        let Some(p) = p else {
            // The checker saw the count after all: refused there, in the same words.
            assert!(common::text(&diags).contains("is a window of 0 rows"), "{}: {}", what, common::text(&diags));
            continue;
        };
        let mut cfg = ExecConfig::from_program(&p);
        if zero {
            cfg.param_overrides = vec![("w".into(), abt_kernel::ir::Lit::Int(0))];
        }
        match common::run(&p, &ds, cfg) {
            Err(RunError::Request(m)) => assert!(m.contains("is a window of 0 rows") && m.contains("rows["), "{}: {}", what, m),
            other => panic!("{}: {}", what, outcome(other)),
        }
    }
}

/// The answers to queries over the run of a strategy source.
fn asked(src: &str, name: &str, ds: &Dataset, texts: &[String]) -> Vec<Result<Answer, String>> {
    let mut ws = common::base_workspace();
    ws.add_source(src).unwrap_or_else(|e| panic!("parse error at {}: {}", e.span, e.message));
    let (prog, diags) = check_program(&ws, name);
    let prog = prog.unwrap_or_else(|| panic!("{}", common::text(&diags)));
    let queries: Vec<Query> = texts.iter().map(|t| query::parse(t).unwrap_or_else(|e| panic!("{}: {}", t, e))).collect();
    let prepared = query::prepare(&ws, &prog.strategy, &prog, &queries).unwrap_or_else(|e| panic!("{}", e));
    let p = &prepared.program;
    let client = common::client(p, ds);
    let (_, answers) = abt_kernel::kernel::run_keeping(p, None, &client, ExecConfig::from_program(p), &Replay::default(), |r, k| {
        let cx = query::Context {
            prog: p,
            result: r,
            prepared: &prepared,
            plan: None,
            out: None,
        };
        Ok(queries.iter().enumerate().map(|(i, q)| query::answer(k, &cx, i, q).map_err(|e| e.to_string())).collect::<Vec<_>>())
    })
    .unwrap_or_else(|e| panic!("{}", e));
    answers
}

fn text_of(a: &Result<Answer, String>) -> String {
    a.as_ref().map(|a| a.text.clone()).unwrap_or_else(|e| panic!("{}", e))
}

/// E-197. `why not` judges a relation's rules for the name at the bar: a
/// rule that fired said "the tuple is present" whatever value the question
/// named. With a weight of 0.1 held, `why not w("AAA", bar, 0.7)` says the
/// name has a tuple and which, the weight written as it is held, in other
/// digits or as a variable is the tuple, present.
#[test]
fn why_not_compares_the_values_it_is_asked_about() {
    let src = common::StrategyParts {
        name: "weights".into(),
        params: "    wt : Scalar = 0.1".into(),
        rules: "    rel up(A: Equity, @T)\n    up(A, T) :- close(A, T, P), prev_row(A, T, T0), close(A, T0, P0), P > P0.\n    rel w(A: Equity, @T, W: Scalar)\n    w(A, T, W) :- up(A, T), W = wt."
            .into(),
        decides: "    decide(T, hold(A, W)) :- w(A, T, W).".into(),
        ..Default::default()
    }
    .render();
    let ds = common::market("AAA", &[10.0, 11.0, 12.0, 11.0, 13.0]);
    let texts: Vec<String> = ["0.7", "0.1", "0.10", "W"].iter().map(|v| format!("why not w(\"AAA\", 2024-01-09, {})", v)).collect();
    let answers = asked(&src, "weights", &ds, &texts);
    let other = text_of(&answers[0]);
    assert!(other.contains("not the one asked about") && other.contains("w(AAA, 2024-01-09, 0.1)"), "{}", other);
    assert!(!other.contains("the tuple is present"), "{}", other);
    for (a, t) in answers[1..].iter().zip(&texts[1..]) {
        let text = text_of(a);
        assert!(text.contains("the tuple is present"), "{}: {}", t, text);
    }
}

/// A level each name carries from its previous row, on minute bars.
fn minute_level() -> String {
    common::StrategyParts {
        name: "minute_level".into(),
        needs: "need bars @1m   need listing".into(),
        params: "    qty : Quantity<Shares> = 10 shares\n    a : Scalar = 0.01".into(),
        rules: "    rel lvl(A: Equity, @T, X: Price<USD>)\n    lvl(A, T, X) :- first_row(A, T), close(A, T, X).\n    lvl(A, T, X) :- prev_row(A, T, T0), lvl(A, T0, X0), close(A, T, P), X = (1 - a) * X0 + a * P.".into(),
        decides: "    decide(T, hold(A, N)) :- universe(A, T), lvl(A, T, X), close(A, T, P), N = qty * (X / P).".into(),
        ..Default::default()
    }
    .render()
}

/// E-197. On minute bars `why` was given a tuple a `?` query lists and
/// answered that there was none, when the time came without its seconds
/// (arguments were compared as texts); and failed on the universe's own
/// derivation with "`listed(AAA, _)@_`: `_` is not a timestamp" (the
/// listing is read at a label of its own calendar, which the rule binds to
/// no variable). Both are derivations now: the tuple, its rule, and the
/// listing as a leaf that says where to ask for it.
#[test]
fn why_finds_a_tuple_at_a_time_written_without_seconds_and_past_another_calendars_label() {
    let ds = synthetic_minute(&["AAA"], (2023, 1, 3), 2, 30, 11);
    let src = minute_level();
    let p = common::program(&src, "minute_level");
    let bars = common::run(&p, &ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("{}", e)).bars;
    let full = format_timestamp(bars[3]);
    let short = full.strip_suffix(":00").unwrap_or_else(|| panic!("{} has seconds", full)).to_string();
    let texts = vec![format!("why universe(AAA, {})", short), format!("why universe(AAA, {})", full), format!("why lvl(AAA, {}, _)", short)];
    let answers = asked(&src, "minute_level", &ds, &texts);
    for (a, t) in answers.iter().zip(&texts) {
        let text = text_of(a);
        assert!(!text.contains("no such tuple") && !text.contains("is not a timestamp"), "{}: {}", t, text);
        assert!(text.contains(&full), "{}: the tuple is named at its bar: {}", t, text);
        assert!(text.contains("::"), "{}: the rule that derived it: {}", t, text);
    }
}

/// E-197. `trace R at T = TIME`, the form `?` takes, was "not a time" in
/// words that listed the form it was written in.
#[test]
fn trace_takes_its_bar_as_the_ask_form_writes_it() {
    let at = common::day("2024-01-02T10:00:00");
    for text in ["trace decide at 2024-01-02T10:00", "trace decide at T = 2024-01-02T10:00", "trace decide at T=2024-01-02T10:00"] {
        assert_eq!(
            query::parse(text).unwrap_or_else(|e| panic!("{}: {}", text, e)),
            Query::Trace { relation: "decide".into(), at },
            "{}",
            text
        );
    }
    assert!(query::parse("trace decide at T = someday").is_err());
}

/// E-198. A limit at a price that is no number (an infinity less itself)
/// is judged against no bar: the order rested and expired, bar after bar,
/// and the run said nothing. It halts on the decision, as on an amount
/// that is no number.
#[test]
fn an_order_at_a_price_that_is_no_number_halts_the_run() {
    let src = common::StrategyParts {
        name: "no_price".into(),
        params: "    big : Scalar = 1.5e308 in 0.0..1.7e308\n    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel q(A: Equity, @T, X: Scalar)\n    q(A, T, X) :- universe(A, T), close(A, T, P), X = (P / P + 2) * big.".into(),
        decides: "    decide(T, trade(A, qty, limit(Px))) :- q(A, T, X), flat(A, T), Px = (X - X) * 1 USD/share.".into(),
        ..Default::default()
    }
    .render();
    let ds = common::market("AAA", &[10.0, 11.0, 12.0, 11.0]);
    let p = common::program(&src, "no_price");
    match common::run(&p, &ds, ExecConfig::from_program(&p)) {
        Err(RunError::BadDecision { message, .. }) => assert!(message.contains("price is not a finite number"), "{}", message),
        other => panic!("{}", outcome(other)),
    }
}

/// A trade of `qty` shares on every rise while flat.
fn rises(name: &str, qty: &str, execution: &str) -> String {
    common::StrategyParts {
        name: name.into(),
        params: format!("    qty : Quantity<Shares> = {}", qty),
        rules: "    rel up(A: Equity, @T)\n    up(A, T) :- close(A, T, P), prev_row(A, T, T0), close(A, T0, P0), P > P0.".into(),
        decides: "    decide(T, trade(A, qty)) :- up(A, T), flat(A, T).".into(),
        execution: execution.into(),
        ..Default::default()
    }
    .render()
}

/// E-200. With whole lots a trade of half a share is an order of no share.
/// It was recorded as a target already held: the run showed its decisions,
/// no fill and no reason. Each is dropped, with the reason; a trade of ten
/// shares fills.
#[test]
fn a_trade_of_less_than_a_lot_is_dropped_with_its_reason() {
    let ds = common::market("AAA", &[10.0, 11.0, 12.0, 13.0, 14.0]);
    let p = common::program(&rises("rises", "0.5 shares", "equity_default"), "rises");
    let r = common::run(&p, &ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("{}", e));
    assert!(r.fills.is_empty(), "half a share fills nothing");
    let said = r.dropped.iter().filter(|(_, _, why)| why.contains("rounds to no whole share")).count();
    assert!(
        said >= 3,
        "each order of half a share is dropped with its reason: {:?}",
        r.dropped.iter().map(|d| &d.2).collect::<Vec<_>>()
    );
    let p = common::program(&rises("rises", "10 shares", "equity_default"), "rises");
    let r = common::run(&p, &ds, ExecConfig::from_program(&p)).unwrap_or_else(|e| panic!("{}", e));
    assert!(!r.fills.is_empty(), "ten shares fill");
    assert!(!r.dropped.iter().any(|(_, _, why)| why.contains("rounds to no whole share")));
}

/// E-199. Slippage and impact are what an order loses to the market: a
/// negative one moved every fill in the order's favour and the run booked
/// the gain as a cost below zero. The checker refuses both; a slippage
/// above zero checks.
#[test]
fn a_cost_below_zero_is_refused_by_the_checker() {
    for field in ["slippage vol -1 over 20 bars", "impact sqrt -0.1 over 20 days adv"] {
        let (_, diags) = common::check(&rises("rises", "100 shares", &format!("equity_default with {{ {} }}", field)), "rises");
        assert!(
            common::errors(&diags).iter().any(|(c, m)| *c == Code::P && m.contains("is not a cost")),
            "{}: {}",
            field,
            common::text(&diags)
        );
    }
    common::program(&rises("rises", "100 shares", "equity_default with { slippage vol 0.5 over 20 bars }"), "rises");
}

/// E-201. A run whose window ends before it starts, or lies outside the
/// data's bars, ended on "the data has no bars on the decision calendar".
/// It is refused in the window's words, with the bars the data has.
#[test]
fn a_window_that_holds_no_bar_is_named_with_the_bars_the_data_has() {
    let ds = common::market("AAA", &[10.0, 11.0, 12.0, 13.0, 14.0]);
    let p = common::program(&rises("rises", "10 shares", "equity_default"), "rises");
    let mut cfg = ExecConfig::from_program(&p);
    cfg.start = Some(common::day("2024-03-01"));
    cfg.end = Some(common::day("2024-02-01"));
    match common::run(&p, &ds, cfg) {
        Err(RunError::Request(m)) => assert!(m.contains("ends before it starts") && m.contains("2024-03-01") && m.contains("2024-02-01"), "{}", m),
        other => panic!("a reversed window: {}", outcome(other)),
    }
    for (start, end) in [(Some("2025-01-01"), None), (None, Some("2023-01-01")), (Some("2025-01-01"), Some("2025-06-01"))] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.start = start.map(common::day);
        cfg.end = end.map(common::day);
        match common::run(&p, &ds, cfg) {
            Err(RunError::Request(m)) => assert!(m.contains("holds no bar of the decision calendar") && m.contains("2024-01-08") && m.contains("2024-01-12"), "{}", m),
            other => panic!("a window outside the data ({:?}, {:?}): {}", start, end, outcome(other)),
        }
    }
    let mut cfg = ExecConfig::from_program(&p);
    cfg.start = Some(common::day("2024-01-09"));
    cfg.end = Some(common::day("2024-01-11"));
    let r = common::run(&p, &ds, cfg).unwrap_or_else(|e| panic!("a window inside the data: {}", e));
    assert_eq!(r.bars.len(), 3);
}
