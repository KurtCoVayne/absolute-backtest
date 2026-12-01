//! A plan's returns are its run's report periods (ERRATA E-185): on an
//! intraday book reported by day, on `days` or on a sessions calendar, a
//! plan's outcome is `abt run`'s day figures for the same run (the number
//! of periods, the Sharpe ratio, the volatility, the CAGR, the drawdown,
//! `return`), a claim's input has a row a day and PBO runs on the days; a
//! hold-out's boundary inside a day leaves that day once on each side, and
//! a walk-forward's folds count the days of their windows. A bar on a day
//! the report calendar lacks belongs to the next day it has (E-186): the
//! periods' P&L is the NAV's change. Reported on its decision calendar the
//! same book's outcome is its bars', as before. A window run the executor
//! made again whole after it halted behind its window (E-180) reports the
//! days of the plan executed with its whole history.

#![allow(clippy::result_large_err)]

use abt_kernel::data::synthetic_futures;
use abt_kernel::kernel::{Dataset, RunError, Value};
use abt_query::data::Data;
use abt_query::kernel::{History, Kernel, Program};
use abt_query::metrics::{self, ConventionMetrics};
use abt_query::plan::exec::{execute, Endpoints, Execution, Kind, Options};
use abt_query::plan::{self, Plan};
use abt_query::run::Run;
use abt_tests as common;
use abt_tests::{plan_program, plan_services};

const DAY: i64 = 86_400_000_000_000;
/// The market's business days (2022-01-03 to 2022-07-01) and its minute
/// bars a session (09:31 to 09:36 UTC).
const DAYS: usize = 130;
const BARS: usize = 6;
/// The month ends on which ES has bars and no session row.
const OFF: [&str; 6] = ["2022-01-31", "2022-02-28", "2022-03-31", "2022-04-29", "2022-05-31", "2022-06-30"];

fn t(s: &str) -> i64 {
    abt_wire::scalar::parse_timestamp(s).unwrap()
}

fn close(a: f64, b: f64, tol: f64) -> bool {
    (a - b).abs() <= tol * b.abs().max(1.0)
}

/// An intraday ES book deciding at every minute bar: long a hundred
/// contracts while the close is up more than `k` on the bar before, flat
/// otherwise, on a fixed base, reported on `report` (`nq_days`, the
/// sessions of a root the market does not hold, only when it is named).
fn book(name: &str, report: &str) -> String {
    let nq = if report == "nq_days" { "   nq_days = sessions of \"NQ\"" } else { "" };
    format!(
        "strategy {name} {{
  data {{ class future   need bars @1m   need sessions, point_value, commission   require reviewed   prefer latest }}
  uses calendar, bars
  calendars {{ daily = days   es_days = sessions of \"ES\"{nq} }}
  clock {{ decide on base }}
  universe {{
    instruments {{ ES from 2000-01-01 }}
    universe(A, T) :- instruments(A, From), close(A, T, _), T >= From.
  }}
  params {{
    lot : Quantity<Contracts> = 100 contracts
    k : Scalar = 0.0 in 0.0..0.01
  }}
  rules {{
    rel up(A: Future, @T)
    up(A, T) :- universe(A, T), close(A, T, P), prev(T, T0), close(A, T0, P0), G = P / P0 - 1, G > k.
  }}
  decisions {{
    silence flat
    orders market
    decide(T, hold(A, lot)) :- up(A, T).
  }}
  execution futures_fixed_base
  report {{ calendar {report}   periods 252 per year }}
}}
"
    )
}

/// ES on the synthetic minute market, its session rows of the `OFF` days
/// removed (its bars on them kept).
fn market() -> Dataset {
    let mut ds = synthetic_futures(&["ES"], (2022, 1, 3), DAYS, BARS, 5);
    assert!(!ds.available_at.contains_key("session"));
    let off: Vec<i64> = OFF.iter().map(|d| t(d)).collect();
    let rows = ds.facts.get_mut("session").expect("session rows");
    let before = rows.len();
    rows.retain(|r| !matches!(r.get(1), Some(Value::Time(c)) if off.contains(&(c.div_euclid(DAY) * DAY))));
    assert_eq!(rows.len(), before - OFF.len());
    ds
}

fn study(text: &str, name: &str) -> Plan {
    plan::plan(&plan::parse(text).unwrap(), name).unwrap_or_else(|e| panic!("{}: {}", name, e))
}

fn run(p: &Plan, prog: &Program, data: &Data, kernels: &[Kernel], reveal: Option<&str>) -> Execution {
    let opts = Options {
        threads: 2,
        reveal: reveal.map(str::to_string),
        ..Options::default()
    };
    execute(p, prog, &Endpoints { data, kernels }, &opts).unwrap_or_else(|e| panic!("{}: {}", p.name, e))
}

/// A plan of the book on `report` over the market, and the data layer it
/// wrote to.
fn planned(name: &str, report: &str, text: &str, reveal: bool) -> (Execution, Option<Execution>, Data) {
    let src = book(name, report);
    let prog = common::program(&src, name);
    let (data, kernels) = plan_services(&prog, &market(), 2);
    let p = study(text, name);
    let pg = plan_program(&src, name);
    let ex = run(&p, &pg, &data, &kernels, None);
    let revealed = reveal.then(|| run(&p, &pg, &data, &kernels, Some("final")));
    (ex, revealed, data)
}

/// `abt run`'s figures of a run: its report block's periods
/// (`convention_metrics_on`, what `run_lines` prints).
fn day_figures(data: &Data, run_id: &str) -> (Run, ConventionMetrics) {
    let r = Run::read(data, run_id).unwrap();
    let (by_day, days) = r.periods();
    let cm = metrics::convention_metrics_on(&r, r.periods_per_year(), by_day, days.as_ref());
    (r, cm)
}

/// The days of ES's sessions in the market.
fn es_days() -> Vec<i64> {
    let ds = market();
    let mut days: Vec<i64> = ds.facts["session"].iter().filter_map(|r| r.get(1).and_then(|v| v.as_time())).map(|c| c.div_euclid(DAY) * DAY).collect();
    days.sort();
    days.dedup();
    days
}

#[test]
fn an_intraday_plan_reported_by_day_states_the_days_abt_run_states() {
    for report in ["daily", "es_days"] {
        let name = format!("flip_{}", report);
        let text = format!(
            "study {name} {{ program {name}\n grid {{ k = 0.0, 0.0001, 0.0002, 0.0003 }}\n claims {{ steady : bootstrap_sharpe on returns of best(main) expect statistic > 0 after\n not_overfit : pbo on grid main expect statistic < 0.5 after }} }}"
        );
        let (ex, _, data) = planned(&name, report, &text, false);
        assert_eq!(ex.outcomes.len(), 4, "{}", report);
        let days = if report == "daily" { DAYS } else { DAYS - OFF.len() };
        for o in &ex.outcomes {
            let (r, cm) = day_figures(&data, &o.run_id);
            assert!(r.periods().0, "{}: reported by day", report);
            assert_eq!(r.book.len(), DAYS * BARS, "{}: a book row a bar", report);
            assert!(r.fills.len() > DAYS, "{}: the book trades within the days ({} fills)", report, r.fills.len());
            // E-186: every bar's P&L is in a day, those of the days without
            // an ES session in the next session's.
            assert_eq!(cm.periods, days, "{}", report);
            let change = r.book.last().unwrap().nav - r.book[0].nav;
            assert!((cm.total_pnl - change).abs() < 1e-6, "{}: the days' P&L {} against the NAV's change {}", report, cm.total_pnl, change);
            // E-185: the outcome is the days'.
            let n = o.returns.n;
            assert_eq!(n, cm.periods, "{}: the outcome counts the days", report);
            assert_eq!(o.curve.len(), n + 1);
            assert!(close(o.returns.sharpe, cm.sharpe, 1e-9), "{}: sharpe {} against {}", report, o.returns.sharpe, cm.sharpe);
            let sample_vol = cm.volatility_population * (n as f64 / (n as f64 - 1.0)).sqrt();
            assert!(close(o.returns.volatility, sample_vol, 1e-9), "{}: volatility {} against {}", report, o.returns.volatility, sample_vol);
            assert!(close(o.returns.cagr, cm.cagr, 1e-9), "{}: cagr {} against {}", report, o.returns.cagr, cm.cagr);
            assert!(
                close(o.returns.max_drawdown, cm.max_drawdown, 1e-9),
                "{}: drawdown {} against {}",
                report,
                o.returns.max_drawdown,
                cm.max_drawdown
            );
            assert!(
                close(o.trades.annual_return, cm.annual_return, 1e-9),
                "{}: return {} against {}",
                report,
                o.trades.annual_return,
                cm.annual_return
            );
            // The drawdown on the base and MAR: `abt run`'s additive figures.
            assert!(
                close(o.trades.max_drawdown_base, cm.max_drawdown_additive, 1e-9),
                "{}: drawdown on the base {} against {}",
                report,
                o.trades.max_drawdown_base,
                cm.max_drawdown_additive
            );
            assert!(cm.max_drawdown_additive > 0.0, "{}: the book falls", report);
            let mar = cm.annual_return / cm.max_drawdown_additive;
            assert!(close(o.trades.mar, mar, 1e-9), "{}: mar {} against {}", report, o.trades.mar, mar);
            assert_eq!(o.window, Some((r.book[0].t, r.book.last().unwrap().t)), "{}: the first and last bar kept", report);
            // A claim's input: a row a day, at the day's first instant.
            let table = abt_query::plan::inputs::returns(&data, &o.run_id, &|_| true).unwrap();
            let want: Vec<i64> = metrics::period_returns_on(&r, true, r.periods().1.as_ref()).iter().map(|p| p.0).collect();
            assert_eq!(table.time.as_deref(), Some(&want[..]), "{}", report);
            assert!(want.iter().all(|d| d.rem_euclid(DAY) == 0));
        }
        if report == "es_days" {
            let (r, _) = day_figures(&data, &ex.outcomes[0].run_id);
            let cal: Vec<i64> = r.periods().1.unwrap().into_iter().collect();
            assert_eq!(cal, es_days(), "the report's days are ES's sessions");
        }
        // The claims read the days.
        let best = &ex.outcomes[ex.grids[0].runs[ex.grids[0].best]];
        let (_, cm) = day_figures(&data, &best.run_id);
        let judged = |n: &str| {
            ex.claims
                .iter()
                .find(|j| j.name == n)
                .and_then(|j| j.result.clone())
                .unwrap_or_else(|| panic!("{}: claim {} has no result", report, n))
        };
        let steady = judged("steady");
        assert_eq!(steady.n, days, "{}: the bootstrap reads a row a day", report);
        assert!(close(steady.statistic, cm.sharpe, 1e-9), "{}: {} against {}", report, steady.statistic, cm.sharpe);
        assert_eq!(judged("not_overfit").n, days / 16 * 16, "{}: PBO's rows are the days", report);
        let pbo = ex.grids[0].pbo.as_ref().expect("the grid's PBO");
        assert_eq!((pbo.trials, pbo.partitions), (4, 16), "{}", report);
        // A short sample in years of days: half a year, where its bars made three.
        assert!(ex.warnings.iter().any(|w| w.bias == "short-sample" && w.message.contains("0.5 years")), "{}: {:?}", report, ex.warnings);
    }
}

#[test]
fn reported_on_its_decision_calendar_the_book_is_its_bars_as_before() {
    let name = "flip_base";
    let text = "study flip_base { program flip_base\n grid { k = 0.0, 0.0002 } }";
    let (ex, _, data) = planned(name, "base", text, false);
    for o in &ex.outcomes {
        let r = Run::read(&data, &o.run_id).unwrap();
        assert!(!r.periods().0);
        assert_eq!(o.returns.n, r.book.len() - 1);
        let bars = metrics::return_metrics(&r.metric_curve(), r.periods_per_year());
        assert_eq!(serde_json::to_string(&o.returns).unwrap(), serde_json::to_string(&bars).unwrap(), "the bar curve's metrics to the bit");
        let pnl: f64 = r.book.windows(2).map(|w| w[1].nav - w[0].nav).sum();
        let want = pnl / (r.book.len() - 1) as f64 / r.base_capital().unwrap() * r.periods_per_year();
        assert_eq!(o.trades.annual_return.to_bits(), want.to_bits(), "`return` a mean per bar");
    }
}

#[test]
fn a_hold_out_inside_a_day_reports_that_day_once_on_each_side() {
    let name = "flip_after";
    let text = "study flip_after { program flip_after\n holdout after 2022-05-02T09:33:30\n grid { k = 0.0, 0.0001 }\n steps { grid main\n reveal final of best(main) } }";
    let (ex, revealed, data) = planned(name, "es_days", text, true);
    let rv = revealed.unwrap();
    let start = ex.embargo.start().unwrap();
    assert!(
        t("2022-05-02T09:31:00") < start && start < t("2022-05-02T09:36:00"),
        "the embargo begins inside the day, at {}",
        abt_query::time::format_timestamp(start)
    );
    let boundary = t("2022-05-02");
    let days = es_days();
    let (before, after) = (days.iter().filter(|d| **d <= boundary).count(), days.iter().filter(|d| **d >= boundary).count());
    for o in &ex.outcomes {
        assert_eq!(o.returns.n, before, "in sample, the days to the boundary's, that one once");
    }
    let r = &rv.outcomes[0];
    assert_eq!(r.kind, Kind::Reveal);
    assert_eq!(r.returns.n, after, "the reveal, the days from the boundary's, that one once");
    assert_eq!(r.window.map(|w| w.0), Some(start));
    // The two sides of the whole run hold every bar's P&L once.
    let whole = Run::read(&data, &r.run_id).unwrap();
    let side = |keep: &dyn Fn(i64) -> bool| metrics::periods_kept(&whole, keep);
    let (a, b) = (side(&|x| !ex.embargo.contains(x)), side(&|x| ex.embargo.contains(x)));
    assert_eq!((a.len(), b.len()), (before, after));
    assert_eq!((a.last().unwrap().0, b[0].0), (boundary, boundary));
    let pnl = |rows: &[(i64, f64, f64)]| rows.iter().map(|p| p.2).sum::<f64>();
    let change = whole.book.last().unwrap().nav - whole.book[0].nav;
    assert!((pnl(&a) + pnl(&b) - change).abs() < 1e-6, "{} + {} against {}", pnl(&a), pnl(&b), change);
}

#[test]
fn a_walk_forwards_folds_count_the_days_of_their_windows() {
    let name = "flip_folds";
    let text = "study flip_folds { program flip_folds\n grid { k = 0.0, 0.0001 }\n walk_forward anchored:2mo:1mo }";
    let (ex, _, data) = planned(name, "es_days", text, false);
    let days = es_days();
    let wf = &ex.walk_forwards[0];
    assert_eq!(wf.folds.len(), 5);
    let (mut tests, mut carried) = (0, 0);
    for o in ex.outcomes.iter().filter(|o| o.fold.is_some()) {
        let f = o.fold.as_ref().unwrap();
        let at = format!("fold {} {}: {} to {}", f.k, f.phase, abt_query::time::format_timestamp(f.from), abt_query::time::format_timestamp(f.to));
        let run = Run::read(&data, &o.run_id).unwrap();
        let keep = |x: i64| f.from <= x && x < f.to;
        // A fold's run is cut at its window's end, and a window ends on a
        // month's last business day, which has no ES session (OFF): its bars
        // are the next month's first session's, as in the whole run (E-186),
        // so the window holds its own sessions and that one, which the next
        // window holds again with its own bars.
        let mut want: Vec<i64> = days.iter().copied().filter(|d| keep(*d)).collect();
        let last = run.book.iter().rev().find(|b| keep(b.t)).expect("a bar in the window").t.div_euclid(DAY) * DAY;
        if !days.contains(&last) {
            want.push(*days.iter().find(|d| **d > last).expect("a session after the window"));
            carried += 1;
        }
        let rows = metrics::periods_kept(&run, &keep);
        assert_eq!(rows.iter().map(|p| p.0).collect::<Vec<i64>>(), want, "{}", at);
        assert_eq!(o.returns.n, want.len(), "{}", at);
        // Every bar the window keeps is in one of its days.
        let bars: f64 = run.book.windows(2).filter(|w| keep(w[1].t)).map(|w| w[1].nav - w[0].nav).sum();
        let held: f64 = rows.iter().map(|p| p.2).sum();
        assert!((held - bars).abs() <= 1e-6 * bars.abs().max(1.0), "{}: the days' P&L {} against the bars' {}", at, held, bars);
        if f.phase == "test" {
            tests += o.returns.n;
        }
    }
    assert!(carried > 0, "a window ends on a day without a session");
    assert_eq!(wf.out_of_sample.n, tests, "the stitched test windows are their days");
}

#[test]
fn a_report_on_a_sessions_calendar_without_a_day_is_by_utc_day_and_says_so() {
    // `sessions of "NQ"` on a market without NQ: the report's calendar has
    // no day, and the periods are the UTC days the bars are on, as on `days`
    // (E-186), where they were none.
    let name = "flip_nq";
    let text = "study flip_nq { program flip_nq\n grid { k = 0.0, 0.0001 } }";
    let (ex, _, data) = planned(name, "nq_days", text, false);
    for o in &ex.outcomes {
        let (r, cm) = day_figures(&data, &o.run_id);
        assert_eq!(r.periods(), (true, Some(Default::default())), "a sessions calendar without a day");
        assert!(metrics::period_fallback(&r).is_some());
        assert_eq!(cm.periods, DAYS, "every day with a bar");
        let change = r.book.last().unwrap().nav - r.book[0].nav;
        assert!((cm.total_pnl - change).abs() < 1e-6, "the days' P&L {} against the NAV's change {}", cm.total_pnl, change);
        assert_eq!(o.returns.n, DAYS);
        assert!(close(o.returns.sharpe, cm.sharpe, 1e-9), "sharpe {} against {}", o.returns.sharpe, cm.sharpe);
        assert!(close(o.trades.annual_return, cm.annual_return, 1e-9));
    }
    assert!(ex.warnings.iter().any(|w| w.bias == "report" && w.message.contains("no day")), "the plan says so: {:?}", ex.warnings);
    assert!(ex.warnings.iter().any(|w| w.bias == "short-sample" && w.message.contains("0.5 years of days")), "{:?}", ex.warnings);
}

/// The plan's kernel services over the market, whose window runs take their
/// reach `short` nanoseconds short (`KernelService::with_short_reach`, as
/// retention.rs makes them), and a client of the store they write to.
fn short_services(prog: &abt_kernel::check::Program, ds: &Dataset, short: i64) -> (Data, Vec<Kernel>, abt_kernel::kernel::DataClient) {
    let svc = abt::serve_dataset(ds, prog).unwrap();
    let data = Data::connect(abt::connect_data(&svc).unwrap()).unwrap();
    let store = abt_kernel::kernel::DataClient::connect(abt::connect_data(&svc).unwrap()).unwrap();
    let s = svc.clone();
    let k = abt_kernel::kernel::service::KernelService::with_short_reach(
        std::sync::Arc::new(move || abt::connect_data(&s).map_err(RunError::Config).and_then(abt_kernel::kernel::DataClient::connect)),
        short,
    );
    let kernels = vec![Kernel::connect(abt::connect_kernel(&k).unwrap()).unwrap()];
    (data, kernels, store)
}

/// A plan's returns are its report periods (E-185) on a run the executor
/// made again whole (ERRATA E-180, E-183): the book reported by day, a plan
/// with a window, its window run's reach taken ten days short, so that it
/// halts on a read behind what it kept and is made again with its whole
/// history under the same id. The outcome says so (`made_whole`, counted in
/// the execution) and reports the days of the plan executed with
/// `--history all`: the same count, window, Sharpe ratio, drawdown, return,
/// objective and curve, to the bit, and the same stored rows; so does the
/// window run that kept its reach, made once. Asked for the window, the run
/// stays halted and reports nothing.
#[test]
fn a_plan_run_halted_behind_its_window_and_made_again_whole_reports_the_days_of_the_whole_run() {
    let name = "flip_window";
    let src = book(name, "daily");
    let p = common::program(&src, name);
    let ds = market();
    let pg = plan_program(&src, name);
    let at = abt_kernel::kernel::time::format_timestamp;
    let text = format!("study {0} {{ program {0}\n window {1} .. {2}\n steps {{ run main }} }}", name, at(t("2022-03-01")), at(t("2022-06-15")));
    let windowed = study(&text, name);
    let executed = |short: Option<i64>, history: Option<History>| {
        let (data, kernels, store) = match short {
            Some(short) => short_services(&p, &ds, short),
            None => common::plan_services_over(&p, &ds, 1),
        };
        let opts = Options { history, ..Options::default() };
        let ex = execute(&windowed, &pg, &Endpoints { data: &data, kernels: &kernels }, &opts).unwrap_or_else(|e| panic!("{:?}, {:?}: {}", short, history, e));
        let rows = common::run_rows(&store, &ex.outcomes[0].run_id);
        (ex, rows)
    };
    let bits = |e: &Execution| -> Vec<(i64, u64)> { e.outcomes[0].curve.iter().map(|(t, v)| (*t, v.to_bits())).collect() };
    let figures = |e: &Execution| {
        let o = &e.outcomes[0];
        (
            o.returns.n,
            o.window,
            o.returns.sharpe.to_bits(),
            o.returns.max_drawdown.to_bits(),
            o.trades.annual_return.to_bits(),
            o.objective.to_bits(),
        )
    };
    let (all, rows0) = executed(None, Some(History::All));
    let a = &all.outcomes[0];
    assert_eq!(a.status, "completed");
    assert!(a.by_day && a.made_whole.is_none() && all.made_whole == 0, "the plan executed with --history all");
    assert!(
        a.returns.n > 20 && a.returns.n <= DAYS && a.curve.len() == a.returns.n + 1,
        "{} periods: not the window's days",
        a.returns.n
    );

    // The window run that keeps its reach: made once, the same days.
    let (kept, rows1) = executed(None, None);
    let k = &kept.outcomes[0];
    assert_eq!((k.status.as_str(), &k.run_id, k.made_whole.is_none(), k.by_day), ("completed", &a.run_id, true, true));
    assert_eq!((figures(&kept), bits(&kept)), (figures(&all), bits(&all)));
    common::assert_same_run_rows("the window run", &rows0, &rows1);

    // Halted behind its window and made again whole: it says so, and reports the days.
    let (made, rows2) = executed(Some(10 * DAY), None);
    let m = &made.outcomes[0];
    assert_eq!((m.status.as_str(), &m.run_id), ("completed", &a.run_id), "{:?}", m.warnings);
    let why = m.made_whole.as_deref().expect("the outcome made whole says so (made_whole)");
    assert!(why.contains(abt_wire::BEHIND_WINDOW), "{}", why);
    assert_eq!(made.made_whole, 1, "the execution counts the run made whole");
    assert!(m.by_day, "the outcome made whole reports by day");
    assert_eq!((figures(&made), bits(&made)), (figures(&all), bits(&all)));
    common::assert_same_run_rows("made whole", &rows0, &rows2);
    assert!(made.warnings.iter().any(|w| w.bias == "short-sample" && w.message.contains("years of days")), "{:?}", made.warnings);

    // Asked for the window, it stays halted, and reports nothing.
    let (window, _) = executed(Some(10 * DAY), Some(History::Window));
    let w = &window.outcomes[0];
    assert!(
        w.status.starts_with("halted(") && w.made_whole.is_none() && !w.by_day && w.returns.n == 0 && window.made_whole == 0,
        "{}",
        w.status
    );
}
