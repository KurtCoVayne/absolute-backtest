//! Splits in the reports and in the language's library (ERRATA E-217,
//! E-218). Equities are stored as traded and the executor applies a split
//! to the book without a fill. The query layer built a position from the
//! fills alone, so a trade held across a split never closed; the bars
//! library compares a bar with the previous close as traded, so its true
//! range is the price's fall at a split; the state library carried a
//! pre-split price past the split, and lost the entry price and the high
//! at an addition or a partial sale.

#![allow(clippy::result_large_err)]

use abt_kernel::check::Program;
use abt_kernel::data::synthetic_daily;
use abt_kernel::kernel::time::parse_timestamp;
use abt_kernel::kernel::{Dataset, ExecConfig, Kernel, Value};
use abt_query::metrics::{convention_metrics, trade_metrics};
use abt_tests as common;
use abt_tests::StrategyParts;

// ---- E-217: the round trips of a run with a split ----

/// E-217 on a stored run. Two names of the synthetic daily market over 400
/// days, 100 shares of each bought at their first bar and the position
/// closed (`hold(A, 0)`) at their 301st; the second name splits 2:1 at bar
/// 160, so it is sold as 200 shares. The book ends flat and its fills are
/// E1 +100 and -100, E2 +100 and -200: two trades, each the cash its fills
/// moved, net of their commissions (the split pays no fraction). The fills
/// alone sum to -100 shares of E2, so the reports counted one trade.
#[test]
fn a_name_held_across_a_split_closes_its_trade_in_the_stored_run() {
    let src = StrategyParts {
        name: "split_hold".into(),
        needs: "need bars @1d   need actions, listing".into(),
        uses: "calendar, book".into(),
        params: "    q : Quantity<Shares> = 100 shares".into(),
        decides: "    decide(T, hold(A, q)) :- row_number(A, T, K), K = 0.\n    decide(T, hold(A, 0)) :- held(A, T, _), row_number(A, T, K), K = 300.".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "split_hold");
    let ds = synthetic_daily(&["AAA", "XYZ"], (2022, 1, 3), 400, 7);
    let (_, run) = common::stored_run(&p, &ds, ExecConfig::from_program(&p)).unwrap();
    assert_eq!(run.position_events.len(), 1, "{:?}", run.position_events);
    let split = &run.position_events[0];
    let e2 = split.instrument;
    assert_eq!((split.kind.as_str(), split.position, split.cash), ("split", 200.0, 0.0));
    let e1 = run.fills.iter().map(|f| f.instrument).find(|i| *i != e2).unwrap();
    let mut want = vec![(e1, 100.0), (e1, -100.0), (e2, 100.0), (e2, -200.0)];
    let mut got: Vec<(Option<u64>, f64)> = run.fills.iter().map(|f| (f.instrument, f.quantity)).collect();
    let key = |x: &(Option<u64>, f64)| (x.0, x.1 < 0.0);
    want.sort_by_key(key);
    got.sort_by_key(key);
    assert_eq!(got, want, "the fills");
    // By hand: each trade is its fills' cash, net of commissions and fees.
    let pnl = |e: Option<u64>| {
        run.fills
            .iter()
            .filter(|f| f.instrument == e)
            .map(|f| -f.quantity * f.price * f.multiplier - f.commission - f.fee)
            .sum::<f64>()
    };
    let (a, b) = (pnl(e1), pnl(e2));
    let (gain, loss): (f64, f64) = ([a, b].iter().filter(|x| **x > 0.0).sum(), -[a, b].iter().filter(|x| **x < 0.0).sum::<f64>());
    eprintln!(
        "E1 trade {:.4}, E2 trade {:.4}, fills {:?}",
        a,
        b,
        run.fills.iter().map(|f| (f.quantity, f.price, f.commission)).collect::<Vec<_>>()
    );
    let m = trade_metrics(&run, 252.0, &|_| true);
    assert_eq!(m.trades, 2, "one trade a name");
    assert_eq!(m.by_entity.len(), 2);
    assert!((m.by_entity.iter().map(|c| c.net_profit).sum::<f64>() - (a + b)).abs() < 1e-6);
    let pf = if loss > 0.0 { gain / loss } else { f64::INFINITY };
    assert!(m.profit_factor == pf || (m.profit_factor - pf).abs() < 1e-9 * pf.abs(), "{} against {}", m.profit_factor, pf);
    let c = convention_metrics(&run, 252.0, false);
    assert_eq!(c.trades, 2);
    // The reading of before: the fills alone leave E2 at -100 shares.
    assert_eq!(run.fills.iter().filter(|f| f.instrument == e2).map(|f| f.quantity).sum::<f64>(), -100.0);
}

// ---- E-218: the bar library across a split ----

/// One name, six bars, a 4:1 split at the fourth. Closes 100, 102, 104,
/// then 26, 27, 28; the high and the low 2 around the close before the
/// split and 0.5 after; the open 1 under the close before and 0.25 after.
fn split_market() -> Dataset {
    let mut ds = Dataset::new();
    let bars = abt_kernel::data::business_days((2024, 1, 8), 6);
    let s = ds.add_security("S", "S", bars[0], None);
    let closes = [100.0, 102.0, 104.0, 26.0, 27.0, 28.0];
    for (i, (t, c)) in bars.iter().zip(closes).enumerate() {
        let (spread, gap) = if i < 3 { (2.0, 1.0) } else { (0.5, 0.25) };
        for (rel, v) in [("open", c - gap), ("high", c + spread), ("low", c - spread), ("close", c), ("volume", 1000.0)] {
            ds.add(rel, vec![Value::Equity(s), Value::Time(*t), Value::Num(v)]);
        }
        ds.add("listed", vec![Value::Equity(s), Value::Time(*t)]);
    }
    ds.add("split", vec![Value::Equity(s), Value::Time(bars[3]), Value::Num(4.0)]);
    ds.derive_tickers();
    ds
}

/// A program observing the bar relations, as traded and across splits.
fn bar_probe() -> Program {
    let rules = [
        "    rel tr(A: Equity, @T, V: Price<USD>, W: Price<USD>)",
        "    tr(A, T, V, W) :- true_range(A, T, V), split_true_range(A, T, W).",
        "    rel gp(A: Equity, @T, G: Scalar, H: Scalar, X: Price<USD>, Y: Price<USD>)",
        "    gp(A, T, G, H, X, Y) :- gap(A, T, G), split_gap(A, T, H), gap_points(A, T, X), split_gap_points(A, T, Y).",
        "    rel pr(A: Equity, @T, R: Scalar, S: Scalar, L: Scalar, M: Scalar)",
        "    pr(A, T, R, S, L, M) :- price_return(A, T, R), split_price_return(A, T, S), log_price_return(A, T, L), split_log_price_return(A, T, M).",
        "    rel atr(A: Equity, @T, V: Price<USD>, W: Price<USD>)",
        "    atr(A, T, V, W) :- mean_rows[3, true_range](A, T, V), split_atr[3](A, T, W).",
        "    rel atr20(A: Equity, @T, V: Price<USD>, W: Price<USD>)",
        "    atr20(A, T, V, W) :- mean_rows[20, true_range](A, T, V), split_atr[20](A, T, W).",
        "    rel adj(A: Equity, @T, O: Price<USD>, H: Price<USD>, L: Price<USD>, C: Price<USD>)",
        "    adj(A, T, O, H, L, C) :- adj_open(A, T, O), adj_high(A, T, H), adj_low(A, T, L), adj_close(A, T, C).",
        "    observe tr",
        "    observe gp",
        "    observe pr",
        "    observe atr",
        "    observe atr20",
        "    observe adj",
    ]
    .join("\n");
    let src = StrategyParts {
        name: "bar_probe".into(),
        needs: "need bars @1d   need actions, listing".into(),
        uses: "calendar, catalog, bars, stat, book".into(),
        params: "    q : Quantity<Shares> = 1 shares".into(),
        rules,
        decides: "    decide(T, trade(A, q)) :- tr(A, T, V, W), V < 0 USD/share, W < 0 USD/share.".into(),
        execution: common::FRICTIONLESS.into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "bar_probe")
}

/// The numbers of `rel`'s tuple for the entity shown as `name` at `t`.
fn nums_at(k: &mut Kernel, rel: &str, t: i64, name: &str) -> Option<Vec<f64>> {
    let tuples = k.query(rel, t, &[]).unwrap();
    let found: Vec<Vec<f64>> = tuples
        .iter()
        .filter(|tu| tu.iter().any(|v| matches!(v, Value::Equity(_)) && k.show(v) == name))
        .map(|tu| tu.iter().filter_map(|v| if let Value::Num(x) = v { Some(*x) } else { None }).collect())
        .collect();
    assert!(found.len() <= 1, "{} holds {} tuples of {} at {}", rel, found.len(), name, t);
    found.into_iter().next()
}

fn nums(k: &mut Kernel, rel: &str, day: &str, name: &str) -> Option<Vec<f64>> {
    nums_at(k, rel, parse_timestamp(day).unwrap(), name)
}

fn near(got: Option<Vec<f64>>, want: &[f64], what: &str) {
    let got = got.unwrap_or_else(|| panic!("{}: no tuple", what));
    assert_eq!(got.len(), want.len(), "{}: {:?}", what, got);
    for (g, w) in got.iter().zip(want) {
        assert!((g - w).abs() <= 1e-12 * w.abs().max(1.0), "{}: {:?}, expected {:?}", what, got, want);
    }
}

/// E-218, by hand on `split_market` (bars 2024-01-08 to 01-15, the split on
/// Thursday 01-11). At the split the previous close 104 is 26 in the bar's
/// shares: the true range is max(26.5 - 25.5, |26.5 - 26|, |25.5 - 26|) = 1
/// where the as-traded one is |25.5 - 104| = 78.5; the gap 25.75 / 26 - 1
/// against 25.75 / 104 - 1; the return 0 against -0.75. The mean of three
/// true ranges at 01-12 reads 01-10's 4 in that bar's shares, 1, then 1
/// and 1.5: 3.5 / 3, where the as-traded mean is (4 + 78.5 + 1.5) / 3 = 28.
/// The adjusted bars at the split are the raw times 4.
#[test]
fn the_bar_relations_across_a_split_read_the_previous_close_in_the_bars_shares() {
    let p = bar_probe();
    let (_, mut k) = common::run_kernel(&p, &split_market(), ExecConfig::from_program(&p)).unwrap();
    near(nums(&mut k, "tr", "2024-01-10", "S"), &[4.0, 4.0], "the true range before the split");
    near(nums(&mut k, "tr", "2024-01-11", "S"), &[78.5, 1.0], "the true range at the split");
    near(nums(&mut k, "tr", "2024-01-12", "S"), &[1.5, 1.5], "the true range after the split");
    near(
        nums(&mut k, "gp", "2024-01-11", "S"),
        &[25.75 / 104.0 - 1.0, 25.75 / 26.0 - 1.0, 25.75 - 104.0, -0.25],
        "the gap at the split",
    );
    near(nums(&mut k, "pr", "2024-01-11", "S"), &[-0.75, 0.0, (0.25f64).ln(), 0.0], "the return at the split");
    near(
        nums(&mut k, "pr", "2024-01-12", "S"),
        &[27.0 / 26.0 - 1.0, 27.0 / 26.0 - 1.0, (27.0f64 / 26.0).ln(), (27.0f64 / 26.0).ln()],
        "the return after",
    );
    near(
        nums(&mut k, "atr", "2024-01-11", "S"),
        &[(4.0 + 4.0 + 78.5) / 3.0, (1.0 + 1.0 + 1.0) / 3.0],
        "the mean of three at the split",
    );
    near(nums(&mut k, "atr", "2024-01-12", "S"), &[28.0, 3.5 / 3.0], "the mean of three after the split");
    near(nums(&mut k, "atr", "2024-01-15", "S"), &[(78.5 + 1.5 + 1.5) / 3.0, 4.0 / 3.0], "the mean of three past the split");
    near(nums(&mut k, "adj", "2024-01-10", "S"), &[103.0, 106.0, 102.0, 104.0], "the adjusted bar before the split");
    near(nums(&mut k, "adj", "2024-01-11", "S"), &[103.0, 106.0, 102.0, 104.0], "the adjusted bar at the split");
}

/// E-218: on a market without a split the relations across splits are the
/// bars library's to the bit, at every bar of every name but the one that
/// splits, and that one's differ only from its split on, for as many rows
/// as a window spans. The synthetic daily market splits its second name
/// 2:1 at bar 160 of 400. Past that span the split name's means agree to
/// 1e-12 and no closer: `mean_rows` under `numerics running` keeps a running
/// window sum, which carries the rounding of the split day's range of 78
/// times the others, where `split_atr`'s terms depend on the bar and are
/// summed afresh.
#[test]
fn without_a_split_the_bar_relations_are_unchanged_to_the_bit() {
    let p = bar_probe();
    let ds = synthetic_daily(&["AAA", "XYZ", "BBB", "SPY"], (2022, 1, 3), 400, 7);
    let (r, mut k) = common::run_kernel(&p, &ds, ExecConfig::from_program(&p)).unwrap();
    let split_bar = r.bars[160];
    let (mut same, mut differ) = (0usize, 0usize);
    for (i, &t) in r.bars.iter().enumerate() {
        for name in ["E1", "E2", "E3", "E4"] {
            for (rel, pairs) in [
                ("tr", vec![(0, 1)]),
                ("gp", vec![(0, 1), (2, 3)]),
                ("pr", vec![(0, 1), (2, 3)]),
                ("atr", vec![(0, 1)]),
                ("atr20", vec![(0, 1)]),
            ] {
                let Some(v) = nums_at(&mut k, rel, t, name) else { continue };
                // The rows a window reaching the split spans.
                let span = match rel {
                    "atr" => 3,
                    "atr20" => 20,
                    _ => 1,
                };
                let touched = name == "E2" && t >= split_bar && i < 160 + span;
                for (a, b) in pairs {
                    if touched {
                        assert!(v[a].to_bits() != v[b].to_bits(), "{} of {} at {}: {:?}", rel, name, i, v);
                        differ += 1;
                    } else if name == "E2" && span > 1 && t >= split_bar {
                        assert!((v[a] - v[b]).abs() <= 1e-12 * v[b].abs(), "{} of {} at bar {}: {:?}", rel, name, i, v);
                    } else {
                        assert_eq!(v[a].to_bits(), v[b].to_bits(), "{} of {} at bar {}: {:?}", rel, name, i, v);
                        same += 1;
                    }
                }
            }
        }
    }
    assert!(same > 4 * 380 * 5 && differ == 1 + 2 + 2 + 3 + 20, "{} the same, {} different", same, differ);
}

// ---- E-218: the state library across a split, an addition and a sale ----

/// One name over twelve bars from 2024-01-08: closes 10, 10, 11, 12, 13,
/// then a 2:1 split at the sixth bar (2024-01-15) and 6.4, 6.3, 6.0, 6.6,
/// 6.8, 7.0, 7.2.
fn state_market() -> Dataset {
    let mut ds = Dataset::new();
    let bars = abt_kernel::data::business_days((2024, 1, 8), 12);
    let x = ds.add_security("X", "X", bars[0], None);
    let closes = [10.0, 10.0, 11.0, 12.0, 13.0, 6.4, 6.3, 6.0, 6.6, 6.8, 7.0, 7.2];
    for (t, c) in bars.iter().zip(closes) {
        common::add_bar(&mut ds, x, *t, c, 1_000_000.0);
    }
    ds.add("split", vec![Value::Equity(x), Value::Time(bars[5]), Value::Num(2.0)]);
    ds.derive_tickers();
    ds
}

/// Buys 100 at the first row, 100 more at the fourth, sells 100 at the
/// eighth, and keeps the library's trailing stop at 8% below the high.
fn state_probe() -> Program {
    let rules = [
        "    rel st(A: Equity, @T, Q: Quantity<Unit>, F: Scalar, P: Price<USD>, H: Price<USD>)",
        "    st(A, T, Q, F, P, H) :- position(A, T, Q), held_split(A, T, F), entry_price(A, T, P), high_since_entry(A, T, H).",
        "    rel opened(A: Equity, @T, Q: Quantity<Unit>, P: Price<USD>, H: Price<USD>)",
        "    opened(A, T, Q, P, H) :- position(A, T, Q), not held_split(A, T, _), entry_price(A, T, P), high_since_entry(A, T, H).",
        "    observe st",
        "    observe opened",
    ]
    .join("\n");
    let src = StrategyParts {
        name: "state_probe".into(),
        needs: "need bars @1d   need actions, listing".into(),
        uses: "calendar, state, book".into(),
        params: "    q : Quantity<Shares> = 100 shares\n    stop : Scalar = 0.08".into(),
        rules,
        decides: [
            "    decide(T, trade(A, q)) :- row_number(A, T, K), K = 0.",
            "    decide(T, trade(A, q)) :- row_number(A, T, K), K = 3.",
            "    decide(T, trade(A, Q)) :- row_number(A, T, K), K = 7, Q = -q.",
            "    decide(T, trade(A, Q)) :- held(A, T, Q0), high_since_entry(A, T, H), close(A, T, P), P < H * (1 - stop), Q = -Q0.",
        ]
        .join("\n"),
        execution: common::FRICTIONLESS.into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "state_probe")
}

/// E-218, by hand on `state_market` with `state_probe`, each order filled at
/// the next bar's close. The position is 100 from 01-09 (bought at 10), 200
/// from 01-12 (100 more at 13), 400 at the split on 01-15, 300 from 01-18
/// (100 sold at 6.6). The entry price is 10, then (10 x 100 + 13 x 100) /
/// 200 = 11.5 at the addition, 5.75 from the split on, and the sale keeps
/// it. The high since entry is the opening fill's 10, then 11, 12, 13 at
/// the addition, 6.5 at the split (13 in the bar's shares, above its close
/// 6.4), held at 6.5 through 6.3 and 6.0, then 6.6 at the sale, 6.8, 7.0,
/// 7.2. The trailing stop (6.5 x 0.92 = 5.98) never fires. Before, the
/// addition reset the high to its fill price and ended the entry price,
/// the split read 6.4 against 13 and sold everything, and a sale while
/// held ended the high.
#[test]
fn the_entry_price_and_the_high_since_entry_are_in_the_bars_shares_through_an_addition_and_a_sale() {
    let p = state_probe();
    let (r, mut k) = common::run_kernel(&p, &state_market(), ExecConfig::from_program(&p)).unwrap();
    let fills: Vec<(i64, f64, f64)> = r.fills.iter().map(|f| (f.t, f.quantity, f.price)).collect();
    let day = |s: &str| parse_timestamp(s).unwrap();
    assert_eq!(
        fills,
        vec![(day("2024-01-09"), 100.0, 10.0), (day("2024-01-12"), 100.0, 13.0), (day("2024-01-18"), -100.0, 6.6)],
        "the fills"
    );
    near(nums(&mut k, "opened", "2024-01-09", "X"), &[100.0, 10.0, 10.0], "opened");
    for (d, want) in [
        ("2024-01-10", [100.0, 1.0, 10.0, 11.0]),
        ("2024-01-11", [100.0, 1.0, 10.0, 12.0]),
        ("2024-01-12", [200.0, 1.0, 11.5, 13.0]),
        ("2024-01-15", [400.0, 2.0, 5.75, 6.5]),
        ("2024-01-16", [400.0, 1.0, 5.75, 6.5]),
        ("2024-01-17", [400.0, 1.0, 5.75, 6.5]),
        ("2024-01-18", [300.0, 1.0, 5.75, 6.6]),
        ("2024-01-19", [300.0, 1.0, 5.75, 6.8]),
        ("2024-01-22", [300.0, 1.0, 5.75, 7.0]),
        ("2024-01-23", [300.0, 1.0, 5.75, 7.2]),
    ] {
        near(nums(&mut k, "st", d, "X"), &want, d);
    }
    assert_eq!(
        r.decisions.len(),
        3,
        "no stop fires: {:?}",
        r.decisions.iter().map(|d| r.describe_decision(&d.decision)).collect::<Vec<_>>()
    );
}

/// E-218: where nothing splits, is added or sold in part, the entry price
/// and the high since entry are the library's of before to the bit: the
/// corpus's trailing stop on the synthetic daily market, its names but the
/// one that splits, beside the rules of before written in the program.
#[test]
fn without_a_split_or_an_addition_the_state_relations_are_unchanged_to_the_bit() {
    let rules = [
        "    rel old_entry(A: Equity, @T, P: Price<USD>)",
        "    old_entry(A, T, P) :- fill(A, T, _, P), prev(T, T0), not in_book(A, T0).",
        "    old_entry(A, T, P) :- in_book(A, T), not fill(A, T, _, _), prev(T, T0), old_entry(A, T0, P).",
        "    rel old_high(A: Equity, @T, H: Price<USD>)",
        "    old_high(A, T, H) :- fill(A, T, Q, P), Q > 0 units, H = P.",
        "    old_high(A, T, H) :- held(A, T, _), not fill(A, T, _, _), prev(T, T0), old_high(A, T0, H0), close(A, T, P), H = greatest(H0, P).",
        "    rel both(A: Equity, @T, P: Price<USD>, P0: Price<USD>, H: Price<USD>, H0: Price<USD>)",
        "    both(A, T, P, P0, H, H0) :- entry_price(A, T, P), old_entry(A, T, P0), high_since_entry(A, T, H), old_high(A, T, H0).",
        "    rel momentum(A: Equity, @T, M: Scalar)",
        "    momentum(A, T, M) :- universe(A, T), lag(T, 3mo, T0), close(A, T, P1), close(A, T0, P0), M = P1 / P0 - 1.",
        "    observe both",
    ]
    .join("\n");
    let src = StrategyParts {
        name: "trail_both".into(),
        needs: "need bars @1d   need actions, listing".into(),
        uses: "calendar, state, book".into(),
        params: "    q : Quantity<Shares> = 100 shares\n    stop : Scalar = 0.08".into(),
        rules,
        decides: "    decide(T, trade(A, q)) :- momentum(A, T, M), M > 0.1, flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), high_since_entry(A, T, H), close(A, T, P), P < H * (1 - stop), Q = -Q0.".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "trail_both");
    let ds = synthetic_daily(&["AAA", "XYZ", "BBB", "SPY", "DDD"], (2022, 1, 3), 400, 11);
    let (r, mut k) = common::run_kernel(&p, &ds, ExecConfig::from_program(&p)).unwrap();
    let mut compared = 0;
    for &t in &r.bars {
        for name in ["E1", "E3", "E4", "E5"] {
            if let Some(v) = nums_at(&mut k, "both", t, name) {
                assert_eq!((v[0].to_bits(), v[2].to_bits()), (v[1].to_bits(), v[3].to_bits()), "{} at {}: {:?}", name, t, v);
                compared += 1;
            }
        }
    }
    assert!(compared > 100, "{} bars held compared", compared);
}
