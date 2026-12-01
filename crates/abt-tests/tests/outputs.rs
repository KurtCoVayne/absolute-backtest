//! The run's outputs (K-7.1, P-4): every relation a run writes under
//! `kernel.<run>.*` reads back through the data layer as the run holds it;
//! a halted run writes what it has, with `status = halted(reason)`; an
//! observed relation's ledger is its extension at every bar of the run, its
//! stuck instances flagged rather than halting the run; a run that takes
//! checkpoints writes its outputs incrementally at each.

#![allow(clippy::result_large_err)]

use abt_kernel::kernel::{on_kernel_thread, outputs, replay, CheckpointEvery, DataClient, EventKind, ExecConfig, Replay, RunError, RunResult, SimExecutor};
use abt_tests as common;
use abt_tests::{golden_inputs, run_writing, StrategyParts};
use abt_wire::generated::abt::wire::{QueryForm, Scan, View};
use arrow::array::{Array, AsArray, RecordBatch};
use arrow::datatypes::{Float64Type, TimestampNanosecondType, UInt64Type};

/// A relation of the store, every row, in the store's order (t, identity).
fn scan(client: &DataClient, relation: &str) -> RecordBatch {
    let view = View {
        versions: None,
        binding: None,
        as_of_seq: None,
    };
    let form = QueryForm::Scan(Box::new(Scan {
        relation: relation.to_string(),
        t0: i64::MIN,
        t1: i64::MAX,
        predicate: None,
        columns: None,
    }));
    let batches = client.query(&view, form).unwrap_or_else(|e| panic!("{}: {}", relation, e));
    // A relation without rows answers no batch.
    let Some(schema) = batches.first().map(|b| b.schema()) else {
        return RecordBatch::new_empty(std::sync::Arc::new(arrow::datatypes::Schema::empty()));
    };
    arrow::compute::concat_batches(&schema, &batches).unwrap()
}

fn nums(b: &RecordBatch, col: &str) -> Vec<Option<f64>> {
    let a = b.column_by_name(col).unwrap_or_else(|| panic!("no column {}", col)).as_primitive::<Float64Type>();
    (0..a.len()).map(|i| (!a.is_null(i)).then(|| a.value(i))).collect()
}

fn ids(b: &RecordBatch, col: &str) -> Vec<Option<u64>> {
    let a = b.column_by_name(col).unwrap_or_else(|| panic!("no column {}", col)).as_primitive::<UInt64Type>();
    (0..a.len()).map(|i| (!a.is_null(i)).then(|| a.value(i))).collect()
}

fn times(b: &RecordBatch, col: &str) -> Vec<i64> {
    let a = b.column_by_name(col).unwrap_or_else(|| panic!("no column {}", col)).as_primitive::<TimestampNanosecondType>();
    (0..a.len()).map(|i| a.value(i)).collect()
}

/// A label or a text column's values (a label answers as a dictionary).
fn texts(b: &RecordBatch, col: &str) -> Vec<Option<String>> {
    let c = b.column_by_name(col).unwrap_or_else(|| panic!("no column {}", col));
    let c = arrow::compute::cast(c, &arrow::datatypes::DataType::Utf8).unwrap();
    let s = c.as_string::<i32>();
    (0..s.len()).map(|i| (!s.is_null(i)).then(|| s.value(i).to_string())).collect()
}

fn bytes(b: &RecordBatch, col: &str) -> Vec<Option<String>> {
    let a = b.column_by_name(col).unwrap_or_else(|| panic!("no column {}", col)).as_binary::<i32>();
    (0..a.len()).map(|i| (!a.is_null(i)).then(|| String::from_utf8(a.value(i).to_vec()).unwrap())).collect()
}

fn bools(b: &RecordBatch, col: &str) -> Vec<Option<bool>> {
    let a = b.column_by_name(col).unwrap_or_else(|| panic!("no column {}", col)).as_boolean();
    (0..a.len()).map(|i| (!a.is_null(i)).then(|| a.value(i))).collect()
}

/// The rows of a relation in the order of a column of sequence numbers.
fn by_seq(b: &RecordBatch) -> RecordBatch {
    let seq = b.column_by_name("seq").unwrap();
    let order = arrow::compute::sort_to_indices(seq, None, None).unwrap();
    arrow::compute::take_record_batch(b, &order).unwrap()
}

#[test]
fn every_relation_reads_back_as_the_run_holds_it() {
    for name in ["sma_crossover", "dividend_capture", "pairs_trading"] {
        let (prog, ds) = golden_inputs(&common::corpus_dir().join("strategies").join(format!("{}.dsl", name))).unwrap();
        let client = common::client(&prog, &ds);
        let r = run_writing(&prog, &client, ExecConfig::from_program(&prog)).unwrap();
        let run = r.run_id.clone();
        assert_eq!(run.len(), 64, "{}: the run id", name);
        let rel = |n: &str| scan(&client, &format!("kernel.{}.{}", run, n));
        // The event log, every event in the order of the log.
        let ev = by_seq(&rel("events"));
        assert_eq!(ev.num_rows(), r.events.len(), "{}", name);
        assert_eq!(ids(&ev, "seq"), r.events.iter().map(|e| Some(e.seq)).collect::<Vec<_>>());
        assert_eq!(texts(&ev, "kind"), r.events.iter().map(|e| Some(e.kind.name().to_string())).collect::<Vec<_>>());
        assert_eq!(nums(&ev, "cash_flow"), r.events.iter().map(|e| e.cash_flow).collect::<Vec<_>>());
        // The log's cash flows fold from the initial capital to the final cash.
        let cash = nums(&ev, "cash_flow").iter().flatten().fold(ExecConfig::from_program(&prog).initial_cash, |c, f| c + f);
        assert!((cash - r.final_cash).abs() <= 1e-9 * r.final_cash.abs().max(1.0), "{}: {} vs {}", name, cash, r.final_cash);
        // The book at every decision barrier.
        let book = rel("book");
        assert_eq!(times(&book, "t"), r.exposure.iter().map(|x| x.t).collect::<Vec<_>>(), "{}", name);
        assert_eq!(nums(&book, "nav"), r.exposure.iter().map(|x| Some(x.equity)).collect::<Vec<_>>());
        assert_eq!(nums(&book, "receivables"), r.exposure.iter().map(|x| Some(x.receivables)).collect::<Vec<_>>());
        assert_eq!(rel("holdings").num_rows(), r.holdings.len(), "{}", name);
        // The projections.
        let dec = by_seq(&rel("decisions"));
        assert_eq!(dec.num_rows(), r.decisions.len(), "{}", name);
        assert_eq!(nums(&dec, "amount"), r.decisions.iter().map(|d| Some(d.decision.amount)).collect::<Vec<_>>());
        assert_eq!(texts(&dec, "ctor"), r.decisions.iter().map(|d| Some(d.decision.ctor.resolved_name().to_string())).collect::<Vec<_>>());
        let fills = by_seq(&rel("fills"));
        assert_eq!(fills.num_rows(), r.fills.len(), "{}", name);
        assert_eq!(nums(&fills, "price"), r.fills.iter().map(|f| Some(f.price)).collect::<Vec<_>>());
        assert_eq!(nums(&fills, "quantity"), r.fills.iter().map(|f| Some(f.quantity)).collect::<Vec<_>>());
        // A fill's instrument is the event's.
        let fill_events: Vec<Option<u64>> = ev
            .column_by_name("kind")
            .map(|_| {
                texts(&ev, "kind")
                    .iter()
                    .zip(ids(&ev, "instrument"))
                    .filter(|(k, _)| matches!(k.as_deref(), Some("fill" | "partial_fill")))
                    .map(|(_, i)| i)
                    .collect()
            })
            .unwrap();
        assert_eq!(ids(&fills, "instrument"), fill_events);
        assert_eq!(rel("coverage").num_rows(), r.coverage.len(), "{}", name);
        // The contract with the run's statuses.
        let k = rel("contract");
        assert_eq!(k.num_rows(), r.contract.clauses.len());
        for (clause, status) in texts(&k, "clause").iter().zip(texts(&k, "status")) {
            let c = r.contract.get(clause.as_deref().unwrap()).unwrap();
            let word = c.status.to_string().split(|ch: char| !(ch.is_alphanumeric() || ch == '_')).next().unwrap().to_string();
            assert_eq!(status.unwrap(), word, "{}: {}", name, c.id);
        }
        // β with the program's hash and normal form.
        let b = rel("binding");
        assert!(b.num_rows() >= 2, "{}", name);
        let nir = abt_kernel::compiler::normalise(&prog);
        assert!(texts(&b, "program_hash").iter().all(|h| h.as_deref() == Some(nir.hash.as_str())));
        assert!(texts(&b, "relation").iter().any(|r| r.as_deref().is_some_and(|r| r.ends_with(".close"))), "{}", name);
        let plans = rel("plans");
        assert_eq!(plans.num_rows(), prog.rules.iter().map(|r| r.body.len()).sum::<usize>(), "{}", name);
        assert_eq!(rel("late").num_rows(), r.late.len());
        let report = rel("report");
        let keys = texts(&report, "key");
        let status = keys.iter().position(|k| k.as_deref() == Some("status")).unwrap();
        assert_eq!(bytes(&report, "value")[status].as_deref(), Some("\"completed\""));
        assert!(keys.iter().any(|k| k.as_deref() == Some("final_cash")));
        // The relations named are the relations written, and the calendars.
        let written: Vec<String> = client
            .schemas(Some("kernel"))
            .unwrap()
            .into_iter()
            .map(|s| s.name)
            .filter(|n| n.starts_with(&format!("kernel.{}.", run)))
            .collect();
        for n in outputs::RELATIONS {
            assert!(written.contains(&format!("kernel.{}.{}", run, n)), "{}: {} not written", name, n);
        }
        assert!(written.contains(&format!("kernel.{}.calendar_label", run)));
        // A dividend's receivable is in the book between its ex-date and
        // its payment, and its events are in the log.
        if name == "dividend_capture" {
            assert!(nums(&book, "receivables").iter().any(|x| x.unwrap_or(0.0) != 0.0));
            assert!(r.events.iter().any(|e| matches!(e.kind, EventKind::DividendDeclared { .. })));
        }
    }
}

/// The run's identity is a function of the program, its configuration and
/// its binding: the same run twice writes the same rows under the same name.
#[test]
fn the_same_run_writes_the_same_outputs() {
    let (prog, ds) = golden_inputs(&common::corpus_dir().join("strategies").join("sma_crossover.dsl")).unwrap();
    let client = common::client(&prog, &ds);
    let a = run_writing(&prog, &client, ExecConfig::from_program(&prog)).unwrap();
    let first = scan(&client, &format!("kernel.{}.events", a.run_id));
    let b = run_writing(&prog, &client, ExecConfig::from_program(&prog)).unwrap();
    assert_eq!(a.run_id, b.run_id);
    assert_eq!(scan(&client, &format!("kernel.{}.events", b.run_id)), first);
    // Another parameter point is another run.
    let mut cfg = ExecConfig::from_program(&prog);
    cfg.param_overrides = vec![("fast".into(), abt_kernel::syntax::parse_lit("15d").unwrap())];
    let c = run_writing(&prog, &client, cfg).unwrap();
    assert_ne!(c.run_id, a.run_id);
}

#[test]
fn a_halted_run_writes_what_it_has() {
    let (prog, ds) = golden_inputs(&common::corpus_dir().join("strategies").join("sma_crossover.dsl")).unwrap();
    let base = common::run(&prog, &ds, ExecConfig::from_program(&prog)).unwrap();
    let at = base.bars[30];
    let cfg = ExecConfig {
        inject: Some(("inv.nav".to_string(), at)),
        ..ExecConfig::from_program(&prog)
    };
    let client = common::client(&prog, &ds);
    match run_writing(&prog, &client, cfg) {
        Err(RunError::Invariant { clause, .. }) => assert_eq!(clause, "inv.nav"),
        Err(e) => panic!("halted with another error: {}", e),
        Ok(_) => panic!("the fault did not halt the run"),
    }
    let names: Vec<String> = client.schemas(Some("kernel")).unwrap().into_iter().map(|s| s.name).collect();
    let report = names.iter().find(|n| n.ends_with(".report")).expect("the halted run's report");
    let run = report.trim_start_matches("kernel.").trim_end_matches(".report").to_string();
    let r = scan(&client, report);
    let keys = texts(&r, "key");
    let status = keys.iter().position(|k| k.as_deref() == Some("status")).unwrap();
    let value = bytes(&r, "value")[status].clone().unwrap();
    assert!(value.starts_with("\"halted(") && value.contains("inv.nav"), "{}", value);
    // What it has: the book to the bar before the fault, the log to it.
    let book = scan(&client, &format!("kernel.{}.book", run));
    assert!(book.num_rows() >= 30 && book.num_rows() <= 31, "{} book rows", book.num_rows());
    assert!(times(&book, "t").iter().all(|&t| t <= at));
    let contract = scan(&client, &format!("kernel.{}.contract", run));
    let clauses = texts(&contract, "clause");
    let nav = clauses.iter().position(|c| c.as_deref() == Some("inv.nav")).unwrap();
    assert_eq!(texts(&contract, "status")[nav].as_deref(), Some("violated"));
}

/// A program observing a relation its decisions read and one whose every
/// instance is stuck on a division by zero, which no decision demands.
fn observed() -> String {
    StrategyParts {
        name: "observed".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: [
            "    rel up(A: Equity, @T)",
            "    up(A, T) :- universe(A, T), log_price_return(A, T, R), R > 0.",
            "    rel broken(A: Equity, @T, X: Scalar)",
            "    broken(A, T, X) :- universe(A, T), close(A, T, P), X = P / (P - P).",
            "    observe up",
            "    observe broken",
        ]
        .join("\n"),
        decides: "    decide(T, trade(A, qty)) :- up(A, T), flat(A, T).".into(),
        ..Default::default()
    }
    .render()
}

#[test]
fn an_observed_relation_has_its_ledger_with_its_stuck_instances() {
    let prog = common::program(&observed(), "observed");
    assert_eq!(prog.observes.len(), 2);
    let ds = abt_kernel::data::synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 60, 5);
    let client = common::client(&prog, &ds);
    let opts = Replay {
        write_outputs: true,
        ..Default::default()
    };
    // The extension of `up` at every bar, from the kernel at the end of the run.
    let (r, expected) = abt_kernel::kernel::run_keeping(&prog, None, &client, ExecConfig::from_program(&prog), &opts, |r, k| {
        let mut n = Vec::new();
        for &t in &r.bars {
            n.push((t, k.query("up", t, &[])?.len()));
        }
        Ok(n)
    })
    .unwrap();
    assert!(r.contract.get("post.ledgers").is_some_and(|c| matches!(c.status, abt_kernel::contract::Status::Checked { times: 2 })));
    let up = scan(&client, &format!("kernel.{}.ledger.up", r.run_id));
    assert_eq!(up.num_rows(), expected.iter().map(|(_, n)| n).sum::<usize>());
    assert!(up.num_rows() > 0);
    assert!(bools(&up, "stuck").iter().all(|s| *s == Some(false)));
    // Every row of a bar is numbered from 0, and the instruments are ids.
    let bars = times(&up, "bar");
    for (t, n) in &expected {
        let rows: Vec<usize> = (0..bars.len()).filter(|&i| bars[i] == *t).collect();
        assert_eq!(rows.len(), *n, "the ledger at {}", t);
        assert_eq!(rows.iter().map(|&i| ids(&up, "row")[i]).collect::<Vec<_>>(), (0..*n as u64).map(Some).collect::<Vec<_>>());
    }
    assert!(ids(&up, "A").iter().all(|a| a.is_some()));
    // Every instance of `broken` is stuck, flagged with its halt, and the run
    // went on (Definition V-8.3: no decision demanded it).
    let broken = scan(&client, &format!("kernel.{}.ledger.broken", r.run_id));
    assert!(broken.num_rows() > 0);
    assert!(bools(&broken, "stuck").iter().all(|s| *s == Some(true)));
    assert!(
        bytes(&broken, "stuck_literal").iter().all(|s| s.as_deref().is_some_and(|s| s.contains("broken"))),
        "{:?}",
        bytes(&broken, "stuck_literal").first()
    );
    assert!(nums(&broken, "X").iter().all(|x| x.is_none()));
    assert!(!r.decisions.is_empty());
}

/// Both books observe relations (`scale` and `latched`; `signal`,
/// `aligned`, `settled` and one market's `m_median`): each run writes a
/// ledger per observation, the `where` applied.
#[test]
fn the_books_write_their_ledgers() {
    for (book, observed) in [("mw14", vec!["scale", "latched"]), ("r8l", vec!["signal", "aligned", "settled", "m_median"])] {
        let (prog, ds) = golden_inputs(&common::corpus_dir().join("company").join(format!("{}.dsl", book))).unwrap();
        let client = common::client(&prog, &ds);
        let r = run_writing(&prog, &client, ExecConfig::from_program(&prog)).unwrap();
        for rel in &observed {
            let l = scan(&client, &format!("kernel.{}.ledger.{}", r.run_id, rel));
            if l.num_rows() > 0 {
                assert!(bools(&l, "stuck").iter().all(|s| s.is_some()), "{} {}", book, rel);
            }
        }
        if book == "r8l" {
            // `observe m_median where A = "ES"`: one market's rows only.
            let l = scan(&client, &format!("kernel.{}.ledger.m_median", r.run_id));
            let markets: std::collections::BTreeSet<Option<u64>> = ids(&l, "A").into_iter().collect();
            assert!(markets.len() <= 1, "{:?}", markets);
        }
        assert!(
            r.contract
                .get("post.ledgers")
                .is_some_and(|c| c.status == abt_kernel::contract::Status::Checked { times: observed.len() as u64 }),
            "{}",
            book
        );
    }
}

/// A relation's rows with its labels as text: two stores intern labels in
/// the order they meet them.
fn plain(b: &RecordBatch) -> Vec<Vec<String>> {
    use arrow::datatypes::DataType;
    let cols: Vec<_> = b
        .columns()
        .iter()
        .map(|c| {
            // A time as its nanoseconds: the cast to text needs a time zone database.
            let c = if matches!(c.data_type(), DataType::Timestamp(..)) {
                arrow::compute::cast(c, &DataType::Int64).unwrap()
            } else {
                c.clone()
            };
            arrow::compute::cast(&c, &DataType::Utf8).unwrap()
        })
        .collect();
    (0..b.num_rows())
        .map(|i| {
            cols.iter()
                .map(|c| {
                    let s = c.as_string::<i32>();
                    if s.is_null(i) {
                        "null".to_string()
                    } else {
                        s.value(i).to_string()
                    }
                })
                .collect()
        })
        .collect()
}

/// A relation observed on a calendar other than the decision calendar's (a
/// week's close under daily decisions; R8L's median, on its markets'
/// sessions under a minute clock) is read at the barriers like one on it
/// (ERRATA E-167): a run that drops the rows behind its lookback writes the
/// ledgers the run keeping its whole history writes after its last bar, on
/// such a program and on both books, and it does drop rows.
#[test]
fn a_trimmed_run_writes_the_ledgers_of_the_whole_run_on_every_calendar() {
    let weekly = StrategyParts {
        name: "weekly_observed".into(),
        calendars: Some("weekly = weeks(1)".into()),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: [
            "    rel up(A: Equity, @T)",
            "    up(A, T) :- universe(A, T), log_price_return(A, T, R), R > 0.",
            "    rel week_close(A: Equity, @W: weekly, C: Price<USD>)",
            "    week_close(A, W, C) :- close@weekly(A, W, C).",
            "    observe up",
            "    observe week_close",
        ]
        .join("\n"),
        decides: "    decide(T, trade(A, qty)) :- up(A, T), flat(A, T).".into(),
        ..Default::default()
    }
    .render();
    let prog = common::program(&weekly, "weekly_observed");
    let ds = abt_kernel::data::synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 400, 5);
    let mut cases = vec![(prog, ds, true)];
    for book in ["mw14", "r8l"] {
        let (p, ds) = golden_inputs(&common::corpus_dir().join("company").join(format!("{}.dsl", book))).unwrap();
        cases.push((p, ds, false));
    }
    for (prog, ds, must_trim) in &cases {
        let run = |trim: bool| {
            let client = common::client(prog, ds);
            let mut cfg = ExecConfig::from_program(prog);
            cfg.trim_stores = trim;
            let r = run_writing(prog, &client, cfg).unwrap();
            let ledgers: Vec<(String, Vec<Vec<String>>)> = prog
                .observes
                .iter()
                .map(|o| (o.rel.clone(), plain(&scan(&client, &format!("kernel.{}.ledger.{}", r.run_id, o.rel)))))
                .collect();
            (ledgers, r.stats.trimmed_rows, r.stats.observe_secs)
        };
        let (whole, _, _) = run(false);
        let (trimmed, dropped, observing) = run(true);
        assert!(observing > 0.0, "{}: the trimmed run did not observe at its barriers", prog.strategy);
        for ((name, a), (_, b)) in whole.iter().zip(&trimmed) {
            assert_eq!(a.len(), b.len(), "{}: `{}` has {} rows whole and {} trimmed", prog.strategy, name, a.len(), b.len());
            if let Some(i) = (0..a.len()).find(|&i| a[i] != b[i]) {
                panic!("{}: `{}` differs at row {}:\n  whole:   {:?}\n  trimmed: {:?}", prog.strategy, name, i, a[i], b[i]);
            }
        }
        if *must_trim {
            assert!(dropped > 0, "{}: nothing was behind the horizon", prog.strategy);
            let weeks = whole.iter().find(|(n, _)| n == "week_close").map(|(_, rows)| rows.len()).unwrap_or(0);
            assert!(weeks > 3 * 70, "{}: {} rows of the weekly ledger", prog.strategy, weeks);
        }
    }
}

/// Under a session-offset clock (R8L decides thirty minutes into each
/// root's session, on a minute base) a relation observed on the decision
/// calendar is listed at an instrument's decision bar, for that instrument,
/// and at no other bar (ERRATA E-167; language-v2 9.2, "at every decision
/// bar"): one row a root a session, every decision's bar among them, and
/// not a row at every minute, whether the run keeps its history or drops
/// what is behind its lookback.
#[test]
fn an_observation_under_a_session_clock_lists_an_instrument_at_its_decision_bar() {
    const DAY: i64 = 86_400_000_000_000;
    let (prog, ds) = golden_inputs(&common::corpus_dir().join("company").join("r8l.dsl")).unwrap();
    for trim in [false, true] {
        let client = common::client(&prog, &ds);
        let mut cfg = ExecConfig::from_program(&prog);
        cfg.trim_stores = trim;
        let r = run_writing(&prog, &client, cfg).unwrap();
        let signal = scan(&client, &format!("kernel.{}.ledger.signal", r.run_id));
        let (bars, roots) = (times(&signal, "bar"), ids(&signal, "A"));
        assert!(bars.len() > 26, "trim {}: {} rows of `signal`", trim, bars.len());
        // One row a root a session: the market's sessions are a day's.
        let mut seen = std::collections::BTreeSet::new();
        for (bar, root) in bars.iter().zip(&roots) {
            assert!(
                seen.insert((root.unwrap(), bar.div_euclid(DAY))),
                "trim {}: root {:?} is listed twice on the day of {}",
                trim,
                root,
                bar
            );
        }
        // Every decision was taken at a bar the ledger lists.
        let listed: std::collections::BTreeSet<i64> = bars.iter().copied().collect();
        let decided: Vec<i64> = r.events.iter().filter(|e| matches!(e.kind, EventKind::Decision { .. })).map(|e| e.t).collect();
        assert!(!decided.is_empty(), "trim {}: the run decided nothing", trim);
        assert!(decided.iter().all(|t| listed.contains(t)), "trim {}: a decision at a bar the ledger does not list", trim);
        // And the ledger is not the relation at every minute.
        assert!(20 * listed.len() < r.bars.len(), "trim {}: {} bars listed of the run's {}", trim, listed.len(), r.bars.len());
    }
}

/// K-7.1: a run that takes checkpoints writes its outputs at each, before
/// the checkpoint (the rows the run gained since the last write), and ends
/// with the outputs of the run that takes none.
#[test]
fn a_run_writes_its_outputs_at_every_checkpoint() {
    let (prog, ds) = golden_inputs(&common::corpus_dir().join("strategies").join("dividend_capture.dsl")).unwrap();
    let cfg = ExecConfig::from_program(&prog);
    let client = common::client(&prog, &ds);
    let opts = Replay {
        write_outputs: true,
        checkpoint_every: Some(CheckpointEvery::Month),
        ..Default::default()
    };
    let mut seen: Vec<(usize, usize, usize, usize)> = Vec::new();
    let r = on_kernel_thread(|| {
        let mut exec = SimExecutor::new(cfg.clone());
        let (r, k) = replay(&prog, None, &client, cfg.clone(), &mut exec, &opts, &mut |cp| {
            let run = &cp.identity.run_id;
            let events = scan(&client, &format!("kernel.{}.events", run));
            let book = scan(&client, &format!("kernel.{}.book", run));
            seen.push((cp.result.events.len(), events.num_rows(), cp.result.exposure.len(), book.num_rows()));
        })?;
        std::mem::forget(k);
        Ok(r)
    })
    .unwrap();
    assert!(seen.len() >= 3, "{} checkpoints", seen.len());
    for (held, stored, bars, rows) in &seen {
        assert_eq!(held, stored, "the event log as the checkpoint holds it");
        assert_eq!(bars, rows, "the book as the checkpoint holds it");
    }
    assert!(seen.windows(2).all(|w| w[0].1 <= w[1].1));
    // The same rows as the run that takes no checkpoint.
    let other = common::client(&prog, &ds);
    let plain_run = run_writing(&prog, &other, cfg).unwrap();
    assert_eq!(plain_run.run_id, r.run_id);
    for rel in outputs::RELATIONS {
        let name = format!("kernel.{}.{}", r.run_id, rel);
        assert_eq!(plain(&scan(&client, &name)), plain(&scan(&other, &name)), "{}", rel);
    }
}

/// A run's id names its program, its configuration and its binding, not the
/// way the run was made: the history it keeps while it runs, its worker
/// threads and its evaluator are no part of it (`ExecConfig`, ERRATA E-133,
/// E-180). So a plan can make the same run again another way into the store
/// that holds it. The store holds the growing relations (`outputs::GROWING`)
/// to "a row already there must be the same row", and they are the same
/// rows whichever way comes first; every other relation is replaced, and of
/// those only the counts follow the way the run was made (the report's
/// `stats` row, the calls and tuples of `coverage` and `plans`): the
/// contract, the binding, the calendars and the ledgers are the same rows.
#[test]
fn a_run_made_again_with_another_history_or_thread_count_writes_into_the_same_store() {
    let weekly = StrategyParts {
        name: "weekly_observed".into(),
        calendars: Some("weekly = weeks(1)".into()),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: [
            "    rel up(A: Equity, @T)",
            "    up(A, T) :- universe(A, T), log_price_return(A, T, R), R > 0.",
            "    rel week_close(A: Equity, @W: weekly, C: Price<USD>)",
            "    week_close(A, W, C) :- close@weekly(A, W, C).",
            "    observe up",
            "    observe week_close",
        ]
        .join("\n"),
        decides: "    decide(T, trade(A, qty)) :- up(A, T), flat(A, T).".into(),
        ..Default::default()
    }
    .render();
    let prog = common::program(&weekly, "weekly_observed");
    let ds = abt_kernel::data::synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 400, 5);
    let mut cases = vec![(prog, ds)];
    for path in ["strategies/sma_crossover.dsl", "strategies/dividend_capture.dsl", "company/mw14.dsl", "company/r8l.dsl"] {
        cases.push(golden_inputs(&common::corpus_dir().join(path)).unwrap());
    }
    // (history trimmed, threads, block evaluator)
    let whole = (false, 1, false);
    let orders: [&[(bool, usize, bool)]; 2] = [&[whole, (true, 1, false), (true, 4, false), (false, 4, true), (true, 4, true), whole], &[(true, 4, false), whole]];
    let mut dropped = 0;
    for (prog, ds) in &cases {
        for order in orders {
            let client = common::client(prog, ds);
            let mut first: Option<(String, common::RunRows)> = None;
            for &(trim, threads, block) in order {
                let mut cfg = ExecConfig::from_program(prog);
                cfg.trim_stores = trim;
                cfg.threads = threads;
                cfg.parallel_min_rows = 1;
                cfg.block_eval = block;
                let r = run_writing(prog, &client, cfg).unwrap_or_else(|e| panic!("{}: the run made again (trim {}, {} thread(s), block {}) is refused: {}", prog.strategy, trim, threads, block, e));
                dropped += r.stats.trimmed_rows;
                let rows = common::run_rows(&client, &r.run_id);
                let Some((run, before)) = &first else {
                    first = Some((r.run_id.clone(), rows));
                    continue;
                };
                assert_eq!(run, &r.run_id, "{}: the way a run is made is no part of its id", prog.strategy);
                // The counters of how the run was made (the report's
                // `stats` row, the calls and tuples of `coverage` and
                // `plans`) are replaced, and read by no step of a plan:
                // every other row is the same row.
                common::assert_same_run_rows(&format!("{} (trim {}, {} thread(s), block {})", prog.strategy, trim, threads, block), before, &rows);
                for name in outputs::GROWING {
                    assert!(before.iter().any(|(n, _)| n == name), "{}: `{}` was not written", prog.strategy, name);
                }
            }
        }
    }
    assert!(dropped > 0, "no run dropped a row: the test exercised nothing");
}

/// A book that buys `target` (a ticker literal of its parameters) once and
/// observes every listed name's close, `priced`, restricted by `where A =
/// "lit"` when one is given. A `lit` equal to `target` is resolved as the
/// parameter's literal, so the tests of the observation's reading keep the
/// two apart.
fn observing_named(target: &str, lit: Option<&str>) -> abt_kernel::check::Program {
    let observe = match lit {
        Some(l) => format!("    observe priced where A = \"{}\"", l),
        None => "    observe priced".to_string(),
    };
    let src = StrategyParts {
        name: "observing_named".into(),
        params: format!("    target : Equity = \"{}\"\n    qty : Quantity<Shares> = 10 shares", target),
        rules: [
            "    rel priced(A: Equity, @T, P: Price<USD>)",
            "    priced(A, T, P) :- universe(A, T), close(A, T, P).",
            observe.as_str(),
        ]
        .join("\n"),
        decides: "    decide(T, trade(target, qty)) :- universe(target, T), flat(target, T).".into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "observing_named")
}

/// The ledger of `priced` and the run's warnings of the bias `observation`.
fn observed_priced(prog: &abt_kernel::check::Program, ds: &abt_kernel::kernel::Dataset, as_of: Option<i64>) -> (RecordBatch, Vec<String>, RunResult) {
    let client = common::client(prog, ds);
    let cfg = ExecConfig {
        as_of,
        ..ExecConfig::from_program(prog)
    };
    let r = run_writing(prog, &client, cfg).unwrap();
    let ledger = scan(&client, &format!("kernel.{}.ledger.priced", r.run_id));
    let warned = r.warnings.iter().filter(|w| w.bias == "observation").map(|w| w.message.clone()).collect();
    (ledger, warned, r)
}

/// Six weekdays from 2024-01-08 (`tests/identity.rs`'s market): E1 is AAA
/// throughout; E2 is BBB for the first three days and BBX from the fourth;
/// E3 lists on the fifth day and takes the ticker BBB.
fn reused_ticker_market() -> abt_kernel::kernel::Dataset {
    let days = abt_kernel::data::business_days((2024, 1, 8), 6);
    let mut ds = abt_kernel::kernel::Dataset::new();
    let e1 = ds.add_security("E1", "AAA", days[0], None);
    let e2 = ds.add_security("E2", "BBB", days[0], Some(days[3]));
    ds.add_security("E2", "BBX", days[3], None);
    let e3 = ds.add_security("E3", "BBB", days[4], None);
    for (i, &t) in days.iter().enumerate() {
        for (sym, p, listed) in [(e1, 10.0, true), (e2, 20.0, true), (e3, 5.0, i >= 4)] {
            if listed {
                common::add_bar(&mut ds, sym, t, p, 1_000_000.0);
            }
        }
    }
    ds.derive_tickers();
    ds
}

/// An observation's `where A = "TICKER"` names the instrument carrying the
/// ticker at the bundle date, as a rule's literal does, and an id still
/// names its instrument (ERRATA E-191): the ledger of `where A = "AAA"` is
/// the ledger of `where A = "E1"`, and both are E1's rows of the ledger of
/// the whole relation; so for a name observed by the ticker it took in
/// mid-run (BBBX, E2's from the half). Before, a ticker read as an id and
/// named no instrument: every such ledger was empty.
#[test]
fn an_observations_ticker_names_the_instrument_its_id_names() {
    let ds = abt_kernel::data::synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 60, 5);
    let (whole, _, _) = observed_priced(&observing_named("AAA", None), &ds, None);
    let (whole_ids, whole_bars, whole_closes) = (ids(&whole, "A"), times(&whole, "bar"), nums(&whole, "P"));
    // The book buys another name: a literal the parameters share would be
    // resolved as theirs, whatever the observation's reading.
    for (ticker, id, target) in [("AAA", "E1", "BBBX"), ("BBBX", "E2", "AAA")] {
        let (by_ticker, warned, _) = observed_priced(&observing_named(target, Some(ticker)), &ds, None);
        let (by_id, warned_id, _) = observed_priced(&observing_named(target, Some(id)), &ds, None);
        assert!(warned.is_empty() && warned_id.is_empty(), "{:?} {:?}", warned, warned_id);
        assert!(by_ticker.num_rows() > 0, "`where A = \"{}\"` has no row", ticker);
        assert_eq!(plain(&by_ticker), plain(&by_id), "`where A = \"{}\"` and `where A = \"{}\"`", ticker, id);
        let named = ids(&by_id, "A");
        assert!(named.iter().all(|a| a.is_some() && *a == named[0]), "one instrument: {:?}", named);
        let keep: Vec<usize> = (0..whole.num_rows()).filter(|&i| whole_ids[i] == named[0]).collect();
        assert_eq!(keep.iter().map(|&i| whole_bars[i]).collect::<Vec<_>>(), times(&by_id, "bar"), "{}", id);
        assert_eq!(keep.iter().map(|&i| whole_closes[i]).collect::<Vec<_>>(), nums(&by_id, "P"), "{}", id);
    }
}

/// A ticker that changes hands names, in an observation as in a rule, the
/// security carrying it at the bundle date (ERRATA E-191): BBB is E3 at the
/// last bar and E2 as of the third day, for a book's purchase (its
/// parameter's literal) and for the ledger of `where A = "BBB"` of a book
/// that buys AAA alike, which is then the ledger of that id.
#[test]
fn an_observations_reused_ticker_names_the_security_carrying_it_at_the_bundle_date() {
    let ds = reused_ticker_market();
    let third = abt_kernel::data::business_days((2024, 1, 8), 6)[2];
    let mut ledgers = Vec::new();
    for (as_of, carrier) in [(None, "E3"), (Some(third), "E2")] {
        let (_, _, r) = observed_priced(&observing_named("BBB", None), &ds, as_of);
        assert_eq!(r.symbols[r.fills[0].equity as usize], carrier, "the rule's `BBB` as of {:?}", as_of);
        let (by_ticker, warned, _) = observed_priced(&observing_named("AAA", Some("BBB")), &ds, as_of);
        let (by_id, _, _) = observed_priced(&observing_named("AAA", Some(carrier)), &ds, as_of);
        assert!(warned.is_empty(), "{:?}", warned);
        assert!(by_ticker.num_rows() > 0, "`BBB` as of {:?}", as_of);
        assert_eq!(plain(&by_ticker), plain(&by_id), "`BBB` as of {:?} is {}", as_of, carrier);
        ledgers.push(plain(&by_ticker));
    }
    // E3 lists on the fifth day, E2 is there every day: two ledgers.
    assert_eq!((ledgers[0].len(), ledgers[1].len()), (2, 6));
}

/// A ticker no instrument carries at the bundle date, in an observation,
/// is warned at the run's build and its ledger has no row (ERRATA E-191):
/// a rule's such literal refuses the run (`tests/identity.rs`), and an
/// observation decides nothing (V-8.4). On a store with a security table
/// and on one without; a known ticker warns of nothing.
#[test]
fn an_observations_ticker_no_instrument_carries_is_warned_and_its_ledger_has_no_row() {
    let mut legacy = abt_kernel::kernel::Dataset::new();
    let (aaa, bbb) = (legacy.intern("AAA"), legacy.intern("BBB"));
    for t in abt_kernel::data::business_days((2024, 1, 8), 6) {
        common::add_bar(&mut legacy, aaa, t, 10.0, 1_000_000.0);
        common::add_bar(&mut legacy, bbb, t, 20.0, 1_000_000.0);
    }
    legacy.derive_tickers();
    for (store, ds) in [("a security table", reused_ticker_market()), ("no security table", legacy)] {
        let (ledger, warned, r) = observed_priced(&observing_named("AAA", Some("BBB")), &ds, None);
        assert!(ledger.num_rows() > 0 && warned.is_empty(), "{}: {} rows, {:?}", store, ledger.num_rows(), warned);
        let (ledger, warned, unknown) = observed_priced(&observing_named("AAA", Some("ZZZ")), &ds, None);
        assert_eq!(ledger.num_rows(), 0, "{}", store);
        assert_eq!(warned.len(), 1, "{}: {:?}", store, warned);
        assert!(warned[0].contains("`ZZZ`") && warned[0].contains("observe priced"), "{}: {}", store, warned[0]);
        // The rest of the run is the run observing a known name.
        assert_eq!((unknown.fills.len(), unknown.final_cash), (r.fills.len(), r.final_cash), "{}", store);
        assert!(!r.fills.is_empty(), "{}", store);
    }
}

/// A ticker every carrier of which gave it up before the bundle date (DDD,
/// whose name is delisted at four fifths of the sample; BBB, E2's until it
/// takes BBBX) names no security at that date, as for a rule's literal
/// (ERRATA E-191): the warning names the carrier and the date it gave the
/// ticker up, and the two ways to observe it, its id and `--as-of`. As of a
/// date the carrier held it, the ticker's ledger is its id's, unwarned.
#[test]
fn an_observations_ticker_given_up_before_the_bundle_date_is_warned_with_its_carrier() {
    let ds = abt_kernel::data::synthetic_daily(&["AAA", "BBB", "CCC", "DDD"], (2022, 1, 3), 60, 5);
    let bars = abt_kernel::data::business_days((2022, 1, 3), 60);
    let day = abt_kernel::kernel::time::format_timestamp;
    for (ticker, id, gave_up) in [("DDD", "E4", 48), ("BBB", "E2", 30)] {
        let (ledger, warned, _) = observed_priced(&observing_named("AAA", Some(ticker)), &ds, None);
        assert_eq!(ledger.num_rows(), 0, "{}", ticker);
        assert_eq!(warned.len(), 1, "{}: {:?}", ticker, warned);
        for part in [
            format!("`{}` is no id of the binding", ticker),
            format!("at the bundle date {}", day(bars[59])),
            format!("carried by {} before {}", id, day(bars[gave_up])),
            format!("`where A = \"{}\"`", id),
            "`--as-of`".to_string(),
        ] {
            assert!(warned[0].contains(&part), "{}: `{}` is not in: {}", ticker, part, warned[0]);
        }
        let held = Some(bars[gave_up - 1]);
        let (by_ticker, warned, _) = observed_priced(&observing_named("AAA", Some(ticker)), &ds, held);
        let (by_id, _, _) = observed_priced(&observing_named("AAA", Some(id)), &ds, held);
        assert!(warned.is_empty(), "{} as of the day before it was given up: {:?}", ticker, warned);
        assert!(by_ticker.num_rows() > 0, "{}", ticker);
        assert_eq!(plain(&by_ticker), plain(&by_id), "{} as of the day before it was given up is {}", ticker, id);
    }
}

/// A string that is one instrument's id and another's ticker names, in an
/// observation, the instrument of that id; and a string a parameter also
/// holds keeps the parameter's resolution, a ticker's (ERRATA E-191, the
/// order `Kernel::equity` takes). E1 is AAA at 10; E2 carries the ticker
/// `E1`, at 20.
#[test]
fn an_observations_id_names_its_instrument_before_anothers_ticker_unless_a_parameter_holds_it() {
    let days = abt_kernel::data::business_days((2024, 1, 8), 6);
    let mut ds = abt_kernel::kernel::Dataset::new();
    let e1 = ds.add_security("E1", "AAA", days[0], None);
    let e2 = ds.add_security("E2", "E1", days[0], None);
    for &t in &days {
        common::add_bar(&mut ds, e1, t, 10.0, 1_000_000.0);
        common::add_bar(&mut ds, e2, t, 20.0, 1_000_000.0);
    }
    ds.derive_tickers();
    for (target, bought, price) in [("AAA", "E1", 10.0), ("E1", "E2", 20.0)] {
        let (ledger, warned, r) = observed_priced(&observing_named(target, Some("E1")), &ds, None);
        assert!(warned.is_empty(), "{:?}", warned);
        assert_eq!(r.symbols[r.fills[0].equity as usize], bought, "the parameter `{}`", target);
        assert!(ledger.num_rows() > 0, "`where A = \"E1\"` beside the parameter `{}` has no row", target);
        let closes = nums(&ledger, "P");
        assert!(
            !closes.is_empty() && closes.iter().all(|p| *p == Some(price)),
            "`where A = \"E1\"` beside the parameter `{}`: {:?}",
            target,
            closes
        );
    }
}

/// A run that drops what is behind its lookback observes at its barriers
/// (E-126). An observation's literal that names nothing the kernel holds,
/// an instrument or a label, is not interned there, so the kernel's symbols
/// stay those of its build and the run resumes from each of its checkpoints
/// (ERRATA E-191); and each relation observed with it is warned, once.
/// Before, such a literal was interned at the first barrier observing it,
/// and every later checkpoint was refused as taken over another dataset;
/// so was an observed ticker, which named nothing then.
#[test]
fn a_trimmed_run_observing_a_ticker_or_a_name_nothing_carries_resumes_from_each_of_its_checkpoints() {
    let ds = abt_kernel::data::synthetic_daily(&["AAA", "BBB", "CCC"], (2022, 1, 3), 60, 5);
    for lit in ["AAA", "ZZZ"] {
        let src = StrategyParts {
            name: "observing_named".into(),
            params: "    target : Equity = \"BBBX\"\n    qty : Quantity<Shares> = 10 shares".into(),
            rules: [
                "    rel priced(A: Equity, @T, P: Price<USD>)".to_string(),
                "    priced(A, T, P) :- universe(A, T), close(A, T, P).".to_string(),
                "    rel present(A: Equity, @T)".to_string(),
                "    present(A, T) :- universe(A, T).".to_string(),
                "    rel named(A: Equity, @T, S: Label)".to_string(),
                "    named(A, T, S) :- universe(A, T), ticker(A, T, S).".to_string(),
                format!("    observe priced where A = \"{}\"", lit),
                format!("    observe present where A = \"{}\"", lit),
                format!("    observe named where S = \"{}\"", lit),
            ]
            .join("\n"),
            decides: "    decide(T, trade(target, qty)) :- universe(target, T), flat(target, T).".into(),
            ..Default::default()
        }
        .render();
        let prog = common::program(&src, "observing_named");
        let client = common::client(&prog, &ds);
        let cfg = ExecConfig {
            trim_stores: true,
            ..ExecConfig::from_program(&prog)
        };
        let (whole, resumed) = on_kernel_thread(|| {
            let mut exec = SimExecutor::new(cfg.clone());
            let mut checkpoints = Vec::new();
            let opts = Replay {
                write_outputs: true,
                checkpoint_every: Some(CheckpointEvery::Month),
                ..Default::default()
            };
            let (whole, k) = replay(&prog, None, &client, cfg.clone(), &mut exec, &opts, &mut |cp| checkpoints.push(cp))?;
            std::mem::forget(k);
            let mut resumed = Vec::new();
            for cp in checkpoints {
                let mut exec = SimExecutor::new(cfg.clone());
                let opts = Replay {
                    write_outputs: true,
                    from: Some(cp),
                    ..Default::default()
                };
                resumed.push(replay(&prog, None, &client, cfg.clone(), &mut exec, &opts, &mut |_| {}).map(|(r, k)| {
                    std::mem::forget(k);
                    r.final_cash
                }));
            }
            Ok((whole, resumed))
        })
        .unwrap();
        assert!(whole.stats.observe_secs > 0.0, "`{}`: the run did not observe at its barriers", lit);
        assert!(resumed.len() >= 2, "`{}`: {} checkpoints", lit, resumed.len());
        for (i, cash) in resumed.into_iter().enumerate() {
            let cash = cash.unwrap_or_else(|e| panic!("`{}`: resumed from its checkpoint {}: {}", lit, i, e));
            assert_eq!(cash.to_bits(), whole.final_cash.to_bits(), "`{}`: resumed from its checkpoint {}", lit, i);
        }
        let warned: Vec<&str> = whole.warnings.iter().filter(|w| w.bias == "observation").map(|w| w.message.as_str()).collect();
        if lit == "AAA" {
            assert!(warned.is_empty(), "{:?}", warned);
        } else {
            assert_eq!(warned.len(), 2, "{:?}", warned);
            assert!(
                warned[0].starts_with("`observe priced where A = \"ZZZ\"`") && warned[1].starts_with("`observe present where A = \"ZZZ\"`"),
                "{:?}",
                warned
            );
        }
    }
}
