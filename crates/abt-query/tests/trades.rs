//! E-114: the round trips of a window are the run's that close in it. A
//! reveal's window opening on a held position counted none of the market's
//! trades (its fills were the window's alone, the exit read as an entry),
//! while the position's P&L stayed in the net profit.

use abt_query::metrics::trade_metrics;
use abt_query::run::{BookRow, Fill, Run};

const DAY: i64 = 86_400_000_000_000;

fn fill(seq: u64, day: i64, quantity: f64, price: f64) -> Fill {
    Fill {
        seq,
        t: day * DAY,
        instrument: Some(7),
        quantity,
        price,
        commission: 0.0,
        fee: 0.0,
        slippage: 0.0,
        impact: 0.0,
        participation: 0.0,
        multiplier: 1.0,
    }
}

fn book(day: i64, nav: f64) -> BookRow {
    BookRow {
        t: day * DAY,
        cash: nav,
        nav,
        gross: 0.0,
        net: 0.0,
        leverage: 0.0,
        receivables: 0.0,
        capital: 1000.0,
        margin_initial: 0.0,
        margin_maintenance: 0.0,
        variation: 0.0,
    }
}

#[test]
fn a_trade_open_at_the_boundary_is_the_windows_it_closes_in() {
    // One market: long from day 2 to day 8 (+6), long from day 12 to day 14
    // (-1); the window opens on day 5, the position held.
    let run = Run {
        id: "r".into(),
        book: (0..16).map(|d| book(d, 1000.0 + if d >= 8 { 6.0 } else { 0.0 } - if d >= 14 { 1.0 } else { 0.0 })).collect(),
        fills: vec![fill(1, 2, 1.0, 100.0), fill(2, 8, -1.0, 106.0), fill(3, 12, 1.0, 110.0), fill(4, 14, -1.0, 109.0)],
        ..Run::default()
    };
    let window = trade_metrics(&run, 252.0, &|t| t >= 5 * DAY);
    assert_eq!(window.trades, 2, "both trades close in the window");
    assert_eq!(window.hit_rate, 0.5);
    assert_eq!(window.profit_factor, 6.0);
    let before = trade_metrics(&run, 252.0, &|t| t < 5 * DAY);
    assert_eq!(before.trades, 0, "no trade closes before the window");
    assert_eq!(trade_metrics(&run, 252.0, &|_| true).trades, 2);
}

use abt_query::metrics::convention_metrics;
use abt_query::run::PositionEvent;

fn fill_at(seq: u64, day: i64, quantity: f64, price: f64, commission: f64) -> Fill {
    Fill {
        commission,
        ..fill(seq, day, quantity, price)
    }
}

fn split(seq: u64, day: i64, position: f64, cash: f64) -> PositionEvent {
    PositionEvent {
        seq,
        t: day * DAY,
        kind: "split".into(),
        instrument: Some(7),
        position,
        cash,
    }
}

fn ledger(fills: Vec<Fill>, events: Vec<PositionEvent>) -> Run {
    Run {
        id: "r".into(),
        book: (0..16).map(|d| book(d, 1000.0)).collect(),
        fills,
        position_events: events,
        ..Run::default()
    }
}

/// E-217. A split sets the position without a fill. By hand:
///
/// - day 2, buy 100 at 40, commission 1: flow -4,001, position 100;
/// - day 5, a 4:1 split: position 400, no cash;
/// - day 9, sell 400 at 11, commission 2: flow -4,001 + 4,400 - 2 = 397,
///   position 0: the first trade, +397;
/// - day 10, buy 100 at 12; day 12, sell 100 at 11: the second, -100.
///
/// Two trades, one won: profit factor 397 / 100 = 3.97, hit rate 0.5. The
/// fills alone sum to 100, -300, -200, -300: no trade ever closed.
#[test]
fn a_split_while_held_is_one_trade_closed_by_the_sale_of_the_split_shares() {
    let run = ledger(
        vec![fill_at(1, 2, 100.0, 40.0, 1.0), fill_at(3, 9, -400.0, 11.0, 2.0), fill(4, 10, 100.0, 12.0), fill(5, 12, -100.0, 11.0)],
        vec![split(2, 5, 400.0, 0.0)],
    );
    let m = trade_metrics(&run, 252.0, &|_| true);
    assert_eq!(m.trades, 2);
    assert_eq!(m.hit_rate, 0.5);
    assert!((m.profit_factor - 3.97).abs() < 1e-12, "{}", m.profit_factor);
    assert_eq!(m.by_entity.len(), 1);
    assert!((m.by_entity[0].net_profit - 297.0).abs() < 1e-9, "{}", m.by_entity[0].net_profit);
    // The run summary's round trips are the same.
    let c = convention_metrics(&run, 252.0, false);
    assert_eq!(c.trades, 2);
    assert_eq!(c.win_rate, 0.5);
    assert!((c.profit_factor_trades - 3.97).abs() < 1e-12, "{}", c.profit_factor_trades);
    // The first trade closes in a window from day 9 to day 9 and no other.
    let w = trade_metrics(&run, 252.0, &|t| t == 9 * DAY);
    assert_eq!((w.trades, w.hit_rate), (1, 1.0));
}

/// E-217. A reverse split under whole lots keeps the whole shares and pays
/// the fraction in cash, which belongs to the trade. By hand: buy 300 at 10
/// (flow -3,000); a 1:7 split keeps 42 of 300 / 7 = 42.857 shares and pays
/// 6 / 7 of a share at 70, 60 in cash (flow -2,940); sell 42 at 72 (flow
/// -2,940 + 3,024 = 84). One trade of +84, the position flat.
#[test]
fn a_split_pays_its_fraction_into_the_trade() {
    let run = ledger(vec![fill(1, 2, 300.0, 10.0), fill(3, 8, -42.0, 72.0)], vec![split(2, 5, 42.0, 60.0)]);
    let m = trade_metrics(&run, 252.0, &|_| true);
    assert_eq!(m.trades, 1);
    assert!((m.avg_trade - 84.0).abs() < 1e-9, "{}", m.avg_trade);
    // A split that leaves no whole share closes the trade at its own time.
    let gone = ledger(vec![fill(1, 2, 3.0, 10.0)], vec![split(2, 5, 0.0, 28.5)]);
    let m = trade_metrics(&gone, 252.0, &|t| t == 5 * DAY);
    assert_eq!(m.trades, 1);
    assert!((m.avg_trade + 1.5).abs() < 1e-9, "{}", m.avg_trade);
}

/// E-217. A fill that crosses zero closes the trade with the part of it
/// that reaches zero and opens the next with the rest, its commission
/// shared by quantity. By hand:
///
/// - day 2, buy 100 at 10, commission 1: flow -1,001;
/// - day 4, sell 200 at 12, commission 4: half closes the long, -1,001 +
///   1,200 - 2 = +197; half opens a short, flow 1,200 - 2 = 1,198;
/// - day 6, buy 200 at 13, commission 2: half closes the short, 1,198 -
///   1,300 - 1 = -103; half opens a long, flow -1,300 - 1 = -1,301;
/// - day 8, sell 100 at 12, commission 1: -1,301 + 1,200 - 1 = -102.
///
/// Three trades, +197, -103 and -102, which sum to the fills' -8; profit
/// factor 197 / 205, hit rate 1/3. Read from the fills alone the position
/// went 100, -100, 100, 0: one trade of -8.
#[test]
fn a_reversal_closes_one_trade_and_opens_the_next() {
    let run = ledger(
        vec![
            fill_at(1, 2, 100.0, 10.0, 1.0),
            fill_at(2, 4, -200.0, 12.0, 4.0),
            fill_at(3, 6, 200.0, 13.0, 2.0),
            fill_at(4, 8, -100.0, 12.0, 1.0),
        ],
        vec![],
    );
    let m = trade_metrics(&run, 252.0, &|_| true);
    assert_eq!(m.trades, 3);
    assert!((m.hit_rate - 1.0 / 3.0).abs() < 1e-12);
    assert!((m.profit_factor - 197.0 / 205.0).abs() < 1e-12, "{}", m.profit_factor);
    assert!((m.largest_loss - 103.0).abs() < 1e-9, "{}", m.largest_loss);
    assert!((m.by_entity[0].net_profit + 8.0).abs() < 1e-9, "{}", m.by_entity[0].net_profit);
    let c = convention_metrics(&run, 252.0, false);
    assert_eq!(c.trades, 3);
    // An always-in program that only reverses: every reversal closes one.
    let flips: Vec<Fill> = (0..6)
        .map(|k| {
            fill(
                k + 1,
                2 + k as i64,
                if k == 0 {
                    10.0
                } else if k % 2 == 1 {
                    -20.0
                } else {
                    20.0
                },
                10.0 + k as f64,
            )
        })
        .collect();
    assert_eq!(trade_metrics(&ledger(flips, vec![]), 252.0, &|_| true).trades, 5, "five reversals, the last position open");
}
