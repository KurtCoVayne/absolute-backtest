//! A relation that reads itself at an earlier bar, first asked for far from
//! its first rows (ERRATA E-194). The kernel derives a relation at a bar by
//! calling it at the bars its rules read, so a level an entity carries from
//! its previous row is derived down a chain of calls, one inside another,
//! from the bar asked for to the latest bar already derived. A run that
//! decides every bar never goes deeper than a bar or two. A run that opens
//! late over a long history asks first at its window's first bar: with
//! sixty thousand minute bars behind it the chain was sixty thousand calls
//! deep, and the process died of a stack overflow (the kernel thread's
//! 512 MB hold about 82,800 levels: a post's one-month check of an ADX on
//! thirty-minute bars kept since 2010, Dec 10, 2026). Past
//! `eval::CHAIN_DEPTH` calls the chain is derived forward instead
//! (`Kernel::extend_chain`), and the run decides what the run over the
//! whole history decides from its window on.

#![allow(clippy::result_large_err)]

use abt_kernel::check::Program;
use abt_kernel::data::synthetic_minute;
use abt_kernel::kernel::{replay, Dataset, ExecConfig, Replay, RunError, RunResult, SimExecutor};
use abt_tests as common;

/// 160 days of 390 minute bars: 62,400 bars a name.
const DAYS: usize = 160;
const PER_DAY: usize = 390;

/// The stack a run is given here: a quarter of a kernel thread's. A chain
/// derived down the 62,000 bars takes over 300 MB (5 KB a level at the
/// least); `CHAIN_DEPTH` levels take under 40 MB.
const STACK: usize = 128 << 20;

/// A level each name carries from its previous row, and a holding that is a
/// function of it at every bar: the decision at a bar is the level's value
/// there, whatever the book.
fn carried(name: &str, rules: &str) -> String {
    common::StrategyParts {
        name: name.into(),
        needs: "need bars @1m   need listing".into(),
        params: "    qty : Quantity<Shares> = 10 shares\n    a : Scalar = 0.01".into(),
        rules: rules.into(),
        decides: "    decide(T, hold(A, N)) :- universe(A, T), lvl(A, T, X), close(A, T, P), N = qty * (X / P).".into(),
        ..Default::default()
    }
    .render()
}

/// The level by a rule that reads its own head at the entity's previous row
/// (the library's `ewm`, `cumsum` and `cumprod` are written so).
fn direct() -> String {
    carried(
        "carried_level",
        "    rel lvl(A: Equity, @T, X: Price<USD>)\n    lvl(A, T, X) :- first_row(A, T), close(A, T, X).\n    lvl(A, T, X) :- prev_row(A, T, T0), lvl(A, T0, X0), close(A, T, P), X = (1 - a) * X0 + a * P.",
    )
}

/// The same level through a second relation: `lvl` reads `other` at the
/// previous row and `other` reads `lvl` there. Neither rule reads its own
/// head (WF-4 asks that every step of such a cycle be strictly earlier),
/// and the chain is as long.
fn through() -> String {
    carried(
        "carried_through",
        "    rel other(A: Equity, @T, X: Price<USD>)\n    rel lvl(A: Equity, @T, X: Price<USD>)\n    other(A, T, X) :- first_row(A, T), close(A, T, X).\n    other(A, T, X) :- prev_row(A, T, T0), lvl(A, T0, X0), close(A, T, P), X = (1 - a) * X0 + a * P.\n    lvl(A, T, X) :- first_row(A, T), close(A, T, X).\n    lvl(A, T, X) :- prev_row(A, T, T0), other(A, T0, X0), close(A, T, P), X = (1 - a) * X0 + a * P.",
    )
}

/// A run over a data service holding `ds`, on a thread of `STACK` bytes.
fn replayed(p: &Program, ds: &Dataset, cfg: ExecConfig) -> Result<RunResult, RunError> {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(s, || {
                let client = common::client(p, ds);
                let mut exec = SimExecutor::new(cfg.clone());
                replay(p, None, &client, cfg, &mut exec, &Replay::default(), &mut |_| {}).map(|(r, _)| r)
            })
            .expect("a thread for the run")
            .join()
            .expect("the run's thread")
    })
}

/// The decisions of a run from the bar `from` on.
fn decided_from(r: &RunResult, from: i64) -> serde_json::Value {
    serde_json::to_value(r.decisions.iter().filter(|d| d.t >= from).collect::<Vec<_>>()).expect("decisions serialise")
}

/// The decisions of the run over the whole history from fifty bars before
/// its end on, and of the runs that open there under each `(threads, block
/// evaluator)` of `evaluators`: equal, a decision a name a bar.
fn opened_late_decides_as_the_whole_history(days: usize, evaluators: &[(usize, bool)]) {
    let ds = synthetic_minute(&["AAA", "BBB"], (2023, 1, 3), days, PER_DAY, 11);
    for (name, src) in [("carried_level", direct()), ("carried_through", through())] {
        let p = common::program(&src, name);
        let mut cfg = ExecConfig::frictionless();
        cfg.threads = 1;
        let whole = replayed(&p, &ds, cfg).unwrap_or_else(|e| panic!("{}: the whole history: {}", name, e));
        let n = whole.bars.len();
        assert_eq!(n, days * PER_DAY, "{}: the bars decided", name);
        let start = whole.bars[n - 50];
        let wanted = decided_from(&whole, start);
        assert_eq!(wanted.as_array().map(|a| a.len()), Some(100), "{}: a decision a name a bar", name);
        for &(threads, block) in evaluators {
            let mut cfg = ExecConfig::frictionless();
            cfg.start = Some(start);
            cfg.threads = threads;
            cfg.parallel_min_rows = 1;
            cfg.block_eval = block;
            cfg.block_identity = block;
            let late = replayed(&p, &ds, cfg).unwrap_or_else(|e| panic!("{}: opened late, {} thread(s): {}", name, threads, e));
            assert_eq!(late.bars.first().copied(), Some(start), "{}: the late run's first bar", name);
            assert_eq!(decided_from(&late, start), wanted, "{}: opened late, {} thread(s), block evaluator {}", name, threads, block);
        }
    }
}

/// A run that opens fifty bars before the end of 62,400 minute bars asks
/// for the level there first, with nothing of it derived: it ends (it
/// overflowed its stack), and decides from its first bar on what the run
/// over the whole history decides, under the set evaluator and the block
/// evaluator, for a rule that reads its own head and for a chain through a
/// second relation.
#[test]
fn a_chain_first_asked_far_from_its_first_rows_is_derived_forward() {
    opened_late_decides_as_the_whole_history(DAYS, &[(1, false), (1, true)]);
}

/// The same on four threads, over thirteen days (5,070 bars, more than
/// `CHAIN_DEPTH`): a worker counts the derivations on its own stack and
/// extends a chain it is the first to ask for, into its overlay. The chain
/// is short because a step cut across the workers brings each of them the
/// calendars' labels, every one compared: sixty thousand of them at each of
/// sixty thousand derivations is minutes, whatever is derived.
#[test]
fn a_chain_past_the_depth_is_derived_forward_across_the_workers() {
    opened_late_decides_as_the_whole_history(13, &[(4, false), (4, true)]);
}
