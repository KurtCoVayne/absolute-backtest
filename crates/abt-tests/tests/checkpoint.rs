//! Checkpoints through the data layer (K-4.7, G5) and the identity of a run
//! (Definition A-4.1, A-6): every monthly checkpoint, written as a cache
//! object keyed by (run id, seq) and read back by its key, resumes to the
//! unbroken run to the bit, on every corpus program and both books; the run
//! id is BLAKE3 over (H(P), β, π, mode), and a parameter point is part of β;
//! H(P) is stable (a golden file, blessed with ABT_BLESS=1 in a commit
//! naming the change).

#![allow(clippy::result_large_err)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use abt_kernel::kernel::{checkpoints, on_kernel_thread, replay, CheckpointEvery, DataClient, ExecConfig, Replay, RunError, RunResult, SimExecutor};
use abt_tests as common;
use abt_tests::golden_inputs;

fn digest(r: &RunResult) -> Vec<String> {
    let mut out = vec![format!("bars {}", r.bars.len())];
    for d in &r.decisions {
        out.push(format!("decision {} {} {}", d.t, r.describe_decision(&d.decision), d.rule));
    }
    for f in &r.fills {
        out.push(format!("fill {} {} {:x} {:x}", f.t, f.equity, f.quantity.to_bits(), f.price.to_bits()));
    }
    for (t, e) in &r.equity_curve {
        out.push(format!("equity {} {:x}", t, e.to_bits()));
    }
    for x in &r.exposure {
        out.push(format!("book {} {:x} {:x} {:x}", x.t, x.cash.to_bits(), x.equity.to_bits(), x.receivables.to_bits()));
    }
    for e in &r.events {
        out.push(format!(
            "event {} {} {} {:?} {:?} {:?}",
            e.seq,
            e.t,
            e.kind.name(),
            e.instrument,
            e.order_id,
            e.cash_flow.map(f64::to_bits)
        ));
    }
    out.push(format!("final_cash {:x}", r.final_cash.to_bits()));
    out
}

/// A replay of `p` over `client`; with checkpoints asked for, each written
/// through the data layer, its key kept.
fn replayed(p: &abt_kernel::check::Program, client: &DataClient, cfg: &ExecConfig, opts: &Replay) -> Result<(RunResult, Vec<String>), RunError> {
    on_kernel_thread(|| {
        let mut exec = SimExecutor::new(cfg.clone());
        let mut keys = Vec::new();
        let mut written: Result<(), RunError> = Ok(());
        let (r, k) = replay(p, None, client, cfg.clone(), &mut exec, opts, &mut |cp| match checkpoints::write(client, &cp) {
            Ok(key) => keys.push(key),
            Err(e) => written = Err(e),
        })?;
        std::mem::forget(k);
        written.map(|_| (r, keys))
    })
}

/// Every monthly checkpoint of one program, written through the data layer
/// and read back by its key, resumes to the unbroken run; the number of
/// checkpoints.
fn every_checkpoint_resumes(path: &Path) -> Result<usize, String> {
    let (p, ds) = golden_inputs(path)?;
    let name = p.strategy.clone();
    let cfg = ExecConfig::from_program(&p);
    let client = common::client(&p, &ds);
    let monthly = Replay {
        checkpoint_every: Some(CheckpointEvery::Month),
        ..Replay::default()
    };
    let (full, keys) = replayed(&p, &client, &cfg, &monthly).map_err(|e| format!("{}: {}", name, e))?;
    if keys.is_empty() {
        return Err(format!("{}: no checkpoint", name));
    }
    if keys.iter().collect::<BTreeSet<_>>().len() != keys.len() {
        return Err(format!("{}: two checkpoints under one key", name));
    }
    let want = digest(&full);
    for key in &keys {
        let cp = checkpoints::read(&client, key).map_err(|e| format!("{}: {}", name, e))?;
        if cp.identity.run_id != full.run_id || *key != checkpoints::key(&full.run_id, cp.cursor) {
            return Err(format!("{}: the checkpoint {} is not keyed by its run and seq", name, key));
        }
        let bar = cp.last_bar;
        let (resumed, _) = replayed(&p, &client, &cfg, &Replay { from: Some(cp), ..Replay::default() }).map_err(|e| format!("{}: {}", name, e))?;
        let got = digest(&resumed);
        if got != want {
            let at = got.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(got.len().min(want.len()));
            return Err(format!(
                "{}: resumed from the checkpoint of {} differs at line {}: {:?} against {:?}",
                name,
                bar,
                at,
                got.get(at),
                want.get(at)
            ));
        }
    }
    Ok(keys.len())
}

/// G5: every monthly checkpoint of every corpus program and both books
/// resumes to the unbroken run.
#[test]
fn every_monthly_checkpoint_resumes_to_the_unbroken_run() {
    let programs = common::golden_programs();
    let next = AtomicUsize::new(0);
    let outcomes = Mutex::new(Vec::new());
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while let Some(path) = programs.get(next.fetch_add(1, Ordering::SeqCst)) {
                    let r = every_checkpoint_resumes(path);
                    outcomes.lock().unwrap().push((path.clone(), r));
                }
            });
        }
    });
    let outcomes = outcomes.into_inner().unwrap();
    assert_eq!(outcomes.len(), programs.len());
    let failed: Vec<String> = outcomes.iter().filter_map(|(_, r)| r.as_ref().err().cloned()).collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    // The books are among them, and a daily program checkpoints monthly.
    assert!(outcomes.iter().any(|(p, r)| p.ends_with("company/mw14.dsl") && r.is_ok()));
    assert!(outcomes.iter().any(|(p, r)| p.ends_with("strategies/sma_crossover.dsl") && r.as_ref().is_ok_and(|n| *n >= 12)));
}

#[test]
fn a_run_is_identified_by_its_program_binding_step_and_mode() {
    let (p, ds) = golden_inputs(&common::corpus_dir().join("strategies/sma_crossover.dsl")).unwrap();
    let client = common::client(&p, &ds);
    let cfg = ExecConfig::from_program(&p);
    let a = replayed(&p, &client, &cfg, &Replay::default()).unwrap().0;
    assert_eq!(a.run_id.len(), 64, "32 bytes of BLAKE3, hex");
    assert!(a.run_id.chars().all(|c| c.is_ascii_hexdigit()));
    let b = replayed(&p, &client, &cfg, &Replay::default()).unwrap().0;
    assert_eq!((a.run_id.as_str(), a.binding_id.as_str()), (b.run_id.as_str(), b.binding_id.as_str()), "the same run is the same id");
    // A parameter point is part of β (D-7.5): another point, another binding.
    let mut moved = cfg.clone();
    moved.param_overrides = vec![("fast".into(), abt_kernel::syntax::parse_lit("15d").unwrap())];
    let c = replayed(&p, &client, &moved, &Replay::default()).unwrap().0;
    assert_ne!(c.binding_id, a.binding_id);
    assert_ne!(c.run_id, a.run_id);
    // The default written as an override is the same point.
    let mut same = cfg.clone();
    same.param_overrides = vec![("fast".into(), abt_kernel::syntax::parse_lit("20d").unwrap())];
    assert_eq!(replayed(&p, &client, &same, &Replay::default()).unwrap().0.run_id, a.run_id);
    // Another window is another run of the same program and binding.
    let mut window = cfg.clone();
    window.start = a.bars.get(40).copied();
    let d = replayed(&p, &client, &window, &Replay::default()).unwrap().0;
    assert_eq!(d.binding_id, a.binding_id);
    assert_ne!(d.run_id, a.run_id);
    // A checkpoint of one is refused by the other, naming why.
    let every = Replay {
        checkpoint_every: Some(CheckpointEvery::Bars(30)),
        ..Replay::default()
    };
    let (_, keys) = replayed(&p, &client, &cfg, &every).unwrap();
    let cp = checkpoints::read(&client, &keys[0]).unwrap();
    let from = Replay { from: Some(cp), ..Replay::default() };
    let e = replayed(&p, &client, &moved, &from).err().unwrap();
    assert!(e.to_string().contains("another binding"), "{}", e);
    let e = replayed(&p, &client, &window, &from).err().unwrap();
    assert!(e.to_string().contains("window"), "{}", e);
    assert!(checkpoints::read(&client, &"0".repeat(64)).is_err_and(|e| e.to_string().contains("no checkpoint")));
}

/// A checkpoint records the bound its run was held under (ERRATA E-183):
/// its stores hold, of what came before the window, only what the bound
/// kept. A run that keeps only its window (made through the library: the
/// command line and the kernel service keep a run that writes checkpoints
/// whole, E-135, and its checkpoints record no bound) resumes from each of
/// its checkpoints to the unbroken run, which is the run that kept the
/// whole stream; a resume under another bound (here none: by the run that
/// keeps its history, and by one given the whole stream) is refused, naming
/// why.
#[test]
fn a_checkpoint_resumes_under_the_bound_it_was_taken_under_and_no_other() {
    let p = common::corpus_program("sma_crossover");
    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB", "SPY", "DDD"], (2022, 1, 3), 400, 11);
    let client = common::client(&p, &ds);
    let all = replayed(&p, &client, &ExecConfig::from_program(&p), &Replay::default()).unwrap().0;
    let n = all.bars.len();
    let mut cfg = ExecConfig::from_program(&p);
    cfg.start = Some(all.bars[n / 2]);
    cfg.end = Some(all.bars[n - 20]);
    let whole_stream = Replay {
        whole_stream: true,
        ..Replay::default()
    };
    let whole = replayed(&p, &client, &cfg, &whole_stream).unwrap().0;
    let every = Replay {
        checkpoint_every: Some(CheckpointEvery::Bars(30)),
        ..Replay::default()
    };
    // The run that keeps its history records no bound (in a store of its own).
    let apart = common::client(&p, &ds);
    let (kept_whole, whole_keys) = replayed(&p, &apart, &cfg, &every).unwrap();
    assert_eq!(digest(&kept_whole), digest(&whole));
    assert!(whole_keys.len() >= 3 && whole_keys.iter().all(|key| checkpoints::read(&apart, key).unwrap().bound.is_empty()));
    let history = cfg.clone();
    cfg.trim_stores = true;
    let (full, keys) = replayed(&p, &client, &cfg, &every).unwrap();
    assert_eq!(digest(&full), digest(&whole));
    assert_eq!(full.run_id, whole.run_id, "how much of the stream is kept is outside the run's id");
    assert!(keys.len() >= 3, "{} checkpoints", keys.len());
    for key in &keys {
        let cp = checkpoints::read(&client, key).unwrap();
        assert!(cp.bound.iter().any(|f| *f != i64::MIN), "the checkpoint of {} records no bound", cp.last_bar);
        let from = Replay {
            from: Some(cp.clone()),
            ..Replay::default()
        };
        let (resumed, _) = replayed(&p, &client, &cfg, &from).unwrap();
        assert_eq!(digest(&resumed), digest(&full), "resumed from the checkpoint of {}", cp.last_bar);
        let under_none = Replay {
            from: Some(cp),
            whole_stream: true,
            ..Replay::default()
        };
        let e = replayed(&p, &client, &cfg, &under_none).expect_err("a resume under another bound is refused");
        assert!(e.to_string().contains("another bound") && e.to_string().contains("E-183"), "{}", e);
        let e = replayed(&p, &client, &history, &from).expect_err("a resume by the run that keeps its history is refused");
        assert!(e.to_string().contains("another bound") && e.to_string().contains("E-183"), "{}", e);
    }
}

/// A run whose stores are trimmed (through the library, as above) resumes
/// from a checkpoint taken before it dropped a row to the unbroken run,
/// which holds every row until then and derives behind the eviction's
/// cutoff what the whole history derives (E-180, E-183): here the previous
/// row of a name away for longer than the memo's horizon, at its first bar
/// back. Resumed as if its stores were trimmed (the trim had run, and
/// dropped nothing), the run answered that read from the memo the restore
/// cleared, with nothing, and halted. Every later checkpoint, taken once
/// rows were dropped, resumes to the unbroken run too.
#[test]
fn a_trimmed_run_resumes_from_a_checkpoint_taken_before_it_dropped_a_row_to_the_unbroken_run() {
    let src = common::StrategyParts {
        name: "earlyabsent".into(),
        params: "    w : Scalar = 0.02".into(),
        rules: [
            "    rel back(A: Equity, @T, T0: Timestamp, P0: Price<USD>)",
            "    back(A, T, T0, P0) :- universe(A, T), prev_row(A, T, T0), close(A, T0, P0).",
        ]
        .join("\n"),
        decides: [
            "    decide(T, hold(A, w)) :- back(A, T, T0, P0), close(A, T, P), P > P0.",
            "    decide(T, hold(A, 0)) :- held(A, T, _), back(A, T, T0, P0), close(A, T, P), P <= P0.",
        ]
        .join("\n"),
        execution: common::FRICTIONLESS.into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&src, "earlyabsent");
    let names: Vec<String> = (0..8).map(|i| format!("S{:03}", i)).collect();
    let syms: Vec<&str> = names.iter().map(String::as_str).collect();
    let mut ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2018, 1, 2), 120, 29);
    let mut bars: Vec<i64> = ds.facts["close"].iter().filter_map(|tu| tu[1].as_time()).collect();
    bars.sort_unstable();
    bars.dedup();
    // S007 has no bar from the 3rd to the 17th: three weeks away.
    let away = bars[2]..=bars[16];
    for rel in ["open", "high", "low", "close", "volume"] {
        ds.facts.get_mut(rel).unwrap().retain(|tu| {
            let (Some(e), Some(t)) = (tu[0].as_equity(), tu[1].as_time()) else { return true };
            !(e == 7 && away.contains(&t))
        });
    }
    let client = common::client(&p, &ds);
    let mut cfg = ExecConfig::from_program(&p);
    let whole = replayed(&p, &client, &cfg, &Replay::default()).unwrap().0;
    cfg.trim_stores = true;
    cfg.halt_behind_window = true;
    let every = Replay {
        checkpoint_every: Some(CheckpointEvery::Bars(5)),
        ..Replay::default()
    };
    let (full, keys) = replayed(&p, &client, &cfg, &every).unwrap();
    assert_eq!(digest(&full), digest(&whole));
    assert!(full.stats.trimmed_rows > 0, "nothing was trimmed");
    assert_eq!(full.stats.horizon_misses, 0, "the unbroken run answered a read with nothing");
    assert!(whole.decisions.iter().filter(|d| d.t > bars[16]).count() > 20, "{} decisions", whole.decisions.len());
    let (mut before, mut after) = (0, 0);
    for key in &keys {
        let cp = checkpoints::read(&client, key).unwrap();
        if cp.stats.trimmed_rows == 0 && cp.last_bar < bars[17] {
            before += 1;
        } else if cp.stats.trimmed_rows > 0 {
            after += 1;
        }
        let at = abt_kernel::kernel::time::format_timestamp(cp.last_bar);
        let from = Replay { from: Some(cp), ..Replay::default() };
        let (resumed, _) = replayed(&p, &client, &cfg, &from).unwrap_or_else(|e| panic!("resumed from the checkpoint of {}: {}", at, e));
        assert_eq!(digest(&resumed), digest(&full), "resumed from the checkpoint of {}", at);
    }
    assert!(
        before >= 2 && after >= 3,
        "{} checkpoints before S007 was back and no row dropped, {} after rows were dropped",
        before,
        after
    );
}

/// A trimmed run resumed from a checkpoint taken while a name is away, once
/// rows were dropped (ERRATA E-184), on three books: a name's previous row
/// and a first row bought otherwise, and two recursions over the previous
/// row from the first (a mean that forgets, a count of the name's rows that
/// does not). The restore clears the memo and what was kept of each entity,
/// and the resumed run had no eviction cutoff until its first barrier: its
/// first warm-up derived every label of the history from the trimmed
/// stores, and took every old absence for one it knew, so S007, back at the
/// 120th bar, was bought as a first row, and the recursion restarted from
/// the rows held, without a word. The checkpoint holds the cutoffs and the
/// resumed run warms from its bar: a read behind them is answered from what
/// the run has kept since, or counted. Asked to halt on such a read, every
/// resumed run halts or is the unbroken run; made to go on, one that
/// differs counts what it answered with nothing.
#[test]
fn a_trimmed_run_resumed_from_a_checkpoint_taken_while_a_name_is_away_reads_behind_its_window_as_the_unbroken_run_or_halts() {
    let books = [
        (
            "resume_away",
            "    w : Scalar = 0.02\n    w0 : Scalar = 0.03",
            [
                "    rel back(A: Equity, @T, T0: Timestamp, P0: Price<USD>)",
                "    back(A, T, T0, P0) :- universe(A, T), prev_row(A, T, T0), close(A, T0, P0).",
                "    rel fresh(A: Equity, @T)",
                "    fresh(A, T) :- first_row(A, T).",
            ]
            .join("\n"),
            [
                "    decide(T, hold(A, w)) :- back(A, T, T0, P0), close(A, T, P), P > P0.",
                "    decide(T, hold(A, 0)) :- held(A, T, _), back(A, T, T0, P0), close(A, T, P), P <= P0.",
                "    decide(T, hold(A, w0)) :- fresh(A, T).",
            ]
            .join("\n"),
        ),
        (
            "resume_away_rec",
            "    w : Scalar = 0.02",
            [
                "    rel lvl(A: Equity, @T, X: Price<USD>)",
                "    lvl(A, T, P) :- first_row(A, T), close(A, T, P).",
                "    lvl(A, T, X) :- universe(A, T), close(A, T, P), prev_row(A, T, T0), lvl(A, T0, X0), X = 0.9 * X0 + 0.1 * P.",
            ]
            .join("\n"),
            [
                "    decide(T, hold(A, w)) :- lvl(A, T, X), close(A, T, P), P > X.",
                "    decide(T, hold(A, 0)) :- held(A, T, _), lvl(A, T, X), close(A, T, P), P <= X.",
            ]
            .join("\n"),
        ),
        // A count of each name's rows, which a start from the rows held
        // changes at every bar.
        (
            "resume_away_count",
            "    w : Scalar = 0.0002",
            [
                "    rel seen(A: Equity, @T, K: Scalar)",
                "    seen(A, T, K) :- first_row(A, T), K = 1.",
                "    seen(A, T, K) :- universe(A, T), prev_row(A, T, T0), seen(A, T0, K0), K = K0 + 1.",
            ]
            .join("\n"),
            ["    decide(T, hold(A, W)) :- seen(A, T, K), W = w * K."].join("\n"),
        ),
    ];
    for (name, params, rules, decides) in books {
        let src = common::StrategyParts {
            name: name.into(),
            params: params.into(),
            rules,
            decides,
            execution: common::FRICTIONLESS.into(),
            ..Default::default()
        }
        .render();
        let p = common::program(&src, name);
        let names: Vec<String> = (0..8).map(|i| format!("S{:03}", i)).collect();
        let syms: Vec<&str> = names.iter().map(String::as_str).collect();
        let mut ds = abt_kernel::data::synthetic_for_program(&p, &syms, (2018, 1, 2), 200, 29);
        let mut bars: Vec<i64> = ds.facts["close"].iter().filter_map(|tu| tu[1].as_time()).collect();
        bars.sort_unstable();
        bars.dedup();
        // S007 has no bar from the 30th to the 119th.
        let away = bars[30]..bars[120];
        for rel in ["open", "high", "low", "close", "volume"] {
            ds.facts.get_mut(rel).unwrap().retain(|tu| {
                let (Some(e), Some(t)) = (tu[0].as_equity(), tu[1].as_time()) else { return true };
                !(e == 7 && away.contains(&t))
            });
        }
        let client = common::client(&p, &ds);
        let whole = replayed(&p, &client, &ExecConfig::from_program(&p), &Replay::default()).unwrap().0;
        let mut cfg = ExecConfig::from_program(&p);
        cfg.trim_stores = true;
        cfg.halt_behind_window = true;
        let every = Replay {
            checkpoint_every: Some(CheckpointEvery::Bars(5)),
            ..Replay::default()
        };
        let (full, keys) = replayed(&p, &client, &cfg, &every).unwrap_or_else(|e| panic!("{}: the unbroken run: {}", name, e));
        eprintln!(
            "{}: unbroken, {} rows dropped, {} reads behind the horizon, {} answered with nothing",
            name, full.stats.trimmed_rows, full.stats.horizon_reads, full.stats.horizon_misses
        );
        let unbroken_equal = digest(&full) == digest(&whole);
        let (mut tried, mut back, mut failed) = (0, 0, Vec::new());
        for key in &keys {
            let cp = checkpoints::read(&client, key).unwrap();
            // Once S007 is back, nothing the book with no recursion reads is
            // behind the window: resumed, it is the unbroken run.
            if name == "resume_away" && cp.stats.trimmed_rows > 0 && cp.last_bar >= bars[125] {
                back += 1;
                let at = abt_kernel::kernel::time::format_timestamp(cp.last_bar);
                match replayed(&p, &client, &cfg, &Replay { from: Some(cp), ..Replay::default() }) {
                    Ok((r, _)) if digest(&r) == digest(&full) => {}
                    Ok(_) => failed.push(format!("from {}, after S007 is back: differs from the unbroken run", at)),
                    Err(e) => failed.push(format!("from {}, after S007 is back: {}", at, e)),
                }
                continue;
            }
            // Every other checkpoint once rows were dropped: taken while
            // S007 was away, or after it was back (a recursion resumed reads
            // behind the cutoffs at its first bar, every name's chain).
            if cp.stats.trimmed_rows == 0 || cp.last_bar <= bars[45] {
                continue;
            }
            if cp.last_bar < bars[115] {
                tried += 1;
            } else {
                back += 1;
            }
            let at = abt_kernel::kernel::time::format_timestamp(cp.last_bar);
            let before = cp.stats.horizon_misses;
            let mut going = cfg.clone();
            going.halt_behind_window = false;
            let (r, _) = replayed(
                &p,
                &client,
                &going,
                &Replay {
                    from: Some(cp.clone()),
                    ..Replay::default()
                },
            )
            .unwrap_or_else(|e| panic!("{} from {}: {}", name, at, e));
            let misses = r.stats.horizon_misses - before;
            eprintln!(
                "{} from {}, going on: {}, {} answered with nothing since",
                name,
                at,
                if digest(&r) == digest(&full) { "the unbroken run" } else { "differs" },
                misses
            );
            if digest(&r) != digest(&full) && misses == 0 {
                failed.push(format!("from {}, going on: differs from the unbroken run and counts no read behind its window", at));
            }
            match replayed(&p, &client, &cfg, &Replay { from: Some(cp), ..Replay::default() }) {
                Ok((r, _)) if digest(&r) != digest(&full) => failed.push(format!("from {}, asked to halt: it went on and differs from the unbroken run", at)),
                Ok(_) => {}
                Err(e) if e.to_string().contains(abt_wire::BEHIND_WINDOW) => {}
                Err(e) => failed.push(format!("from {}: {}", at, e)),
            }
        }
        assert!(tried >= 5, "{}: {} checkpoints taken while S007 was away", name, tried);
        assert!(back >= 3, "{}: {} checkpoints taken once S007 was back", name, back);
        assert!(failed.is_empty(), "{}:\n  {}", name, failed.join("\n  "));
        assert!(unbroken_equal && full.stats.horizon_misses == 0, "{}: the unbroken run differs from the whole run", name);
    }
}

fn golden() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests").join("golden").join("program_hashes.tsv")
}

/// H(P) is stable across releases (A-6): every corpus program's and both
/// books' hashes as written. A change to the normal form changes them all
/// and is blessed with ABT_BLESS=1 in a commit that says so.
#[test]
fn program_hashes_are_stable() {
    let mut text = String::new();
    for path in common::golden_programs() {
        let (p, _) = golden_inputs(&path).unwrap();
        let h = abt_kernel::compiler::normalise(&p).hash;
        assert_eq!(h.len(), 64);
        text.push_str(&format!("{}\t{}\n", p.strategy, h));
    }
    if std::env::var_os("ABT_BLESS").is_some() {
        std::fs::write(golden(), &text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(golden()).expect("tests/golden/program_hashes.tsv (ABT_BLESS=1 writes it)");
    assert_eq!(text, want, "H(P) changed; bless with ABT_BLESS=1 in a commit naming the change");
}
