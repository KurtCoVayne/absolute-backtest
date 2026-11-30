//! An action goes ex in the bucket of a bar (language-v2, Definition 3.2
//! and section 3.3): on a calendar coarser than the base, a dividend going
//! ex on any day of the period is the period's dividend, as a split going
//! ex in the period is the period's split (`split_factor` reads `split` as
//! the latest in the label's bucket). The catalog's `dividend_at` read only
//! the dividends whose ex-date was the label itself (ERRATA E-145: on the
//! weekly calendar a dividend going ex on a Tuesday was lost, and with it
//! the week's total return and the index the book fills at).
//!
//! Two names over three weeks, hand-computed. X closes at 100, 101, ...
//! every day and pays 1 going ex on Tuesday 2024-01-16. Y closes at 50,
//! 51, ..., pays 0.5 announced on Wednesday 2024-01-10 and going ex on
//! Saturday 2024-01-13, which is no bar, and splits 2:1 on Wednesday
//! 2024-01-24, from which its closes halve.
//!
//! The weekly total return is the book's daily compounding over the week
//! (stageanalyst `strategy/ivmom/data.py`: `trf = (close + div_cash) *
//! split / previous close`, multiplied over the week, ERRATA E-163): a
//! dividend going ex before the week's last bar is reinvested at the close
//! of its ex-date. A dividend on a split's day is the store's amount, per
//! share after the split, added to that day's close: what a holder of a
//! share before the split has (E-189, the owner's decision of Nov 29; the
//! book adds the vendor's amount, per share before the split, E-164).

#![allow(clippy::result_large_err)]

use abt_kernel::check::{Code, Program};
use abt_kernel::kernel::time::parse_timestamp;
use abt_kernel::kernel::{Dataset, ExecConfig, Kernel, Value};
use abt_tests as common;
use abt_tests::StrategyParts;

const LABELS: [&str; 3] = ["2024-01-12", "2024-01-19", "2024-01-26"];

fn market() -> Dataset {
    let mut ds = Dataset::new();
    let bars = abt_kernel::data::business_days((2024, 1, 8), 15);
    let x = ds.add_security("X", "X", bars[0], None);
    let y = ds.add_security("Y", "Y", bars[0], None);
    for (i, t) in bars.iter().enumerate() {
        common::add_bar(&mut ds, x, *t, 100.0 + i as f64, 1000.0);
        let p = 50.0 + i as f64;
        common::add_bar(&mut ds, y, *t, if i >= 12 { p / 2.0 } else { p }, 1000.0);
    }
    let day = |s: &str| Value::Time(parse_timestamp(s).unwrap());
    // Announced on Monday, ex on Tuesday, paid on the last day.
    ds.add("dividend", vec![Value::Equity(x), day("2024-01-15"), day("2024-01-16"), day("2024-01-26"), Value::Num(1.0)]);
    // Announced on Wednesday, ex on the Saturday after.
    ds.add("dividend", vec![Value::Equity(y), day("2024-01-10"), day("2024-01-13"), day("2024-01-26"), Value::Num(0.5)]);
    ds.add("split", vec![Value::Equity(y), day("2024-01-24"), Value::Num(2.0)]);
    ds.derive_tickers();
    ds
}

/// A weekly book on the total-return price, as MW14's; `seen` links the
/// catalog's relations at the weekly calendar.
fn weekly() -> Program {
    let src = StrategyParts {
        name: "w".into(),
        needs: "need bars @1d   need actions, listing".into(),
        uses: "calendar, catalog, book".into(),
        calendars: Some("weekly = weeks(1)".into()),
        clock: "decide on weekly".into(),
        universe: "universe(A, T) :- traded@weekly(A, T).".into(),
        params: "    w : Scalar = 0.25".into(),
        rules: "    rel seen(A: Equity, @T, D: Price<USD>, F: Scalar, R: Scalar)
    seen(A, T, D, F, R) :- dividend_or_zero(A, T, D), split_factor(A, T, F), total_return(A, T, R)."
            .into(),
        orders: "moc".into(),
        decides: "    decide(T, hold(A, w)) :- seen(A, T, _, _, _), not held(A, T, _).".into(),
        execution: "book_fixed_base".into(),
        report: "calendar weekly   periods 52 per year".into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "w")
}

/// The same relations on the base calendar.
fn daily() -> Program {
    let src = StrategyParts {
        name: "d".into(),
        needs: "need bars @1d   need actions, listing".into(),
        uses: "calendar, catalog, bars, book".into(),
        params: "    qty : Quantity<Shares> = 1 shares".into(),
        decides: "    decide(T, trade(A, qty)) :- total_return(A, T, R), R > 0, flat(A, T).".into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "d")
}

/// The numbers of `rel`'s tuple for `name` at `day`, if it has one.
fn nums(k: &mut Kernel, rel: &str, day: &str, name: &str) -> Option<Vec<f64>> {
    let tuples = k.query(rel, parse_timestamp(day).unwrap(), &[]).unwrap();
    let found: Vec<Vec<f64>> = tuples
        .iter()
        .filter(|tu| tu.iter().any(|v| matches!(v, Value::Equity(_)) && k.show(v) == name))
        .map(|tu| {
            tu.iter()
                .filter_map(|v| match v {
                    Value::Num(x) => Some(*x),
                    _ => None,
                })
                .collect()
        })
        .collect();
    assert!(found.len() <= 1, "{} holds {} tuples of {} at {}", rel, found.len(), name, day);
    found.into_iter().next()
}

fn near(got: Option<Vec<f64>>, want: &[f64], what: &str) {
    let got = got.unwrap_or_else(|| panic!("{}: no tuple", what));
    assert_eq!(got.len(), want.len(), "{}: {:?}", what, got);
    for (g, w) in got.iter().zip(want) {
        assert!((g - w).abs() <= 1e-12 * w.abs().max(1.0), "{}: {:?}, expected {:?}", what, got, want);
    }
}

#[test]
fn a_weekly_row_takes_every_action_going_ex_in_its_week() {
    let p = weekly();
    let (_, mut k) = common::run_kernel(&p, &market(), ExecConfig::from_program(&p)).unwrap();
    let [w1, w2, w3] = LABELS;
    // X: weekly closes 104, 109, 114; the Tuesday dividend is the second
    // week's, reinvested at Tuesday's close, 106: the days' (105 / 104)
    // (107 / 105) (107 / 106) (108 / 107) (109 / 108) (E-163), where one
    // period on the week's closes gave (109 + 1) / 104.
    assert_eq!(nums(&mut k, "dividend_at", w1, "X"), None, "no dividend goes ex in the first week");
    near(nums(&mut k, "dividend_at", w2, "X"), &[1.0], "X's dividend of the second week");
    assert_eq!(nums(&mut k, "dividend_at", w3, "X"), None, "no dividend goes ex in the third week");
    near(nums(&mut k, "total_return", w2, "X"), &[109.0 * 107.0 / (104.0 * 106.0) - 1.0], "X's return of the second week");
    near(nums(&mut k, "total_return", w3, "X"), &[114.0 / 109.0 - 1.0], "X's return of the third week");
    near(nums(&mut k, "tr_index", w2, "X"), &[109.0 * 107.0 / 106.0], "X's index at the second week");
    near(nums(&mut k, "tr_index", w3, "X"), &[114.0 * 107.0 / 106.0], "X's index at the third week");
    // Y: weekly closes 54, 59 and 32 after the split. Saturday's dividend
    // is in the bucket of the next label, the second week's.
    near(nums(&mut k, "dividend_at", w2, "Y"), &[0.5], "Y's Saturday dividend, at the next label");
    near(nums(&mut k, "total_return", w2, "Y"), &[(59.0 + 0.5) / 54.0 - 1.0], "Y's return of the second week");
    // The split of the third week's Wednesday, read as the latest in the bucket.
    near(nums(&mut k, "seen", w3, "Y"), &[0.0, 2.0, 32.0 * 2.0 / 59.0 - 1.0], "Y's actions and return of the third week");
    near(nums(&mut k, "tr_index", w3, "Y"), &[59.5 * 64.0 / 59.0], "Y's index at the third week");
}

/// Z closes at 40, 41, ... every day and pays 0.12 going ex on Wednesday
/// 2024-01-17 and again on Thursday 2024-01-18, each keyed at its ex-date as
/// the Norgate adapter keys them (the registry books 127678's $0.12 so on
/// 1994-02-16 and 02-17), and Thursday's dividend is announced a second
/// time on the Tuesday: a tuple equal to another but for its key. W closes
/// at 60, 61, ..., splits 2:1 on Wednesday 2024-01-24 and goes ex 0.5 that
/// day; V closes at 80, 81, ..., splits 2:1 on Friday 2024-01-26, the
/// label, and goes ex 1 that day. Each split-day dividend is held as the
/// adapter stages it, the vendor's amount over the factor (0.25 and 0.5).
fn compounding_market() -> Dataset {
    let mut ds = Dataset::new();
    let bars = abt_kernel::data::business_days((2024, 1, 8), 15);
    let z = ds.add_security("Z", "Z", bars[0], None);
    let w = ds.add_security("W", "W", bars[0], None);
    let v = ds.add_security("V", "V", bars[0], None);
    for (i, t) in bars.iter().enumerate() {
        let x = i as f64;
        common::add_bar(&mut ds, z, *t, 40.0 + x, 1000.0);
        common::add_bar(&mut ds, w, *t, if i >= 12 { (60.0 + x) / 2.0 } else { 60.0 + x }, 1000.0);
        common::add_bar(&mut ds, v, *t, if i >= 14 { (80.0 + x) / 2.0 } else { 80.0 + x }, 1000.0);
    }
    let day = |s: &str| Value::Time(parse_timestamp(s).unwrap());
    ds.add("dividend", vec![Value::Equity(z), day("2024-01-17"), day("2024-01-17"), day("2024-01-26"), Value::Num(0.12)]);
    ds.add("dividend", vec![Value::Equity(z), day("2024-01-18"), day("2024-01-18"), day("2024-01-26"), Value::Num(0.12)]);
    ds.add("dividend", vec![Value::Equity(z), day("2024-01-16"), day("2024-01-18"), day("2024-01-26"), Value::Num(0.12)]);
    ds.add("split", vec![Value::Equity(w), day("2024-01-24"), Value::Num(2.0)]);
    ds.add("dividend", vec![Value::Equity(w), day("2024-01-24"), day("2024-01-24"), day("2024-01-26"), Value::Num(0.25)]);
    ds.add("split", vec![Value::Equity(v), day("2024-01-26"), Value::Num(2.0)]);
    ds.add("dividend", vec![Value::Equity(v), day("2024-01-26"), day("2024-01-26"), day("2024-01-26"), Value::Num(0.5)]);
    ds.derive_tickers();
    ds
}

/// At a bar of `dividend_at`'s window, a weekly one, every dividend of the
/// bar's bucket is a row of the sum, as a bucket aggregate takes every base
/// row (E-162): Z's week holds two, 0.24. The bar view of the week, the
/// latest key's tuples, held Thursday's alone (0.12), and the book, which
/// compounds each day's dividend, takes both. The two announcements of
/// Thursday's dividend are one row: the key is no term of the read.
#[test]
fn a_weekly_row_takes_every_dividend_of_one_name_going_ex_in_its_week() {
    let p = weekly();
    let (_, mut k) = common::run_kernel(&p, &compounding_market(), ExecConfig::from_program(&p)).unwrap();
    let [w1, w2, w3] = LABELS;
    assert_eq!(nums(&mut k, "dividend_at", w1, "Z"), None);
    near(nums(&mut k, "dividend_at", w2, "Z"), &[0.24], "Z's two dividends of the second week");
    assert_eq!(nums(&mut k, "dividend_at", w3, "Z"), None);
}

/// The weekly total return is the product of the daily factors
/// `(close + D) split / previous close` over the week (E-163), D the
/// store's amount (E-189), to rounding: Z's two dividends each reinvested
/// at its ex-date's close (47, then 48); W's dividend of its split's
/// Wednesday the store's 0.25 on the day's close, 36, before the split,
/// `(36 + 0.25) 2 / 71`; V's on the label day, its split's,
/// `(47 + 0.5) 2 / 93`. One period on the week's closes, `(P F + D) / P0`,
/// gave Z (49 + 0.24) / 44, W (37 x 2 + 0.25) / 69 and V (47 x 2 + 0.5) /
/// 89; the book's reading of a split day's amount (E-164) gave W
/// `(36 + 0.5) 2 / 71` and V `(47 + 1) 2 / 93` on those days.
#[test]
fn a_weekly_return_compounds_each_dividend_at_the_close_of_its_ex_date() {
    let p = weekly();
    let (_, mut k) = common::run_kernel(&p, &compounding_market(), ExecConfig::from_program(&p)).unwrap();
    let [_, w2, w3] = LABELS;
    let days = |days: &[(f64, f64, f64, f64)]| days.iter().map(|&(c, d, s, c0)| (c + d) * s / c0).product::<f64>() - 1.0;
    let z = days(&[(45.0, 0.0, 1.0, 44.0), (46.0, 0.0, 1.0, 45.0), (47.0, 0.12, 1.0, 46.0), (48.0, 0.12, 1.0, 47.0), (49.0, 0.0, 1.0, 48.0)]);
    let w = days(&[(70.0, 0.0, 1.0, 69.0), (71.0, 0.0, 1.0, 70.0), (36.0, 0.25, 2.0, 71.0), (36.5, 0.0, 1.0, 36.0), (37.0, 0.0, 1.0, 36.5)]);
    let v = days(&[(90.0, 0.0, 1.0, 89.0), (91.0, 0.0, 1.0, 90.0), (92.0, 0.0, 1.0, 91.0), (93.0, 0.0, 1.0, 92.0), (47.0, 0.5, 2.0, 93.0)]);
    for (name, week, want) in [("Z", w2, z), ("W", w3, w), ("V", w3, v)] {
        let got = nums(&mut k, "total_return", week, name).unwrap_or_else(|| panic!("{}'s return at {}: no tuple", name, week))[0];
        assert!((got - want).abs() <= 1e-14 * (1.0 + want.abs()), "{}'s return at {}: {} against the days' {}", name, week, got, want);
    }
    // Z's two compounded, none at the week's close; W's compounded at its
    // Wednesday's close; V's at the week's close, the store's 0.5.
    near(
        nums(&mut k, "dividend_reinvested", w2, "Z"),
        &[0.0, (1.0 + 0.12 / 47.0) * (1.0 + 0.12 / 48.0)],
        "Z's dividends reinvested",
    );
    near(nums(&mut k, "dividend_reinvested", w3, "W"), &[0.0, 1.0 + 0.25 / 36.0], "W's dividend reinvested");
    near(nums(&mut k, "dividend_reinvested", w3, "V"), &[0.5, 1.0], "V's dividend reinvested");
}

/// On the base calendar the total return is the day's factor
/// `(close + D) split / previous close` to the bit, D the store's amount:
/// a split day's is per share after the split (E-189). W's Wednesday
/// `(36 + 0.25) 2 / 71 - 1`, V's Friday `(47 + 0.5) 2 / 93 - 1`, Z's
/// Wednesday `(47 + 0.12) / 46 - 1`, as `(P F + D) / P0 - 1` gave the
/// last; the book's reading (E-164) gave W `(36 + 0.5) 2 / 71 - 1` and V
/// `(47 + 1) 2 / 93 - 1`.
#[test]
fn a_daily_return_is_the_days_factor_to_the_bit() {
    let p = daily();
    let (_, mut k) = common::run_kernel(&p, &compounding_market(), ExecConfig::from_program(&p)).unwrap();
    for (name, at, c, d, s, c0) in [
        ("W", "2024-01-24", 36.0, 0.25, 2.0, 71.0),
        ("V", "2024-01-26", 47.0, 0.5, 2.0, 93.0),
        ("Z", "2024-01-17", 47.0, 0.12, 1.0, 46.0),
    ] {
        let got = nums(&mut k, "total_return", at, name).unwrap_or_else(|| panic!("{}'s return at {}: no tuple", name, at))[0];
        let want: f64 = (c + d) * s / c0 - 1.0;
        assert_eq!(got.to_bits(), want.to_bits(), "{}'s return at {}: {} against the day's {}", name, at, got, want);
    }
}

/// DowDuPont on 2019-06-03 (E-189, the owner's decision of Nov 29): a
/// 1-for-3 reverse split (factor 0.333333) and one Corteva share for each
/// new DD share. Norgate's amount is 8.99 a share before the split, a third
/// of a Corteva share at 26.97; the store holds 26.970026, the adapter's
/// amount over the factor. DD closed at 30.52 and then at 76.099998. A
/// holder of three old shares ($91.56) has one DD share ($76.10) and one
/// Corteva share ($26.97): +12.6%, `(P + D) F / P0 - 1` with the store's
/// amount. The book's reading gave -7.1% and the build of Oct 20 +71.5%.
#[test]
fn a_dividend_going_ex_on_a_splits_day_is_what_a_holder_of_a_share_before_it_has() {
    let mut ds = Dataset::new();
    let bars = abt_kernel::data::business_days((2019, 5, 29), 5);
    let dd = ds.add_security("DD", "DD", bars[0], None);
    for (t, c) in bars.iter().zip([30.11, 30.40, 30.52, 76.099998, 75.91]) {
        common::add_bar(&mut ds, dd, *t, c, 1000.0);
    }
    let day = |s: &str| Value::Time(parse_timestamp(s).unwrap());
    ds.add("split", vec![Value::Equity(dd), day("2019-06-03"), Value::Num(0.333333)]);
    ds.add("dividend", vec![Value::Equity(dd), day("2019-06-03"), day("2019-06-03"), day("2019-06-03"), Value::Num(26.970026)]);
    ds.derive_tickers();
    let p = daily();
    let (_, mut k) = common::run_kernel(&p, &ds, ExecConfig::from_program(&p)).unwrap();
    let got = nums(&mut k, "total_return", "2019-06-03", "DD").expect("DD's return on its split's day")[0];
    let want: f64 = (76.099998 + 26.970026) * 0.333333 / 30.52 - 1.0;
    assert_eq!(got.to_bits(), want.to_bits(), "DD's return: {} against {}", got, want);
    assert!((got - 0.1257).abs() < 1e-4, "{}", got);
    assert!((got - ((76.10 + 26.97) / 91.56 - 1.0)).abs() < 1e-5, "{} is not the holder's", got);
}

/// On the base calendar a bar's bucket is the bar: a dividend counts on
/// its ex-date, as before, and one announced on a bar and going ex on a
/// day with no bar counts at the next bar, the first close after it is ex.
/// One keyed at such a day would make the day a bar of the base and be
/// lost there (E-145).
#[test]
fn a_daily_row_takes_the_dividends_going_ex_since_the_previous_bar() {
    let p = daily();
    let (_, mut k) = common::run_kernel(&p, &market(), ExecConfig::from_program(&p)).unwrap();
    assert_eq!(nums(&mut k, "dividend_at", "2024-01-15", "X"), None);
    near(nums(&mut k, "dividend_at", "2024-01-16", "X"), &[1.0], "X's dividend at its ex-date");
    assert_eq!(nums(&mut k, "dividend_at", "2024-01-17", "X"), None);
    near(nums(&mut k, "total_return", "2024-01-16", "X"), &[(106.0 + 1.0) / 105.0 - 1.0], "X's return at its ex-date");
    assert_eq!(nums(&mut k, "dividend_at", "2024-01-12", "Y"), None, "Friday's close is not ex yet");
    near(nums(&mut k, "dividend_at", "2024-01-15", "Y"), &[0.5], "Y's Saturday dividend, at Monday's bar");
    near(nums(&mut k, "total_return", "2024-01-15", "Y"), &[(55.0 + 0.5) / 54.0 - 1.0], "Y's return over the weekend");
    assert_eq!(nums(&mut k, "dividend_at", "2024-01-16", "Y"), None);
}

/// A minute bundle, thirty bars a day from 09:31, whose one name pays 0.25
/// going ex on Thursday 2024-01-04, announced on the Tuesday.
fn minute_market() -> Dataset {
    let mut ds = abt_kernel::data::synthetic_minute(&["AAA"], (2024, 1, 2), 5, 30, 1);
    let a = ds.intern("AAA");
    let day = |s: &str| Value::Time(parse_timestamp(s).unwrap());
    ds.add("dividend", vec![Value::Equity(a), day("2024-01-02"), day("2024-01-04"), day("2024-01-08"), Value::Num(0.25)]);
    ds
}

/// A program on that bundle reading `dividend_at`, deciding on `clock`.
fn on_minutes(clock: &str) -> String {
    StrategyParts {
        name: "m".into(),
        needs: "need bars @1m   need actions, listing".into(),
        uses: "calendar, catalog, book".into(),
        calendars: Some("daily = days".into()),
        clock: format!("decide on {}", clock),
        universe: format!("universe(A, T) :- listed(A, T), traded@{}(A, T).", clock),
        params: "    qty : Quantity<Shares> = 1 shares".into(),
        rules: "    rel seen(A: Equity, @T, D: Price<USD>)\n    seen(A, T, D) :- dividend_at(A, T, D).".into(),
        decides: "    decide(T, trade(A, qty)) :- seen(A, T, _), flat(A, T).".into(),
        report: "calendar daily   periods 252 per year".into(),
        ..Default::default()
    }
    .render()
}

/// On a calendar finer than the actions' (a minute base deciding on the
/// base), the window of `dividend_at` read `dividend` as of each of its
/// bars: the one dividend stood at every bar from its key on, and the first
/// minute of its ex-date summed it once per bar, 61 times (15.25). The
/// checker refuses such a window (E-145). On the daily calendar of the same
/// bundle each bar of the window reads its own bucket, and the dividend
/// counts once, on the day it goes ex.
#[test]
fn a_window_on_a_calendar_finer_than_the_actions_is_refused() {
    let (p, diags) = common::check(&on_minutes("base"), "m");
    assert!(p.is_none(), "the program on the minute calendar checks");
    let errs = common::errors(&diags);
    assert!(
        errs.iter().any(|(c, m)| *c == Code::X && m.contains("`dividend` is held at") && m.contains("once per bar")),
        "{}",
        common::text(&diags)
    );
    let p = common::program(&on_minutes("daily"), "m");
    let (_, mut k) = common::run_kernel(&p, &minute_market(), ExecConfig::from_program(&p)).unwrap();
    assert_eq!(nums(&mut k, "dividend_at", "2024-01-03T10:00:00", "AAA"), None);
    near(nums(&mut k, "dividend_at", "2024-01-04T10:00:00", "AAA"), &[0.25], "the dividend on its ex-date");
    assert_eq!(nums(&mut k, "dividend_at", "2024-01-05T10:00:00", "AAA"), None);
}

/// The test after the calendar's previous bar is applied to the cached
/// rows of the window, as the test at the bar is (E-75): one group of the
/// window cache per name, each bar solved once, and the run equal to the
/// uncached one.
#[test]
fn the_dividend_window_keeps_one_group_per_name() {
    let p = daily();
    let names = ["AAA", "XYZ", "BBB", "SPY", "DDD"];
    let ds = abt_kernel::data::synthetic_daily(&names, (2022, 1, 3), 300, 5);
    let cfg = ExecConfig {
        pushdown: false,
        ..ExecConfig::from_program(&p)
    };
    let cached = common::run(&p, &ds, cfg.clone()).unwrap();
    let uncached = common::run(&p, &ds, ExecConfig { window_cache: false, ..cfg }).unwrap();
    let fills = |r: &abt_kernel::kernel::RunResult| r.fills.iter().map(|f| (f.t, f.equity, f.quantity.to_bits(), f.price.to_bits())).collect::<Vec<_>>();
    assert_eq!(fills(&cached), fills(&uncached));
    assert!(!cached.fills.is_empty());
    assert!(cached.stats.window_groups <= names.len(), "{:?}", cached.stats);
    let rows = ds.facts["close"].len();
    assert!(cached.stats.window_bars_solved <= rows, "{:?} over {} rows", cached.stats, rows);
}
