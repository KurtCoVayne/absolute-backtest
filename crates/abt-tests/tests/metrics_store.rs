//! The metrics of the query layer (Q-3.1) are computed from the tables the
//! kernel wrote to the store, and are the metrics the kernel's study
//! computed from the run in memory, to the bit: on every corpus program and
//! both books, the return metrics of the metric curve, the trading metrics,
//! the capacity, the report block's period metrics and the sub-period
//! Sharpe ratios. The study's values are frozen in
//! `golden/study/metrics.json`, written while it still computed them and
//! this test held the two equal (ERRATA E-66).

#![allow(clippy::result_large_err)]

use abt_kernel::kernel::{DataClient, ExecConfig, Replay, RunResult};
use abt_tests as common;
use abt_tests::golden_inputs;

/// A run over a data service holding the program's market, writing its
/// outputs there; the client the query layer reads the store through.
fn run_writing(path: &std::path::Path) -> (abt_kernel::check::Program, RunResult, abt_query::data::Data) {
    let (p, ds) = golden_inputs(path).unwrap();
    let svc = abt::serve_dataset(&ds, &p).unwrap();
    let kernel_client = DataClient::connect(abt_data::service::inproc(&svc)).unwrap();
    let opts = Replay {
        write_outputs: true,
        ..Default::default()
    };
    let r = abt_kernel::kernel::run_on(&p, None, &kernel_client, ExecConfig::from_program(&p), &opts).unwrap();
    let data = abt_query::data::Data::connect(abt_data::service::inproc(&svc)).unwrap();
    (p, r, data)
}

#[test]
fn the_metrics_from_the_store_are_the_metrics_of_the_run() {
    let mut frozen = serde_json::Map::new();
    for path in common::golden_programs() {
        let (p, r, data) = run_writing(&path);
        let name = p.strategy.clone();
        let m = abt_query::cli::run_metrics(&data, &r.run_id).unwrap_or_else(|e| panic!("{}: {}", name, e));
        frozen.insert(
            name.clone(),
            serde_json::json!({
                "periods_per_year": m.periods_per_year,
                "returns": m.returns,
                "trading": m.trading,
                "capacity": m.capacity,
                "convention": m.convention,
                "subperiods": m.subperiods,
            }),
        );
        assert_eq!(m.periods_per_year.to_bits(), p.report.periods_per_year.to_bits(), "{}", name);
        assert_eq!(m.trading.fills, r.fills.len(), "{}: the fills the run made", name);
        assert!(
            m.versions.keys().any(|k| k.ends_with(".book")) && m.versions.keys().any(|k| k.ends_with(".report")),
            "{}: {:?}",
            name,
            m.versions
        );
    }
    common::golden_json("study/metrics", &serde_json::Value::Object(frozen));
}

/// E-185: a plan reads a run's report periods. Where the report calendar
/// is the decision calendar they are its bars, and the new path is the bar
/// path to the bit: the curve is `masked_curve` of the metric curve, a
/// claim's returns the bars' own, `return` a mean per bar and the drawdown
/// on the base the bars' cumulative P&L's, over the whole
/// run, a window, a block and nothing. The programs reported by day are
/// named (their plans' figures change), and on each the days' P&L is the
/// NAV's change (E-186).
#[test]
fn on_its_decision_calendar_a_corpus_programs_plan_reads_its_bars_to_the_bit() {
    use abt_query::metrics::{masked_curve, period_curve, periods_kept, trade_metrics};
    let mut by_day = Vec::new();
    for path in common::golden_programs() {
        let (p, r, data) = run_writing(&path);
        let name = p.strategy.clone();
        let run = abt_query::run::Run::read(&data, &r.run_id).unwrap_or_else(|e| panic!("{}: {}", name, e));
        let (first, last) = (run.book.first().unwrap().t, run.book.last().unwrap().t);
        let (a, b) = (first + (last - first) / 3, first + 2 * (last - first) / 3);
        if run.periods().0 {
            by_day.push(name.clone());
            let (_, days) = run.periods();
            let cm = abt_query::metrics::convention_metrics_on(&run, run.periods_per_year(), true, days.as_ref());
            let change = last_nav(&run) - run.book[0].nav;
            assert!(
                (cm.total_pnl - change).abs() <= 1e-6 * change.abs().max(1.0),
                "{}: the days' P&L {} against the NAV's change {}",
                name,
                cm.total_pnl,
                change
            );
            assert_eq!(period_curve(&run, &|_| true).len(), cm.periods + 1, "{}: a point a day", name);
            continue;
        }
        let masks: [(&str, &dyn Fn(i64) -> bool); 4] = [("all", &|_| true), ("window", &|t| a <= t && t < b), ("block", &|t| !(a <= t && t < b)), ("none", &|_| false)];
        for (what, keep) in masks {
            let bits = |c: Vec<(i64, f64)>| c.into_iter().map(|(t, v)| (t, v.to_bits())).collect::<Vec<_>>();
            assert_eq!(bits(period_curve(&run, keep)), bits(masked_curve(&run.metric_curve(), keep)), "{} ({}): the curve", name, what);
            let bars: Vec<(i64, u64)> = run.bar_returns().into_iter().filter(|(t, _)| keep(*t)).map(|(t, x)| (t, x.to_bits())).collect();
            let rows: Vec<(i64, u64)> = periods_kept(&run, keep).into_iter().map(|(t, x, _)| (t, x.to_bits())).collect();
            assert_eq!(rows, bars, "{} ({}): a claim's returns", name, what);
            let ppy = run.periods_per_year();
            let pnl: Vec<f64> = run.book.windows(2).filter(|w| keep(w[1].t)).map(|w| w[1].nav - w[0].nav).collect();
            let m = trade_metrics(&run, ppy, keep);
            if m.base > 0.0 && !pnl.is_empty() {
                let want = pnl.iter().sum::<f64>() / pnl.len() as f64 / m.base * ppy;
                assert_eq!(m.annual_return.to_bits(), want.to_bits(), "{} ({}): `return`", name, what);
                // The drawdown on the base, the bars' cumulative P&L's as before.
                let (mut cum, mut peak, mut fall) = (0.0f64, 0.0f64, 0.0f64);
                for p in &pnl {
                    cum += p;
                    peak = peak.max(cum);
                    fall = fall.max(peak - cum);
                }
                assert_eq!(m.max_drawdown_base.to_bits(), (fall / m.base).to_bits(), "{} ({}): the drawdown on the base", name, what);
            }
        }
    }
    assert_eq!(by_day, vec!["opening_gap".to_string(), "r8l".to_string()], "the programs reported by day");
}

fn last_nav(r: &abt_query::run::Run) -> f64 {
    r.book.last().map(|b| b.nav).unwrap_or(0.0)
}
