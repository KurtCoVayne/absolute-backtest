//! Plans executed (Q-2.2 to Q-2.6) over kernel services sharing one data
//! service, all in this process: a grid study with a trailing hold-out is
//! the old in-memory study to the bit (every point's metrics, the best
//! point, PBO, the surface, the sub-period Sharpe ratios and the deflated
//! Sharpe over the lineage's trials), and so is a walk-forward (its folds,
//! its efficiency, its stitched curve), the old study's values frozen in
//! `golden/study/` while it still computed them and these tests held the
//! two equal (ERRATA E-66); a block hold-out masks the blocks
//! out of the metrics and the ledgers and a reveal reports them alone; a
//! trailing reveal reports the tail; every run is a trial row, counted once
//! however often the plan runs over the same binding; π is in the run's id,
//! so another plan's run of the same point is another run, and a plan
//! renamed is the same plan; one kernel or four give the same outcomes;
//! `abt plan run` holds as many runs at once as it has kernels unless
//! `--threads` says otherwise, beside the runs a `ledger` step reads
//! (ERRATA E-179). A run keeps only its window while it runs unless a
//! `ledger` step reads it afterwards, `--history` says otherwise, or a
//! tuple received behind the window halts it, and then it is made again
//! whole (ERRATA E-180, E-181; a read behind the window does the same,
//! `tests/retention.rs`).

#![allow(clippy::result_large_err)]

use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use abt_data::service::DataService;
use abt_kernel::data::synthetic_daily;
use abt_kernel::kernel::service::KernelService;
use abt_kernel::kernel::{DataClient, RunError};
use abt_query::cli::Captured;
use abt_query::data::Data;
use abt_query::kernel::{History, Kernel, Program};
use abt_query::plan::exec::{execute, Endpoints, Execution, Kind, Options};
use abt_query::plan::{self, Plan};
use abt_tests as common;
use abt_wire::generated::abt::wire::KernelOp;
use abt_wire::rpc::{serve, Request, Responder, Service};
use abt_wire::transport::{channel_pair, Connection};
use abt_wire::{ErrorMessage, Layer, Message};

use abt_tests::{momentum as momentum_with, plan_program as program, plan_services as services, FRICTIONLESS};

/// The momentum book under the default execution block.
fn momentum(name: &str) -> String {
    momentum_with(name, "equity_default")
}

fn study(text: &str, name: &str) -> Plan {
    plan::plan(&plan::parse(text).unwrap(), name).unwrap()
}

fn run(p: &Plan, prog: &Program, data: &Data, kernels: &[Kernel], reveal: Option<&str>) -> Execution {
    let opts = Options {
        threads: 3,
        reveal: reveal.map(str::to_string),
        ..Options::default()
    };
    execute(p, prog, &Endpoints { data, kernels }, &opts).unwrap_or_else(|e| panic!("{}: {}", p.name, e))
}

fn json<T: serde::Serialize>(x: &T) -> String {
    serde_json::to_string(x).unwrap()
}

/// A plan executed over services of its own holding `ds`, its runs keeping
/// the history `history` says (`None`: what the plan reads of each).
fn executed(p: &Plan, src: &str, ds: &abt_kernel::kernel::Dataset, history: Option<History>) -> (Data, Result<Execution, String>) {
    let (data, kernels) = services(&common::program(src, &p.name), ds, 1);
    let opts = Options { history, ..Options::default() };
    let ex = execute(p, &program(src, &p.name), &Endpoints { data: &data, kernels: &kernels }, &opts).map_err(|e| e.to_string());
    (data, ex)
}

/// The stored rows a run of the execution dropped behind its horizon, from
/// the report it wrote.
fn rows_dropped(data: &Data, ex: &Execution, step: &str) -> u64 {
    let o = ex.outcomes.iter().find(|o| o.step == step).unwrap_or_else(|| panic!("no run of step `{}`", step));
    assert_eq!(o.status, "completed", "{}", step);
    let run = abt_query::run::Run::read(data, &o.run_id).unwrap();
    run.report["stats"]["trimmed_rows"]
        .as_u64()
        .unwrap_or_else(|| panic!("{}: the stats row: {:?}", step, run.report.get("stats")))
}

/// The history a plan's runs keep (ERRATA E-180): a run a `ledger` step
/// reads afterwards, by a query of the run the kernel holds, is asked with
/// its whole history, and every other run with only its window, whose
/// outputs are all the plan reads. `--history all` keeps every run whole,
/// with the same outcomes; `--history window` keeps only every run's
/// window, which the ledger step's query cannot read: the plan is refused
/// with the reason before any run is made.
#[test]
fn a_run_a_ledger_step_reads_keeps_its_history_and_every_other_run_only_its_window() {
    let src = momentum_with("kept", FRICTIONLESS);
    let ds = synthetic_daily(&["AAA", "BBB", "CCC", "DDD"], (2022, 1, 3), 600, 5);
    let p = study(
        "study kept { program kept\n steps { run main\n run other at { n = 1 }\n ledger rows: momentum of main into momentum_rows } }",
        "kept",
    );
    let (data, ex) = executed(&p, &src, &ds, None);
    let ex = ex.unwrap();
    assert_eq!(rows_dropped(&data, &ex, "main"), 0, "the run the ledger step reads keeps its history");
    assert!(rows_dropped(&data, &ex, "other") > 0, "a run nothing queries afterwards keeps only its window");
    assert_eq!(ex.ledgers.len(), 1);
    let ledger = abt_query::relation::read(&data, &ex.ledgers[0].1).unwrap().expect("the ledger the step wrote");
    assert!(ledger.num_rows() > 500, "{} rows of the ledger", ledger.num_rows());

    let (data_all, all) = executed(&p, &src, &ds, Some(History::All));
    let all = all.unwrap();
    assert_eq!((rows_dropped(&data_all, &all, "main"), rows_dropped(&data_all, &all, "other")), (0, 0));
    assert_eq!(json(&all.outcomes), json(&ex.outcomes), "the outcomes do not follow the history the runs keep");
    assert_eq!(abt_query::relation::read(&data_all, &all.ledgers[0].1).unwrap().unwrap().num_rows(), ledger.num_rows());

    // Refused before any run is made (`exec::history_fits`), naming the
    // step: no run is in the store, where the refusal of the kernel at the
    // ledger step's query came after every run and before any trial row.
    let (data_window, window) = executed(&p, &src, &ds, Some(History::Window));
    let refused = window.map(|_| ()).expect_err("a ledger step over a run that keeps only its window");
    assert!(
        refused.contains("step `rows`") && refused.contains("keeps only its window") && refused.contains("history `all`"),
        "{}",
        refused
    );
    assert_eq!(data_window.relations("kernel.", ".report").unwrap(), vec![], "runs were made before the refusal");
    assert!(abt_query::plan::exec::history_fits(&p, None).is_ok() && abt_query::plan::exec::history_fits(&p, Some(History::All)).is_ok());
}

/// A run that keeps only its window halts when a tuple is received so long
/// after its bar that the run no longer holds what the bar read (ERRATA
/// E-181). The plan did not ask for the window: the run is made again with
/// its whole history, under the same id, and the outcome is the one of the
/// plan executed with `--history all`, with a warning that says what
/// happened. Under `--history window` the run stays halted, with the
/// reason.
#[test]
fn a_run_halted_by_a_tuple_received_behind_its_window_is_made_again_with_its_whole_history() {
    let src = momentum_with("belated", FRICTIONLESS);
    let mut ds = synthetic_daily(&["AAA", "BBB", "CCC", "DDD"], (2022, 1, 3), 600, 5);
    // One close of the market's 400th day, received 45 days after it.
    let mut days: Vec<i64> = ds.facts["close"].iter().filter_map(|tu| tu[1].as_time()).collect();
    days.sort_unstable();
    days.dedup();
    let closes = std::mem::take(ds.facts.get_mut("close").unwrap());
    let mut late = 0;
    for tu in closes {
        if late == 0 && tu[1].as_time() == Some(days[400]) {
            ds.add_available("close", tu, days[400] + 45 * 86_400_000_000_000);
            late += 1;
        } else {
            ds.add("close", tu);
        }
    }
    assert_eq!(late, 1);
    let p = study("study belated { program belated\n steps { run main } }", "belated");
    let (data, ex) = executed(&p, &src, &ds, None);
    let ex = ex.unwrap();
    let o = &ex.outcomes[0];
    assert_eq!(o.status, "completed");
    assert_eq!(rows_dropped(&data, &ex, "main"), 0, "the run was made again with its whole history");
    let said: Vec<&str> = o.warnings.iter().map(|w| w.message.as_str()).filter(|m| m.contains("made again with its whole history")).collect();
    assert!(said.len() == 1 && said[0].contains(abt_wire::LATE_BEHIND_WINDOW), "{:?}", o.warnings);

    let (_, all) = executed(&p, &src, &ds, Some(History::All));
    let all = all.unwrap();
    let a = &all.outcomes[0];
    assert!(a.warnings.iter().all(|w| !w.message.contains("made again")), "{:?}", a.warnings);
    assert_eq!((&o.run_id, &o.binding), (&a.run_id, &a.binding));
    assert_eq!((json(&o.returns), json(&o.trading), json(&o.trades)), (json(&a.returns), json(&a.trading), json(&a.trades)));
    assert_eq!(
        o.curve.iter().map(|(t, v)| (*t, v.to_bits())).collect::<Vec<_>>(),
        a.curve.iter().map(|(t, v)| (*t, v.to_bits())).collect::<Vec<_>>()
    );
    assert!(o.curve.len() > 500, "{} bars of the curve", o.curve.len());

    let (_, window) = executed(&p, &src, &ds, Some(History::Window));
    let halted = match window {
        Ok(ex) => ex.outcomes[0].status.clone(),
        Err(e) => e,
    };
    assert!(halted.contains(abt_wire::LATE_BEHIND_WINDOW) && halted.contains("--history all"), "{}", halted);
}

#[test]
fn a_grid_plan_is_the_old_study_to_the_bit() {
    let src = momentum("studied");
    let prog = common::program(&src, "studied");
    let ds = synthetic_daily(&["AAA", "BBB", "CCC", "DDD", "SPY"], (2022, 1, 3), 700, 5);
    let (data, kernels) = services(&prog, &ds, 2);
    let p = study("study studied { program studied\n grid { n = 1, 2, 3 }\n holdout trailing:1y\n objective sharpe }", "studied");
    let ex = run(&p, &program(&src, "studied"), &data, &kernels, None);
    assert_eq!(ex.outcomes.len(), 3);
    assert!(ex.outcomes.iter().all(|n| n.kind == Kind::Trial));
    let g = &ex.grids[0];
    assert_eq!(ex.trials, 3);
    // The old study's embargo, every point's metrics, the best point, PBO,
    // the surface, the sub-periods and the deflated Sharpe ratio.
    common::golden_json(
        "study/grid",
        &serde_json::json!({
            "embargo": { "intervals": ex.embargo.intervals, "truncates": ex.embargo.truncates },
            "points": ex.outcomes.iter().map(|o| serde_json::json!({ "point": o.point, "returns": o.returns, "trading": o.trading })).collect::<Vec<_>>(),
            "best": g.best,
            "pbo": g.pbo,
            "surface": g.surface,
            "subperiods": g.subperiods,
            "dsr": ex.dsr,
        }),
    );
    // The trials are rows of the data layer, and the plan pins its binding.
    let counted = plan::lineage::trials(&data, &ex.lineage).unwrap();
    assert_eq!((counted.count, counted.by_kind.get("trial").copied()), (3, Some(3)));
    // Every run's binding (its point is in it) is the plan's, pinned.
    let plans = plan::trials::read_plans(&data).unwrap();
    assert!(ex.outcomes.iter().all(|o| plans[&ex.hash].bindings.contains(&o.binding)), "{:?}", plans[&ex.hash].bindings);
    let stored = plan::trials::outcomes(&data, &ex.hash).unwrap();
    assert_eq!(stored.iter().filter(|s| s.best).count(), 1);
}

#[test]
fn a_walk_forward_plan_is_the_old_walk_forward() {
    let src = momentum_with("walked", FRICTIONLESS);
    let prog = common::program(&src, "walked");
    let ds = synthetic_daily(&["AAA", "BBB", "CCC", "DDD"], (2022, 1, 3), 520, 6);
    let (data, kernels) = services(&prog, &ds, 1);
    let p = study("study walked { program walked\n grid { n = 1, 2 }\n walk_forward anchored:12mo:6mo }", "walked");
    assert_eq!(p.steps.iter().map(|s| s.kind()).collect::<Vec<_>>(), vec!["grid", "walk_forward", "report"]);
    let ex = run(&p, &program(&src, "walked"), &data, &kernels, None);
    let wf = &ex.walk_forwards[0];
    // The old walk-forward's folds, efficiency and stitched curve.
    common::golden_json(
        "study/walk_forward",
        &serde_json::json!({ "folds": wf.folds, "efficiency": wf.efficiency, "out_of_sample": wf.out_of_sample }),
    );
    // Two grid points, and per fold two train runs and one test: eight
    // trials, each a run of its own.
    assert_eq!(ex.outcomes.len(), 2 + 2 * 3);
    assert_eq!(ex.trials, 8);
    assert_eq!(ex.outcomes.iter().filter(|o| o.fold.as_ref().is_some_and(|f| f.phase == "test")).count(), 2);
    let ids: std::collections::BTreeSet<&str> = ex.outcomes.iter().map(|o| o.run_id.as_str()).collect();
    assert_eq!(ids.len(), 8, "π makes every fold's run a run of its own");
}

#[test]
fn a_block_hold_out_masks_its_blocks_and_a_reveal_reports_them() {
    let src = momentum_with("blocked", FRICTIONLESS);
    let prog = common::program(&src, "blocked");
    let ds = synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 500, 4);
    let (data, kernels) = services(&prog, &ds, 1);
    let text = "study blocked { program blocked\n holdout blocks:2:2mo:3\n steps { run main observe selected\n reveal final of main } }";
    let p = study(text, "blocked");
    let pg = program(&src, "blocked");
    let ex = run(&p, &pg, &data, &kernels, None);
    assert!(!ex.embargo.truncates);
    assert_eq!(ex.embargo.intervals.len(), 2);
    assert_eq!(ex.outcomes.len(), 1, "a plain execution reveals nothing");
    let o = &ex.outcomes[0];
    let run = abt_query::run::Run::read(&data, &o.run_id).unwrap();
    // The run crosses the blocks; its metrics leave them out.
    assert_eq!(run.book.len(), 500);
    let blocked = run.book.iter().filter(|b| ex.embargo.contains(b.t)).count();
    assert!(blocked > 20, "{}", blocked);
    assert_eq!(o.returns.n + 1, 500 - blocked);
    // Its ledger is written outside the blocks only.
    let ledger = abt_query::relation::read(&data, &format!("kernel.{}.ledger.selected", o.run_id)).unwrap().unwrap();
    let bars = abt_query::relation::ints(&ledger, "bar").unwrap();
    assert!(!bars.is_empty() && bars.iter().flatten().all(|t| !ex.embargo.contains(*t)));
    // The reveal reports the blocks only, as a reveal.
    let r = run_reveal(&p, &pg, &data, &kernels, "final");
    assert_eq!(r.outcomes.len(), 1);
    assert_eq!(r.outcomes[0].kind, Kind::Reveal);
    assert_eq!(r.outcomes[0].returns.n + 1, blocked);
    assert_eq!(r.outcomes[0].point, o.point);
    let counted = plan::lineage::trials(&data, &ex.lineage).unwrap();
    assert_eq!(counted.by_kind.get("reveal"), Some(&1));
    // A plan without a hold-out has nothing to reveal.
    let open = plan::parse("study open { program blocked\n steps { run main\n reveal final of main } }").unwrap();
    assert!(plan::plan(&open, "open").is_err_and(|e| e.contains("nothing to reveal")));
}

fn run_reveal(p: &Plan, prog: &Program, data: &Data, kernels: &[Kernel], step: &str) -> Execution {
    run(p, prog, data, kernels, Some(step))
}

#[test]
fn a_trailing_reveal_reports_the_embargoed_tail() {
    let src = momentum_with("tailed", FRICTIONLESS);
    let prog = common::program(&src, "tailed");
    let ds = synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 600, 9);
    let (data, kernels) = services(&prog, &ds, 1);
    let p = study(
        "study tailed { program tailed\n holdout trailing:1y\n grid { n = 1, 2 }\n steps { grid main\n reveal final of best(main) } }",
        "tailed",
    );
    let pg = program(&src, "tailed");
    // A reveal before the plan ran names no committed point.
    let opts = Options {
        reveal: Some("final".into()),
        ..Options::default()
    };
    assert!(execute(&p, &pg, &Endpoints { data: &data, kernels: &kernels }, &opts).is_err_and(|e| e.to_string().contains("has not run step")));
    let ex = run(&p, &pg, &data, &kernels, None);
    let start = ex.embargo.start().unwrap();
    // Every run stops before the embargo.
    for o in &ex.outcomes {
        let run = abt_query::run::Run::read(&data, &o.run_id).unwrap();
        assert!(run.book.iter().all(|b| b.t < start), "{}", o.run_id);
    }
    let best = ex.outcomes[ex.grids[0].runs[ex.grids[0].best]].clone();
    let r = run_reveal(&p, &pg, &data, &kernels, "final");
    let revealed = &r.outcomes[0];
    assert_eq!(revealed.point, best.point, "the reveal runs the grid's best point");
    let run = abt_query::run::Run::read(&data, &revealed.run_id).unwrap();
    assert_eq!(run.book.len(), 600, "the reveal runs the whole sample");
    let tail = run.book.iter().filter(|b| b.t >= start).count();
    assert_eq!(revealed.returns.n + 1, tail);
}

#[test]
fn every_run_is_a_trial_counted_once_and_pi_is_in_its_id() {
    let src = momentum_with("counted", FRICTIONLESS);
    let prog = common::program(&src, "counted");
    let ds = synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 300, 2);
    let (data, kernels) = services(&prog, &ds, 1);
    let pg = program(&src, "counted");
    let text = "study a { program counted\n grid { n = 1, 2 } }";
    let a = run(&study(text, "a"), &pg, &data, &kernels, None);
    assert_eq!(a.trials, 2);
    assert!(a.warnings.iter().any(|w| w.bias == "out-of-sample"), "{:?}", a.warnings);
    assert!(a.warnings.iter().any(|w| w.bias == "short-sample"), "{:?}", a.warnings);
    // The same plan again over the same binding: the same runs, no new trial.
    let again = run(&study(text, "a"), &pg, &data, &kernels, None);
    assert_eq!(again.outcomes.iter().map(|o| &o.run_id).collect::<Vec<_>>(), a.outcomes.iter().map(|o| &o.run_id).collect::<Vec<_>>());
    assert_eq!(again.trials, 2);
    // The plan renamed is the same plan: the same hash, the same runs.
    let renamed = run(&study(&text.replace("study a", "study b"), "b"), &pg, &data, &kernels, None);
    assert_eq!(renamed.hash, a.hash);
    assert_eq!(renamed.outcomes[0].run_id, a.outcomes[0].run_id);
    // Another plan's run of the same point is another run, and a trial.
    let other = run(&study("study c { program counted\n holdout trailing:1y\n grid { n = 1, 2 } }", "c"), &pg, &data, &kernels, None);
    assert_ne!(other.hash, a.hash);
    assert!(other.outcomes.iter().all(|o| !a.outcomes.iter().any(|x| x.run_id == o.run_id)));
    assert_eq!(other.trials, 4);
    // A run outside any plan counts too (Proposition Q-2.2).
    let r = abt_query::kernel::RunRequest {
        point: vec![("n".into(), "3".into())],
        ..Default::default()
    };
    let ran = kernels[0].run(&pg, &r).unwrap();
    assert_eq!(ran.status, "completed");
    let counted = plan::lineage::trials(&data, &a.lineage).unwrap();
    assert_eq!(counted.count, 5);
    assert_eq!(counted.by_kind.get("run"), Some(&1));
    // The plans pin their binding; dropping one keeps the pin the other
    // holds.
    let plans = plan::trials::read_plans(&data).unwrap();
    assert_eq!(plans.len(), 2);
    let dropped = plan::trials::drop_plan(&data, &a.hash).unwrap();
    assert!(a.outcomes.iter().all(|o| dropped.bindings.contains(&o.binding)));
    assert_eq!(plan::trials::read_plans(&data).unwrap().keys().collect::<Vec<_>>(), vec![&other.hash]);
    assert_eq!(plan::lineage::trials(&data, &a.lineage).unwrap().count, 5, "a dropped plan's trials stay");
}

#[test]
fn a_near_copy_joins_the_lineage_and_a_dispute_is_a_row() {
    let src = momentum_with("original", FRICTIONLESS);
    let prog = common::program(&src, "original");
    let ds = synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 300, 2);
    let (data, kernels) = services(&prog, &ds, 1);
    let a = run(&study("study a { program original }", "a"), &program(&src, "original"), &data, &kernels, None);
    // One rule added: most rules are the original's.
    let copy = momentum_with("copy", FRICTIONLESS).replace(
        "    rel n_selected(@T, N: Count)",
        "    rel unused(@T, N: Count)\n    unused(T, N) :- bar(T), N = count(A) over (universe(A, T)) within (T).\n    rel n_selected(@T, N: Count)",
    );
    let b = run(&study("study b { program copy }", "b"), &program(&copy, "copy"), &data, &kernels, None);
    assert_ne!(b.program_hash, a.program_hash);
    assert_eq!(b.lineage, a.lineage, "the copy joins the original's lineage");
    assert!(b.warnings.iter().any(|w| w.bias == "data-snooping" && w.message.contains("original")), "{:?}", b.warnings);
    assert_eq!(b.trials, 2, "the lineage's trials count both");
    let d = plan::lineage::dispute(&data, &b.program_hash, "a different idea", 1).unwrap();
    assert_eq!(d.lineage, a.lineage);
    assert_eq!(plan::lineage::disputes(&data).unwrap(), vec![d]);
    assert!(plan::lineage::dispute(&data, "nowhere", "?", 2).is_err());
}

#[test]
fn one_kernel_or_four_give_the_same_outcomes() {
    let src = momentum_with("parallel", FRICTIONLESS);
    let prog = common::program(&src, "parallel");
    let ds = synthetic_daily(&["AAA", "BBB", "CCC", "DDD"], (2022, 1, 3), 400, 3);
    let p = study("study g { program parallel\n grid { n = 1, 2, 3; lookback = 2mo, 3mo } }", "g");
    let pg = program(&src, "parallel");
    let (d1, k1) = services(&prog, &ds, 1);
    let one = run(&p, &pg, &d1, &k1, None);
    let (d4, k4) = services(&prog, &ds, 4);
    let four = run(&p, &pg, &d4, &k4, None);
    assert_eq!(one.outcomes.len(), 6);
    for (a, b) in one.outcomes.iter().zip(&four.outcomes) {
        assert_eq!(a.run_id, b.run_id);
        assert_eq!(json(&a.returns), json(&b.returns));
        assert_eq!(json(&a.trading), json(&b.trading));
    }
    assert_eq!(json(&one.grids), json(&four.grids));
}

// ---- how many runs a plan holds at once (ERRATA E-179) ----

/// How long a run nothing joins waits before it goes on alone: the bound of
/// a failing case, which no passing case reaches.
const ALONE: Duration = Duration::from_secs(20);

/// The runs a pool's kernels hold, counted across the pool.
#[derive(Default)]
struct Count {
    now: usize,
    most: usize,
    /// Whether `meet` runs were once held together.
    met: bool,
}

/// What a pool's kernels hold: the runs asked of them and not yet released.
struct Held {
    count: Mutex<Count>,
    together: Condvar,
    /// The first runs wait for each other until this many are held, so that
    /// runs asked for together are counted together whatever the scheduler
    /// does.
    meet: usize,
}

impl Held {
    fn asked(&self) {
        let mut c = self.count.lock().unwrap();
        c.now += 1;
        c.most = c.most.max(c.now);
        if c.now >= self.meet {
            c.met = true;
            self.together.notify_all();
        }
        drop(self.together.wait_timeout_while(c, ALONE, |c| !c.met).unwrap());
    }

    fn released(&self) {
        self.count.lock().unwrap().now -= 1;
    }

    /// The most runs held at once and whether `meet` were held together,
    /// once the plan has ended and released every run.
    fn most(&self, what: &str) -> (usize, bool) {
        let c = self.count.lock().unwrap();
        assert_eq!(c.now, 0, "{}: every run is released when the plan ends", what);
        (c.most, c.met)
    }
}

/// A kernel service of the pool, counted: it holds a run, with the history
/// the run reads, from the request for it to the request that releases it.
/// Both are counted as they arrive, before the kernel answers: the plan's
/// worker asks for its next run only after the release is answered, so a
/// count taken after the answer would run behind it.
struct Counted {
    kernel: Arc<KernelService>,
    held: Arc<Held>,
}

impl Service for Counted {
    fn layer(&self) -> Layer {
        self.kernel.layer()
    }

    fn handle(&self, request: Request, out: &Responder) -> Result<(), ErrorMessage> {
        let (run, release) = match &request.message {
            Message::KernelRequest(r) => (matches!(r.op, KernelOp::Run), matches!(r.op, KernelOp::Control) && r.what.as_deref() == Some("release")),
            _ => (false, false),
        };
        if run {
            self.held.asked();
        }
        if release {
            self.held.released();
        }
        self.kernel.handle(request, out)
    }
}

/// A grid of four points, so that a pool of three can be asked for more
/// runs than it has kernels. No `ledger` step reads a run of it, so every
/// run is released when it ends: what the pool holds is what the plan asks
/// for at once (a run a `ledger` step reads stays held until the plan ends,
/// beside those).
const PACED: &str = "study paced { program paced\n grid { n = 1, 2, 3, 4 } }";

/// The momentum book `paced` and a data service holding its market.
fn paced_market() -> (String, Arc<DataService>) {
    let src = momentum_with("paced", FRICTIONLESS);
    let ds = synthetic_daily(&["AAA", "BBB", "CCC", "DDD", "SPY"], (2022, 1, 3), 300, 2);
    let svc = abt::serve_dataset(&ds, &common::program(&src, "paced")).unwrap();
    (src, svc)
}

/// A pool of `kernels` counted kernel services reaching `svc`, each served
/// in this process: a connection to each, and what the pool holds.
fn counted_pool(svc: &Arc<DataService>, kernels: usize, meet: usize) -> (Vec<Connection>, Arc<Held>) {
    let held = Arc::new(Held {
        count: Mutex::default(),
        together: Condvar::new(),
        meet,
    });
    let pool = (0..kernels)
        .map(|_| {
            let s = svc.clone();
            let kernel = KernelService::new(Arc::new(move || abt::connect_data(&s).map_err(RunError::Config).and_then(DataClient::connect)));
            let counted: Arc<dyn Service> = Arc::new(Counted { kernel, held: held.clone() });
            let (client, server) = channel_pair(1024);
            std::thread::spawn(move || {
                let _ = serve(server, counted);
            });
            client
        })
        .collect();
    (pool, held)
}

/// `abt plan run --json WORDS` of the grid over a pool of `kernels` counted
/// kernel services, as the command line and the query service run it
/// (`cli::plan_served`: the words parsed, the executor's options made of
/// them): the most runs the pool held at once, whether `meet` were held
/// together, and every outcome's run and returns as printed.
fn held_by_a_plan_run(kernels: usize, words: &[&str], meet: usize) -> (usize, bool, Vec<String>) {
    let (src, svc) = paced_market();
    let (pool, held) = counted_pool(&svc, kernels, meet);
    let mut raw = vec!["run".to_string(), "--json".to_string()];
    raw.extend(words.iter().map(|w| w.to_string()));
    let mut io = Captured::default();
    let status = abt_query::cli::plan_served(&raw, PACED, program(&src, "paced"), abt::connect_data(&svc).unwrap(), pool, &mut io);
    assert_eq!(status, 0, "{:?}: {}", words, io.err);
    let ex: serde_json::Value = serde_json::from_str(&io.out).unwrap_or_else(|e| panic!("{}: {}", e, io.out));
    let outcomes: Vec<String> = ex["outcomes"].as_array().expect("outcomes").iter().map(|o| format!("{} {}", o["run_id"], o["returns"])).collect();
    assert_eq!(outcomes.len(), 4, "{}", io.out);
    let (most, met) = held.most(&format!("{} kernels, {:?}", kernels, words));
    (most, met, outcomes)
}

/// E-179: `abt plan run` asks for as many runs at once as it has kernels.
/// One kernel (the pipeline's `--kernels 1`, and the front's default) holds
/// one run, with its history, at a time; a pool of three holds three, and no
/// more though the grid has four points. The outcomes are the same.
#[test]
fn a_plan_run_holds_as_many_runs_at_once_as_it_has_kernels() {
    let (most, _, one) = held_by_a_plan_run(1, &[], 1);
    assert_eq!(most, 1, "one kernel holds one run at a time");
    let (most, together, three) = held_by_a_plan_run(3, &[], 3);
    assert!(together, "a pool of three kernels was never asked for three runs at once");
    assert_eq!(most, 3, "a pool of three kernels holds three runs at once");
    assert_eq!(one, three);
}

/// `--threads N` still says how many runs are asked for at once, whatever
/// the kernels: three at once of one kernel, one at a time of three.
#[test]
fn threads_on_a_plan_run_says_how_many_runs_are_held_at_once_whatever_the_kernels() {
    let (most, together, wide) = held_by_a_plan_run(1, &["--threads", "3"], 3);
    assert!(together, "--threads 3 never asked one kernel for three runs at once");
    assert_eq!(most, 3, "--threads 3 on one kernel");
    let (most, _, narrow) = held_by_a_plan_run(3, &["--threads", "1"], 1);
    assert_eq!(most, 1, "--threads 1 on three kernels");
    assert_eq!(wide, narrow);
}

/// A caller of the executor that does not say how many runs it asks for at
/// once (`Options::default()`) asks for one, on a pool of any size: the
/// default knows no pool, and one history is what any pool can hold.
#[test]
fn the_executors_default_asks_for_one_run_at_a_time_on_any_pool() {
    let (src, svc) = paced_market();
    let (pool, held) = counted_pool(&svc, 3, 1);
    let kernels: Vec<Kernel> = pool.into_iter().map(|c| Kernel::connect(c).unwrap()).collect();
    let data = Data::connect(abt::connect_data(&svc).unwrap()).unwrap();
    let ex = execute(&study(PACED, "paced"), &program(&src, "paced"), &Endpoints { data: &data, kernels: &kernels }, &Options::default()).unwrap();
    assert_eq!(ex.outcomes.len(), 4);
    assert_eq!(held.most("the default on three kernels").0, 1);
}

/// E-179 bounds the runs a plan asks for at once, not every run a kernel
/// holds. A run a `ledger` step reads is not released when it ends: one
/// kernel holds it, with its history, beside each run of the grid in turn,
/// and releases it when the plan ends.
#[test]
fn a_run_a_ledger_step_reads_stays_held_beside_the_runs_asked_for() {
    let (src, svc) = paced_market();
    let text = "study paced { program paced\n grid { n = 1, 2, 3, 4 }\n steps { run base\n grid main\n ledger picks: selected of base into picks } }";
    let (pool, held) = counted_pool(&svc, 1, 1);
    let raw = ["run".to_string(), "--json".to_string()];
    let mut io = Captured::default();
    let status = abt_query::cli::plan_served(&raw, text, program(&src, "paced"), abt::connect_data(&svc).unwrap(), pool, &mut io);
    assert_eq!(status, 0, "{}", io.err);
    let ex: serde_json::Value = serde_json::from_str(&io.out).unwrap_or_else(|e| panic!("{}: {}", e, io.out));
    assert_eq!(ex["outcomes"].as_array().expect("outcomes").len(), 5, "{}", io.out);
    assert_eq!(ex["ledgers"].as_array().expect("ledgers").len(), 1, "{}", io.out);
    assert_eq!(held.most("one kernel, a run a ledger step reads").0, 2, "the run the ledger reads and one run of the grid at a time");
}
