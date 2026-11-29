//! A run's report periods under a mask (ERRATA E-185, E-186), on runs
//! built by hand. A bar on a day the report calendar lacks belongs to the
//! next day it has, and after its last day to the last, whatever the run's
//! span, so the periods' P&L is the NAV's change and a run cut short has
//! the longer run's periods over its bars; a calendar without a day is the
//! UTC days, said (E-186). On the decision calendar the periods are the
//! bars and the curve is `masked_curve`'s, to the bit; by day, a mask's
//! boundary inside a day leaves that day once on each side with the bars
//! that side keeps, no bar's P&L is lost or counted twice, and the
//! drawdown on the base and MAR are `abt run`'s additive figures (E-185).

use std::collections::BTreeMap;

use abt_query::metrics::{convention_metrics_on, masked_curve, period_curve, period_fallback, period_returns_on, periods_kept, return_metrics, trade_metrics};
use abt_query::run::{BookRow, Run};
use abt_query::time::parse_timestamp;

fn t(s: &str) -> i64 {
    parse_timestamp(s).unwrap_or_else(|| panic!("`{}` is not a time", s))
}

fn close(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol * b.abs().max(1.0)
}

fn bar(t: i64, nav: f64) -> BookRow {
    BookRow {
        t,
        cash: nav,
        nav,
        gross: 0.0,
        net: 0.0,
        leverage: 0.0,
        receivables: 0.0,
        capital: 100.0,
        margin_initial: 0.0,
        margin_maintenance: 0.0,
        variation: 0.0,
    }
}

/// A run of `bars` (time, NAV) on a fixed base of 100 or compounding, its
/// report per decision bar or per day, with the days of a sessions
/// calendar as the kernel writes them (`period_days`, E-58).
fn run(bars: &[(&str, f64)], fixed: bool, by_day: bool, days: Option<&[&str]>) -> Run {
    let mut report: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    report.insert("periods_per_year".into(), serde_json::json!(252.0));
    report.insert("period_by_day".into(), serde_json::json!(by_day));
    if fixed {
        report.insert("base_capital".into(), serde_json::json!(100.0));
    }
    if let Some(d) = days {
        report.insert("period_days".into(), serde_json::json!(d.iter().map(|s| t(s)).collect::<Vec<i64>>()));
    }
    Run {
        id: "by hand".into(),
        book: bars.iter().map(|(s, nav)| bar(t(s), *nav)).collect(),
        report,
        ..Run::default()
    }
}

fn pnl(rows: &[(i64, f64, f64)]) -> f64 {
    rows.iter().map(|(_, _, p)| p).sum()
}

fn days_pnl(rows: &[(i64, f64, f64)]) -> Vec<(i64, f64)> {
    rows.iter().map(|(d, _, p)| (*d, *p)).collect()
}

fn bits(c: Vec<(i64, f64)>) -> Vec<(i64, u64)> {
    c.into_iter().map(|(x, v)| (x, v.to_bits())).collect()
}

#[test]
fn a_run_cut_short_has_the_periods_the_longer_run_has_over_its_bars() {
    // A sessions calendar of Thursday the 4th, Friday the 5th, Monday the
    // 8th and Tuesday the 9th; a run cut on Sunday evening (a hold-out's or
    // a fold's end), and the same bars carried to Tuesday. Sunday's bar is
    // Monday's session's in both: the cut run's last period is Monday with
    // Sunday's P&L alone, and Friday's period is the same in both.
    let longer = [
        ("2024-01-04T15:00:00", 100.0),
        ("2024-01-05T15:00:00", 101.0),
        ("2024-01-07T23:00:00", 104.0),
        ("2024-01-08T15:00:00", 106.0),
        ("2024-01-09T15:00:00", 105.0),
    ];
    let days = ["2024-01-04", "2024-01-05", "2024-01-08", "2024-01-09"];
    let end = t(longer[2].0);
    for fixed in [true, false] {
        let cut = run(&longer[..3], fixed, true, Some(&days));
        let whole = run(&longer, fixed, true, Some(&days));
        let rows = period_returns_on(&cut, true, cut.periods().1.as_ref());
        assert_eq!(days_pnl(&rows), vec![(t(days[0]), 0.0), (t(days[1]), 1.0), (t(days[2]), 3.0)], "fixed {}", fixed);
        assert_eq!(rows, periods_kept(&whole, &|x| x <= end), "fixed {}: the cut run is the longer run over its bars", fixed);
        assert_eq!(bits(period_curve(&cut, &|_| true)), bits(period_curve(&whole, &|x| x <= end)), "fixed {}: the curve", fixed);
        let all = period_returns_on(&whole, true, whole.periods().1.as_ref());
        assert_eq!(all[..2], rows[..2], "fixed {}: the days before the cut's last do not move", fixed);
        assert_eq!(days_pnl(&all[2..]), vec![(t(days[2]), 3.0 + 2.0), (t(days[3]), -1.0)], "fixed {}", fixed);
    }
}

#[test]
fn a_sessions_calendar_without_a_day_is_the_utc_days_and_says_so() {
    let bars = [
        ("2024-01-05T15:00:00", 100.0),
        ("2024-01-05T16:00:00", 101.0),
        ("2024-01-07T23:00:00", 103.0),
        ("2024-01-08T15:00:00", 102.0),
    ];
    // A root the binding holds no session of: the kernel writes no day.
    let empty = run(&bars, true, true, Some(&[]));
    let utc = run(&bars, true, true, None);
    assert!(empty.periods().1.is_some_and(|d| d.is_empty()));
    let rows = periods_kept(&empty, &|_| true);
    assert_eq!(days_pnl(&rows), vec![(t("2024-01-05"), 1.0), (t("2024-01-07"), 2.0), (t("2024-01-08"), -1.0)]);
    assert_eq!(rows, periods_kept(&utc, &|_| true), "the UTC days");
    assert_eq!(bits(period_curve(&empty, &|_| true)), bits(period_curve(&utc, &|_| true)));
    let cal = empty.periods().1.unwrap();
    let m = convention_metrics_on(&empty, 252.0, true, Some(&cal));
    assert_eq!(m.periods, 3);
    assert!(close(m.total_pnl, 2.0, 1e-12), "the periods' P&L is {}, the NAV's change 2", m.total_pnl);
    let tm = trade_metrics(&empty, 252.0, &|_| true);
    assert!(close(tm.annual_return, 2.0 / 3.0 / 100.0 * 252.0, 1e-12), "{}", tm.annual_return);
    assert!(period_fallback(&empty).is_some_and(|n| n.contains("no day")), "abt run and a plan say so");
    assert!(period_fallback(&utc).is_none());
    // A calendar whose days are all outside the run's span: every bar is the
    // next day's, and after the calendar's last day the last's.
    let after = run(&bars, true, true, Some(&["2023-12-01", "2024-02-01"]));
    assert_eq!(days_pnl(&periods_kept(&after, &|_| true)), vec![(t("2024-02-01"), 2.0)]);
    let before = run(&bars, true, true, Some(&["2023-12-01"]));
    assert_eq!(days_pnl(&periods_kept(&before, &|_| true)), vec![(t("2023-12-01"), 2.0)]);
    assert!(period_fallback(&after).is_none() && period_fallback(&before).is_none());
}

#[test]
fn on_a_fixed_base_the_drawdown_and_mar_are_abt_runs_additive_figures() {
    // Four days on a fixed base of 100: a fall of 10 inside the first that
    // its close recovers, then +1, -3 and +1.5 from day to day.
    let bars = [
        ("2024-01-08T10:00:00", 100.0),
        ("2024-01-08T12:00:00", 90.0),
        ("2024-01-08T16:00:00", 101.0),
        ("2024-01-09T16:00:00", 102.0),
        ("2024-01-10T16:00:00", 99.0),
        ("2024-01-11T16:00:00", 100.5),
    ];
    for days in [None, Some(&["2024-01-08", "2024-01-09", "2024-01-10", "2024-01-11"][..])] {
        let r = run(&bars, true, true, days);
        let cal = r.periods().1;
        let cm = convention_metrics_on(&r, 252.0, true, cal.as_ref());
        let m = trade_metrics(&r, 252.0, &|_| true);
        assert!(close(cm.max_drawdown_additive, 0.03, 1e-12), "{:?}: {}", days, cm.max_drawdown_additive);
        assert!(close(m.max_drawdown_base, cm.max_drawdown_additive, 1e-12), "{:?}: {}", days, m.max_drawdown_base);
        assert!(
            close(m.annual_return, cm.annual_return, 1e-12) && close(m.annual_return, 0.315, 1e-12),
            "{:?}: {}",
            days,
            m.annual_return
        );
        assert!(close(m.mar, cm.annual_return / cm.max_drawdown_additive, 1e-12) && close(m.mar, 10.5, 1e-9), "{:?}: {}", days, m.mar);
        // The day curve's compounded drawdown does not see the fall inside
        // the first day either.
        assert!(close(return_metrics(&period_curve(&r, &|_| true), 252.0).max_drawdown, 0.03, 1e-12), "{:?}", days);
    }
    // Per bar the fall inside the day is a period's.
    let bars_run = run(&bars, true, false, None);
    assert!(close(trade_metrics(&bars_run, 252.0, &|_| true).max_drawdown_base, 0.10, 1e-12));
}

#[test]
fn a_bar_on_a_day_off_the_report_calendar_counts_in_the_next_day_on_it() {
    // A fixed base of 100 reported on a sessions calendar of Friday the 5th,
    // Saturday the 6th (a session with no bar), Monday the 8th and Tuesday
    // the 9th. Sunday evening's bar is Monday's session's, and Wednesday's,
    // after the calendar's last day, the last day's.
    let bars = [
        ("2024-01-05T15:00:00", 100.0),
        ("2024-01-05T16:00:00", 101.0),
        ("2024-01-07T23:00:00", 103.0),
        ("2024-01-08T15:00:00", 102.0),
        ("2024-01-09T15:00:00", 105.0),
        ("2024-01-10T15:00:00", 104.0),
    ];
    let days = ["2024-01-05", "2024-01-06", "2024-01-08", "2024-01-09"];
    let r = run(&bars, true, true, Some(&days));
    let cal = r.periods().1.expect("the calendar's days");
    let rows = period_returns_on(&r, true, Some(&cal));
    let got: Vec<(i64, f64)> = rows.iter().map(|(d, _, p)| (*d, *p)).collect();
    assert_eq!(got, vec![(t(days[0]), 1.0), (t(days[1]), 0.0), (t(days[2]), 2.0 - 1.0), (t(days[3]), 3.0 - 1.0)], "the days' P&L");
    for ((_, x, _), want) in rows.iter().zip([0.01, 0.0, 0.01, 0.02]) {
        assert!(close(*x, want, 1e-12), "{} against {}", x, want);
    }
    // Every bar's P&L is in a period: the periods' total is the NAV's change,
    // in `abt run`'s figures as in a plan's.
    let m = convention_metrics_on(&r, 252.0, true, Some(&cal));
    assert_eq!(m.periods, 4);
    assert!(close(m.total_pnl, 4.0, 1e-12), "the periods' P&L is {}, the NAV's change 4", m.total_pnl);
    assert_eq!(periods_kept(&r, &|_| true), rows, "the plan's periods are abt run's");
    let curve = period_curve(&r, &|_| true);
    assert_eq!(curve.len(), 5, "the first bar, then a point a day");
    assert!(close(curve[4].1 / curve[0].1, 1.01 * 1.0 * 1.01 * 1.02, 1e-12));
    // The same bars on a calendar that has every day they are on: each its own day.
    let every = ["2024-01-05", "2024-01-07", "2024-01-08", "2024-01-09", "2024-01-10"];
    let all = run(&bars, true, true, Some(&every));
    let rows = periods_kept(&all, &|_| true);
    assert_eq!(rows.iter().map(|(_, _, p)| *p).collect::<Vec<f64>>(), vec![1.0, 2.0, -1.0, 3.0, -1.0]);
}

#[test]
fn on_the_decision_calendar_a_runs_periods_are_its_bars_to_the_bit() {
    let bars = [
        ("2024-01-08T10:00:00", 100.0),
        ("2024-01-08T12:00:00", 101.5),
        ("2024-01-08T14:00:00", 99.25),
        ("2024-01-09T10:00:00", 103.0),
        ("2024-01-09T12:00:00", 102.0),
        ("2024-01-10T10:00:00", 104.75),
        ("2024-01-10T12:00:00", 104.0),
    ];
    let edge = t("2024-01-09T11:00:00");
    let masks: [&dyn Fn(i64) -> bool; 5] = [
        &|_| true,
        &|x| x < edge,
        &|x| x >= edge,
        &|x| !(t("2024-01-08T13:00:00")..t("2024-01-09T13:00:00")).contains(&x),
        &|_| false,
    ];
    for fixed in [true, false] {
        let r = run(&bars, fixed, false, None);
        for keep in masks {
            let want: Vec<(i64, u64)> = r.bar_returns().into_iter().filter(|(x, _)| keep(*x)).map(|(x, v)| (x, v.to_bits())).collect();
            let got: Vec<(i64, u64)> = periods_kept(&r, keep).into_iter().map(|(x, v, _)| (x, v.to_bits())).collect();
            assert_eq!(got, want, "fixed {}: the bars' own returns", fixed);
            let bits = |c: Vec<(i64, f64)>| c.into_iter().map(|(x, v)| (x, v.to_bits())).collect::<Vec<_>>();
            assert_eq!(bits(period_curve(&r, keep)), bits(masked_curve(&r.metric_curve(), keep)), "fixed {}: the masked curve", fixed);
        }
    }
}

#[test]
fn a_boundary_inside_a_day_leaves_the_day_once_on_each_side_with_its_kept_bars() {
    // Three days of four bars on a fixed base of 100, reported per calendar
    // day; a boundary at 13:00 on the second.
    let bars = [
        ("2024-01-08T10:00:00", 100.0),
        ("2024-01-08T12:00:00", 101.0),
        ("2024-01-08T14:00:00", 103.0),
        ("2024-01-08T16:00:00", 102.0),
        ("2024-01-09T10:00:00", 106.0),
        ("2024-01-09T12:00:00", 105.0),
        ("2024-01-09T14:00:00", 108.0),
        ("2024-01-09T16:00:00", 109.0),
        ("2024-01-10T10:00:00", 107.0),
        ("2024-01-10T12:00:00", 111.0),
        ("2024-01-10T14:00:00", 110.0),
        ("2024-01-10T16:00:00", 112.0),
    ];
    let edge = t("2024-01-09T13:00:00");
    let (before, after) = (|x: i64| x < edge, |x: i64| x >= edge);
    for days in [None, Some(&["2024-01-08", "2024-01-09", "2024-01-10"][..])] {
        let r = run(&bars, true, true, days);
        let (a, b) = (periods_kept(&r, &before), periods_kept(&r, &after));
        let at = |rows: &[(i64, f64, f64)]| rows.iter().map(|(d, _, p)| (*d, *p)).collect::<Vec<_>>();
        // The 9th once on each side: its 10:00 and 12:00 bars before (+4,
        // -1), its 14:00 and 16:00 bars after (+3, +1).
        assert_eq!(at(&a), vec![(t("2024-01-08"), 2.0), (t("2024-01-09"), 3.0)], "{:?}", days);
        assert_eq!(at(&b), vec![(t("2024-01-09"), 4.0), (t("2024-01-10"), 3.0)], "{:?}", days);
        assert!(close(pnl(&a) + pnl(&b), 12.0, 1e-12), "the two sides hold every bar's P&L once");
        // The curves: each side's first kept bar, then a point a day; after
        // the boundary its first bar is the curve's start, as in
        // `masked_curve`, so the 9th compounds the 16:00 bar alone.
        let (ca, cb) = (period_curve(&r, &before), period_curve(&r, &after));
        assert_eq!(
            ca.iter().map(|p| p.0).collect::<Vec<_>>(),
            vec![t("2024-01-08T10:00:00"), t("2024-01-08T16:00:00"), t("2024-01-09T12:00:00")]
        );
        assert_eq!(
            cb.iter().map(|p| p.0).collect::<Vec<_>>(),
            vec![t("2024-01-09T14:00:00"), t("2024-01-09T16:00:00"), t("2024-01-10T16:00:00")]
        );
        assert!(close(cb[1].1 / cb[0].1, 1.01, 1e-12) && close(cb[2].1 / cb[1].1, 1.03, 1e-12));
        // `return` is a mean per day kept.
        let m = trade_metrics(&r, 252.0, &before);
        assert!(close(m.annual_return, 5.0 / 2.0 / 100.0 * 252.0, 1e-12), "{}", m.annual_return);
    }
}

#[test]
fn a_boundary_between_a_session_and_the_evening_before_it_splits_its_bars_and_counts_the_session_once_a_side() {
    // A sessions calendar of Friday the 5th, Saturday the 6th (no bar),
    // Monday the 8th and Tuesday the 9th; Sunday evening's bar is Monday's.
    // A fold boundary at Monday's midnight keeps Sunday's bar before it and
    // Monday's bars after it: Monday's session is a period on each side.
    let bars = [
        ("2024-01-05T16:00:00", 100.0),
        ("2024-01-07T23:00:00", 102.0),
        ("2024-01-08T15:00:00", 101.0),
        ("2024-01-08T16:00:00", 104.0),
        ("2024-01-09T15:00:00", 103.0),
    ];
    let days = ["2024-01-05", "2024-01-06", "2024-01-08", "2024-01-09"];
    let r = run(&bars, true, true, Some(&days));
    let edge = t("2024-01-08");
    let a = periods_kept(&r, &|x| x < edge);
    let b = periods_kept(&r, &|x| x >= edge);
    let at = |rows: &[(i64, f64, f64)]| rows.iter().map(|(d, _, p)| (*d, *p)).collect::<Vec<_>>();
    // Before: Friday (its one bar, no return), Saturday (no bar, its
    // instant kept), Monday (Sunday's +2). After: Monday (-1, +3), Tuesday.
    assert_eq!(at(&a), vec![(t(days[0]), 0.0), (t(days[1]), 0.0), (t(days[2]), 2.0)]);
    assert_eq!(at(&b), vec![(t(days[2]), 2.0), (t(days[3]), -1.0)]);
    assert!(close(pnl(&a) + pnl(&b), 3.0, 1e-12));
    // A block over Monday's day: its bars and nothing else left out, the
    // Saturday without a bar kept.
    let block = |x: i64| !(t("2024-01-08")..t("2024-01-09")).contains(&x);
    assert_eq!(at(&periods_kept(&r, &block)), vec![(t(days[0]), 0.0), (t(days[1]), 0.0), (t(days[2]), 2.0), (t(days[3]), -1.0)]);
    // A block over the Saturday alone: it leaves the day without a bar out.
    let saturday = |x: i64| !(t("2024-01-06")..t("2024-01-07")).contains(&x);
    assert_eq!(periods_kept(&r, &saturday).len(), 3);
}
