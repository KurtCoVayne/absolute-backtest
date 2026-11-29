//! `abt plan`, `abt lineage` and `abt dispute` (Q-9) through the binary,
//! over a store served in the process and a kernel service beside it: a
//! plan checked (its hash, its steps, the trials it will count), run, its
//! outcomes reported from the data layer, its lineage counted and disputed,
//! and dropped; the compiler's plan of a program is `abt show plan`.

use std::path::PathBuf;
use std::process::{Command, Output};

fn abt(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_abt")).args(args).current_dir(abt_tests::repo_root()).output().expect("abt runs")
}

fn text(o: &Output) -> (String, String) {
    (String::from_utf8_lossy(&o.stdout).to_string(), String::from_utf8_lossy(&o.stderr).to_string())
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("abt-plan-cli-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

const LIBRARY: [&str; 2] = ["corpus-v2/catalog", "corpus-v2/lib"];

/// The stored rows each run of an execution dropped behind its horizon,
/// from the `stats` row of the report it wrote to the store.
fn rows_dropped(store: &str, outcomes: &serde_json::Value) -> Vec<u64> {
    outcomes
        .as_array()
        .expect("the execution's outcomes")
        .iter()
        .map(|o| {
            let run = o["run_id"].as_str().expect("an outcome's run");
            let q = abt(&["data", "query", "--store", store, &format!("kernel.{}.report", run)]);
            let out = text(&q).0;
            let at = out.find("trimmed_rows").unwrap_or_else(|| panic!("run {}: no stats row in its report: {}", run, out));
            out[at..]
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .unwrap_or_else(|_| panic!("run {}: the stats row's trimmed_rows: {}", run, &out[at..]))
        })
        .collect()
}

/// `abt plan run --history window|all` (ERRATA E-180): the history every run
/// of the plan keeps while it runs, read from each run's stored report over
/// a market longer than the program's horizon: a run drops rows behind its
/// horizon when the plan chooses and under `window`, and none under `all`.
/// The outcomes are the same whichever it is (a run made again another way
/// is the same run, into the same store). A word that is neither is
/// refused, naming it, before anything runs: by a dry run and a check too.
/// A command that makes no run refuses the option, naming itself.
#[test]
fn plan_run_takes_the_history_its_runs_keep() {
    let dir = scratch("history");
    let store = dir.join("store").to_string_lossy().to_string();
    let mut args = vec!["data", "ingest", "--store", &store, "--adapter", "synthetic", "--class", "equity", "--days", "400"];
    args.extend(LIBRARY);
    assert_eq!(abt(&args).status.code(), Some(0));
    let program = abt_tests::repo_root().join("corpus-v2/strategies/sma_crossover.dsl");
    let plan = dir.join("one.plan");
    std::fs::write(&plan, format!("study one {{\n  program {}\n  grid {{ fast = 10d, 20d }}\n}}\n", program.display())).unwrap();
    let plan = plan.to_string_lossy().to_string();
    let with = |cmd: &[&str], history: Option<&str>| {
        let mut a: Vec<&str> = cmd.to_vec();
        if let Some(h) = history {
            a.extend(["--history", h]);
        }
        a.push(&plan);
        a.extend(LIBRARY);
        a.extend(["--store", store.as_str()]);
        abt(&a)
    };
    let outcomes = |history: Option<&str>| {
        let o = with(&["plan", "run", "--json"], history);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "{:?}: {}\n{}", history, out, err);
        let ex: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(ex["outcomes"].as_array().map(|a| a.len()), Some(2), "{:?}", history);
        ex["outcomes"].clone()
    };
    let chosen = outcomes(None);
    let dropped = rows_dropped(&store, &chosen);
    assert!(dropped.iter().all(|n| *n > 0), "the plan's own choice, a grid's runs: {:?} rows dropped", dropped);
    let all = outcomes(Some("all"));
    assert_eq!(all, chosen, "--history all");
    assert_eq!(rows_dropped(&store, &all), vec![0, 0], "--history all");
    let window = outcomes(Some("window"));
    assert_eq!(window, chosen, "--history window");
    let dropped = rows_dropped(&store, &window);
    assert!(dropped.iter().all(|n| *n > 0), "--history window: {:?} rows dropped", dropped);
    for cmd in [&["plan", "run"][..], &["plan", "run", "--dry-run"][..], &["plan", "check"][..]] {
        let o = with(cmd, Some("recent"));
        let (out, err) = text(&o);
        assert_ne!(o.status.code(), Some(0), "{:?}: {}\n{}", cmd, out, err);
        assert!(err.contains("`recent` is not `window` or `all`"), "{:?}: {}", cmd, err);
        assert!(!out.contains("would run"), "{:?}: {}", cmd, out);
    }
    let o = with(&["plan", "check"], Some("window"));
    assert_eq!(o.status.code(), Some(0), "{:?}", text(&o));
    let o = with(&["plan", "report"], Some("all"));
    let (out, err) = text(&o);
    assert_ne!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(err.contains("--history is an option of") && err.contains("`abt plan report`"), "{}", err);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A plan with a `ledger` step under `--history window` (ERRATA E-180) is
/// refused before any run is made, naming the step, by `abt plan run`, its
/// dry run and `abt plan check`: the step queries the run its kernel holds,
/// which a run that keeps only its window does not answer. Left to the
/// plan, the run the step reads keeps its history. `abt plan reveal` runs
/// its reveal step alone and takes the option: its run drops rows behind
/// its horizon under `window` and none under `all`.
#[test]
fn a_plan_with_a_ledger_step_refuses_history_window_before_any_run_and_a_reveal_takes_the_option() {
    let dir = scratch("ledger-history");
    let store = dir.join("store").to_string_lossy().to_string();
    let mut args = vec!["data", "ingest", "--store", &store, "--adapter", "synthetic", "--class", "equity", "--days", "600"];
    args.extend(LIBRARY);
    assert_eq!(abt(&args).status.code(), Some(0));
    let program = abt_tests::repo_root().join("corpus-v2/strategies/sma_crossover.dsl");
    let plan = dir.join("led.plan");
    std::fs::write(
        &plan,
        format!(
            "study led {{\n  program {}\n  holdout trailing:6mo\n  steps {{ run main\n ledger rows: above of main into above_rows\n reveal later of main }}\n}}\n",
            program.display()
        ),
    )
    .unwrap();
    let plan = plan.to_string_lossy().to_string();
    let with = |cmd: &[&str], rest: &[&str]| {
        let mut a: Vec<&str> = cmd.to_vec();
        a.push(&plan);
        a.extend(rest);
        a.extend(LIBRARY);
        a.extend(["--store", store.as_str()]);
        abt(&a)
    };
    for cmd in [
        &["plan", "run", "--history", "window"][..],
        &["plan", "run", "--dry-run", "--history", "window"][..],
        &["plan", "check", "--history", "window"][..],
    ] {
        let o = with(cmd, &[]);
        let (out, err) = text(&o);
        assert_ne!(o.status.code(), Some(0), "{:?}: {}\n{}", cmd, out, err);
        assert!(
            err.contains("step `rows`") && err.contains("keeps only its window") && err.contains("--history all"),
            "{:?}: {}",
            cmd,
            err
        );
    }
    let o = with(&["plan", "run", "--json"], &[]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    let ex: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(ex["ledgers"].as_array().map(|a| a.len()), Some(1), "{}", out);
    assert_eq!(rows_dropped(&store, &ex["outcomes"]), vec![0], "the run the ledger step reads keeps its history");
    for (history, drops) in [("window", true), ("all", false)] {
        let o = with(&["plan", "reveal", "--json", "--history", history], &["later"]);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "{}: {}\n{}", history, out, err);
        let ex: serde_json::Value = serde_json::from_str(&out).unwrap();
        let dropped = rows_dropped(&store, &ex["outcomes"]);
        assert_eq!(dropped.len(), 1, "{}: {}", history, out);
        assert_eq!(dropped[0] > 0, drops, "--history {}: the reveal's run dropped {} rows", history, dropped[0]);
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_plan_is_checked_run_reported_and_dropped() {
    let dir = scratch("plan");
    let store = dir.join("store").to_string_lossy().to_string();
    let mut args = vec!["data", "ingest", "--store", &store, "--adapter", "synthetic", "--class", "equity", "--days", "400"];
    args.extend(LIBRARY);
    assert_eq!(abt(&args).status.code(), Some(0));
    let program = abt_tests::repo_root().join("corpus-v2/strategies/sma_crossover.dsl");
    let plan = dir.join("sweep.plan");
    std::fs::write(
        &plan,
        format!(
            "# two speeds of the crossover\nstudy sweep {{\n  program {}\n  grid {{ fast = 10d, 20d }}\n  holdout trailing:1y\n}}\n",
            program.display()
        ),
    )
    .unwrap();
    let plan = plan.to_string_lossy().to_string();
    let with = |cmd: &[&str]| {
        let mut a: Vec<&str> = cmd.to_vec();
        a.push(&plan);
        a.extend(LIBRARY);
        a.extend(["--store", store.as_str()]);
        abt(&a)
    };
    let o = with(&["plan", "check"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.starts_with("plan sweep "), "{}", out);
    assert!(out.contains("program sma_crossover "), "{}", out);
    assert!(out.contains("s0   grid main") && out.contains("main: 2 runs, one per point"), "{}", out);
    assert!(out.contains("holdout trailing:1y"), "the normal form: {}", out);
    let hash = out.lines().next().unwrap().split_whitespace().nth(2).unwrap().to_string();
    let o = with(&["plan", "run", "--json"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    let ex: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(ex["hash"].as_str(), Some(hash.as_str()));
    assert_eq!(ex["outcomes"].as_array().map(|a| a.len()), Some(2));
    assert_eq!(ex["trials"].as_u64(), Some(2));
    // The report the default steps' `report` wrote: its tables, the forty
    // biases among them.
    let o = with(&["plan", "report"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.contains("\nsummary\n") && out.contains("\nbiases\n"), "{}", out);
    let summary: Vec<&str> = out.lines().skip_while(|l| *l != "summary").skip(2).take_while(|l| l.starts_with("  ")).collect();
    assert_eq!(summary.len(), 2, "{}", out);
    assert!(summary.iter().all(|l| l.starts_with("  main ")), "{:?}", summary);
    assert!(out.contains("look-ahead") && out.contains("tail-risk neglect"), "{}", out);
    let o = with(&["plan", "report", "--json"]);
    assert_eq!(text(&o).0.matches("\"best\":true").count(), 1, "{:?}", text(&o));
    // One test and one claim outside the plan, on one of its runs, each a
    // counted trial; a feed statistic and the activation of the run.
    // The point that traded (a run that never trades has constant returns,
    // which a test refuses).
    let traded = ex["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["returns"]["sharpe"].as_f64().is_some_and(|s| s != 0.0))
        .expect("a point that traded");
    let run_id = traded["run_id"].as_str().unwrap().to_string();
    let q = |cmd: &[&str]| {
        let mut a: Vec<&str> = cmd.to_vec();
        a.extend(["--store", store.as_str()]);
        abt(&a)
    };
    let returns = format!("returns of {}", run_id);
    let mut test = vec!["test", "ljung_box", "on"];
    test.extend(returns.split(' '));
    test.extend(["--with", "lags=5"]);
    let o = q(&test);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.starts_with("ljung_box@") && out.contains("statistic ") && out.contains("counted in lineage"), "{}", out);
    let claim = "positive : nw_mean on returns of the_run expect statistic > -1000";
    let o = q(&["claim", claim, "--run", &run_id]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.contains("verdict: holds"), "{}", out);
    let o = q(&["feed", "coverage", "--run", &run_id]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.starts_with("coverage\n") && out.contains("close"), "{}", out);
    let o = q(&["activation", "--run", &run_id]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.contains("activation.rules") && out.contains("activation.effective"), "{}", out);
    // The lineage: one member, two trials; a dispute is a row.
    let p = program.to_string_lossy().to_string();
    let lineage = |cmd: &[&str]| {
        let mut a: Vec<&str> = cmd.to_vec();
        a.push(&p);
        a.extend(LIBRARY);
        a.extend(["--store", store.as_str()]);
        abt(&a)
    };
    let o = lineage(&["lineage"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.contains("sma_crossover root") && out.contains("trials 4: 1 claim, 1 test, 2 trial"), "{}", out);
    let o = lineage(&["dispute", "--reason", "a revision, not a copy"]);
    assert_eq!(o.status.code(), Some(0), "{:?}", text(&o));
    let (out, _) = text(&lineage(&["lineage"]));
    assert!(out.contains("dispute ") && out.contains("a revision, not a copy"), "{}", out);
    // Dropped, the plan has no report row in query.plans; its trials stay.
    let o = with(&["plan", "drop"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.starts_with("dropped plan sweep"), "{}", out);
    assert!(text(&lineage(&["lineage"])).0.contains("trials 4"));
    // A plan file with an unknown step is refused with its reason.
    std::fs::write(&plan, format!("study sweep {{ program {}\n steps {{ reveal r of nowhere }} }}", program.display())).unwrap();
    let o = with(&["plan", "check"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o).1.contains("no step is"), "{:?}", text(&o));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_compilers_plan_is_show_plan() {
    let o = abt(&["show", "plan", "--strategy", "sma_crossover", LIBRARY[0], LIBRARY[1], "corpus-v2/strategies/sma_crossover.dsl"]);
    let (out, err) = text(&o);
    assert_eq!(o.status.code(), Some(0), "{}\n{}", out, err);
    assert!(out.contains("sma_crossover::above"), "{}", out);
}

#[test]
fn a_plan_check_prints_the_after_and_percentage_hold_outs() {
    let dir = scratch("holdouts");
    let store = dir.join("store").to_string_lossy().to_string();
    let mut args = vec!["data", "ingest", "--store", &store, "--adapter", "synthetic", "--class", "equity", "--days", "400"];
    args.extend(LIBRARY);
    assert_eq!(abt(&args).status.code(), Some(0));
    let program = abt_tests::repo_root().join("corpus-v2/strategies/sma_crossover.dsl");
    let plan = dir.join("holdouts.plan");
    let plan_text = plan.to_string_lossy().to_string();
    let check = |holdout: &str| {
        std::fs::write(
            &plan,
            format!(
                "study h {{\n  program {}\n  holdout {}\n  steps {{ run main\n reveal later of main }}\n}}\n",
                program.display(),
                holdout
            ),
        )
        .unwrap();
        let mut a = vec!["plan", "check", plan_text.as_str()];
        a.extend(LIBRARY);
        a.extend(["--store", store.as_str()]);
        abt(&a)
    };
    // The forms of E-97, each in the normal form as one text.
    for (written, shown) in [
        ("after 2023-01-02", "holdout after 2023-01-02"),
        ("after 2023-01-02T09:30:00.000000001", "holdout after 2023-01-02T09:30:00.000000001"),
        ("trailing:20%", "holdout trailing:20%"),
        ("trailing:6mo", "holdout trailing:6mo"),
        ("trailing:24mo", "holdout trailing:2y"),
    ] {
        let o = check(written);
        let (out, err) = text(&o);
        assert_eq!(o.status.code(), Some(0), "{}: {}\n{}", written, out, err);
        assert!(out.contains(shown), "{}: {}", written, out);
    }
    let o = check("after soon");
    assert_eq!(o.status.code(), Some(1));
    assert!(text(&o).1.contains("not a time"), "{:?}", text(&o));
    std::fs::remove_dir_all(&dir).unwrap();
}
