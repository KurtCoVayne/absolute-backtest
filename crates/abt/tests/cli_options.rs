//! The command line rejects malformed option values instead of falling back
//! to a default, refuses an executor setting given as an option (the
//! program's `execution` block owns every one), reports a missing data
//! directory once, documents every option it accepts, and says when
//! `explain` is asked about a bar that is not in the time domain.

use abt_tests as common;

use std::process::Command;

/// The program files, relative to the crate root the commands run in.
const CATALOG: &str = "corpus-v2/catalog";
const LIB: &str = "corpus-v2/lib";
const SMA: &str = "corpus-v2/strategies/sma_crossover.dsl";

fn abt(args: &[&str]) -> (i32, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_abt")).args(args).current_dir(abt_tests::repo_root()).output().expect("abt runs");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn malformed_option_values_are_errors_naming_the_option() {
    let cases: &[(&[&str], &str, &str)] = &[
        (&["run", "--strategy", "sma_crossover", "--synthetic", "--days", "abc", "--quiet", CATALOG, LIB, SMA], "--days", "abc"),
        (&["run", "--strategy", "sma_crossover", "--synthetic", "--seed", "x", "--quiet", CATALOG, LIB, SMA], "--seed", "x"),
        (
            &["run", "--strategy", "sma_crossover", "--synthetic", "--as-of", "yesterday", "--quiet", CATALOG, LIB, SMA],
            "--as-of",
            "yesterday",
        ),
        (
            &["run", "--strategy", "sma_crossover", "--synthetic", "--start", "soon", "--quiet", CATALOG, LIB, SMA],
            "--start",
            "soon",
        ),
        (&["run", "--strategy", "sma_crossover", "--synthetic", "--end", "never", "--quiet", CATALOG, LIB, SMA], "--end", "never"),
        (
            &["query", "--strategy", "sma_crossover", "--text", "trace decide at yesterday", "--synthetic", CATALOG, LIB, SMA],
            "time",
            "yesterday",
        ),
    ];
    for (args, opt, value) in cases {
        let (code, stdout, stderr) = abt(args);
        assert_eq!(code, 2, "{:?}\nstdout: {}\nstderr: {}", args, stdout, stderr);
        assert!(stderr.contains(opt) && stderr.contains(value), "{:?}: stderr should name {} and `{}`:\n{}", args, opt, value, stderr);
        assert!(!stdout.contains("strategy sma_crossover over"), "{:?} ran anyway:\n{}", args, stdout);
    }
}

/// Language-v2, 4.3 and 4.5: the executor's fields and the reporting are
/// the program's `execution` and `report` blocks; the options that used to
/// set them are unknown, refused before anything runs, and the refusal
/// says where the setting now lives.
#[test]
fn an_executor_setting_is_not_an_option() {
    for (opt, value) in [
        ("--cash", "1000"),
        ("--commission", "0"),
        ("--slippage-bps", "1"),
        ("--margin", "reg-t"),
        ("--price-relation", "close"),
        ("--lot", "fractional"),
        ("--report-by", "day"),
    ] {
        let (code, stdout, stderr) = abt(&["run", "--strategy", "sma_crossover", "--synthetic", opt, value, "--quiet", CATALOG, LIB, SMA]);
        assert_eq!(code, 1, "{} {}\nstdout: {}\nstderr: {}", opt, value, stdout, stderr);
        assert!(stderr.contains(&format!("unknown option {}", opt)) && stderr.contains("execution block"), "{}: {}", opt, stderr);
        assert!(!stdout.contains("strategy sma_crossover over"), "{} ran anyway:\n{}", opt, stdout);
    }
}

#[test]
fn an_empty_symbol_list_is_rejected() {
    for symbols in ["", " ", "AAA,,BBB"] {
        let (code, stdout, stderr) = abt(&["run", "--strategy", "sma_crossover", "--synthetic", "--symbols", symbols, "--quiet", CATALOG, LIB, SMA]);
        assert_eq!(code, 2, "--symbols {:?}\nstdout: {}\nstderr: {}", symbols, stdout, stderr);
        assert!(stderr.contains("--symbols"), "{}", stderr);
    }
}

#[test]
fn a_missing_data_directory_is_one_error() {
    let dir = std::env::temp_dir().join(format!("abt-cli-{}-nonexistent", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let dir = dir.to_string_lossy().into_owned();
    let (code, _, stderr) = abt(&["run", "--strategy", "sma_crossover", "--data", &dir, CATALOG, LIB, SMA]);
    assert_eq!(code, 2, "{}", stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    assert_eq!(lines.len(), 1, "one error, not one note per file:\n{}", stderr);
    assert!(lines[0].contains("directory not found") && lines[0].contains(&dir), "{}", stderr);
}

/// The usage names every option that remains (the run's data, window and
/// bundle date, the compiler's choices, the outputs and the commands'
/// arguments) and none of the executor's fields.
#[test]
fn usage_documents_every_option() {
    let (code, _, stderr) = abt(&[]);
    assert_eq!(code, 1);
    for opt in [
        "--strategy",
        "--data",
        "--synthetic",
        "--days",
        "--symbols",
        "--seed",
        "--start",
        "--end",
        "--as-of",
        "--param",
        "--plan",
        "--verify-causality",
        "--no-pushdown",
        "--halt-behind-window",
        "--memory-budget",
        "--all",
        "--fills",
        "--nav",
        "--returns",
        "--tables",
        "--ledger",
        "--ledger-out",
        "--quiet",
        "--timing",
        "--text",
        "--at",
        "--checkpoint-every",
        "--checkpoint-dir",
        "--resume",
        "--out",
    ] {
        assert!(stderr.contains(opt), "usage lacks {}:\n{}", opt, stderr);
    }
    for gone in [
        "--rule",
        "--bind",
        "--derivation",
        "--depth",
        "--untested",
        "--cash",
        "--capital",
        "--commission",
        "--slippage-bps",
        "--margin",
        "--price-relation",
        "--lot",
        "--haircut",
        "--report-by",
        "--periods-per-year",
        "--from-norgate",
        "--from-databento",
        "--processing-delay",
    ] {
        assert!(!stderr.contains(gone), "usage still offers {} (the execution and report blocks own it):\n{}", gone, stderr);
    }
    assert!(stderr.contains("`execution` block") && stderr.contains("`report` block"), "{}", stderr);
}

/// The execution block's `price` names a relation with a Price value; one
/// without is refused by the checker (WF-14) before any order could be
/// silently dropped.
#[test]
fn an_execution_price_without_a_price_value_is_rejected() {
    let dir = std::env::temp_dir().join(format!("abt-cli-options-price-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let src = common::StrategyParts {
        name: "priced".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        rules: "    rel up(A: Equity, @T)\n    up(A, T) :- universe(A, T), price_return(A, T, R), R > 0.".into(),
        decides: "    decide(T, trade(A, qty)) :- up(A, T), flat(A, T).".into(),
        execution: "equity_default with { price volume }".into(),
        ..Default::default()
    }
    .render();
    let path = dir.join("priced.dsl");
    std::fs::write(&path, src).unwrap();
    let path = path.to_string_lossy().into_owned();
    let (code, stdout, stderr) = abt(&["run", "--strategy", "priced", "--synthetic", "--days", "100", "--quiet", CATALOG, LIB, &path]);
    assert_ne!(code, 0, "stdout: {}", stdout);
    assert!(stderr.contains("volume") && stderr.contains("Price"), "{}", stderr);
    assert!(!stdout.contains("dropped:"), "the run started and orders were dropped:\n{}", stdout);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_query_outside_the_time_domain_says_so() {
    let (code, stdout, stderr) = abt(&[
        "query",
        "--strategy",
        "sma_crossover",
        "--text",
        "trace decide at 2030-01-01",
        "--synthetic",
        "--days",
        "300",
        CATALOG,
        LIB,
        SMA,
    ]);
    assert_eq!(code, 1, "stdout: {}\nstderr: {}", stdout, stderr);
    assert!(stderr.contains("2030-01-01") && stderr.contains("not a bar"), "{}", stderr);
    assert!(
        !stdout.contains("literal") && !stderr.contains("literal"),
        "a missing bar is not a missing literal:\n{}{}",
        stdout,
        stderr
    );
    // The synthetic market's last bar (300 weekdays from 2022-01-03) is in
    // the domain and still traces.
    let (code, stdout, _) = abt(&[
        "query",
        "--strategy",
        "sma_crossover",
        "--text",
        "trace decide at 2023-02-24",
        "--synthetic",
        "--days",
        "300",
        CATALOG,
        LIB,
        SMA,
    ]);
    assert_eq!(code, 0);
    assert!(stdout.contains("decide#1") && stdout.contains("2023-02-24"), "{}", stdout);
    assert!(abt_tests::repo_root().join(CATALOG).is_dir());
}

/// A run of a program that asks minute bars and decides on days says, where
/// it starts, which levels it reads in place of the minutes (A012;
/// 08-levels, section 11), and prints what the run that reads the minutes
/// prints, which says nothing of levels, but for the coverage line of the
/// relation it read through levels: the stream carried none of its tuples,
/// which is not an empty relation. A program deciding on its base has no
/// level to name.
#[test]
fn a_run_names_the_levels_it_reads_in_place_of_the_base_rows() {
    const RESAMPLED: &str = "corpus-v2/strategies/resampled_momentum.dsl";
    let run = |more: &[&str]| {
        let mut args = vec!["run", "--strategy", "resampled_momentum", "--synthetic", "--days", "40", "--all"];
        args.extend_from_slice(more);
        args.extend_from_slice(&[CATALOG, LIB, RESAMPLED]);
        abt(&args)
    };
    let (code, stdout, stderr) = run(&[]);
    assert_eq!(code, 0, "{}\n{}", stdout, stderr);
    let said: Vec<&str> = stderr.lines().filter(|l| l.starts_with("warning [A012]")).collect();
    assert_eq!(said.len(), 2, "{}", stderr);
    assert!(said[0].contains("`close` is asked @1m and read only on `daily`") && said[0].contains("last on `daily`"), "{}", said[0]);
    assert!(said[1].contains("`volume` is asked @1m and read only on `daily`: sum on `daily` (execution)"), "{}", said[1]);
    assert!(said.iter().all(|l| l.contains("the stream carries no @1m row")), "{}", stderr);
    let (code, rows, stderr) = run(&["--no-pushdown"]);
    assert_eq!(code, 0, "{}\n{}", rows, stderr);
    assert!(!stderr.contains("A012"), "a run that reads the minutes names no level:\n{}", stderr);
    assert!(stdout.lines().any(|l| l.starts_with("decisions: ") && !l.starts_with("decisions: 0 ")), "the run decides:\n{}", stdout);
    let differing: Vec<(&str, &str)> = stdout.lines().zip(rows.lines()).filter(|(a, b)| a != b).collect();
    assert_eq!(stdout.lines().count(), rows.lines().count());
    assert_eq!(differing.len(), 1, "{:?}", differing);
    let (levels, minutes) = differing[0];
    assert!(
        levels.trim_start().starts_with("close ") && levels.contains("read through its levels") && !levels.contains("EMPTY"),
        "{}",
        levels
    );
    assert!(minutes.trim_start().starts_with("close ") && minutes.contains("12000 tuples in the data"), "{}", minutes);
    let (code, stdout, stderr) = abt(&["run", "--strategy", "sma_crossover", "--synthetic", "--days", "60", "--quiet", CATALOG, LIB, SMA]);
    assert_eq!(code, 0, "{}\n{}", stdout, stderr);
    assert!(!stderr.contains("A012"), "{}", stderr);
}

#[test]
fn timing_prints_one_stderr_line_with_every_field() {
    let (code, stdout, stderr) = abt(&["run", "--strategy", "sma_crossover", "--synthetic", "--days", "60", "--timing", "--quiet", CATALOG, LIB, SMA]);
    assert_eq!(code, 0, "{}\n{}", stdout, stderr);
    let lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with("timing ")).collect();
    assert_eq!(lines.len(), 1, "{}", stderr);
    let fields: Vec<(&str, &str)> = lines[0]["timing ".len()..].split(' ').filter_map(|kv| kv.split_once('=')).collect();
    let names: Vec<&str> = fields.iter().map(|(k, _)| *k).collect();
    for want in [
        "load_s",
        "build_s",
        "run_s",
        "total_s",
        "bars",
        "symbols",
        "tuples",
        "decisions",
        "bars_per_s",
        "peak_rss_mb",
        "window_calls",
        "window_bars_solved",
        "window_groups",
        "window_rows_cached",
        "late_tuples",
        "pushed_answers",
        "rss_at_first_barrier_mb",
        "peak_rss_at_first_barrier_mb",
        "prefetch_skipped",
        "rows_walks",
        "rows_walked_bars",
        "horizon_reads",
        "horizon_misses",
        "kept_entity_rows",
        "kept_anchor_rows",
        "made_whole",
    ] {
        assert!(names.contains(&want), "timing lacks {}: {}", want, lines[0]);
    }
    let get = |k: &str| fields.iter().find(|(n, _)| *n == k).unwrap().1;
    assert_eq!(get("bars"), "60", "{}", lines[0]);
    assert_eq!(get("made_whole"), "0", "a run that met nothing behind its window is not made again: {}", lines[0]);
    assert!(get("tuples").parse::<usize>().unwrap() > 0, "{}", lines[0]);
    for k in ["load_s", "build_s", "run_s", "total_s"] {
        assert!(get(k).parse::<f64>().unwrap() >= 0.0, "{}", lines[0]);
    }
    for k in ["peak_rss_mb", "rss_at_first_barrier_mb", "peak_rss_at_first_barrier_mb"] {
        let rss = get(k);
        assert!(rss == "unavailable" || rss.parse::<f64>().unwrap() > 0.0, "{}", lines[0]);
    }
    // What the kernel adds between a barrier and its decisions (A-7.3): one
    // line over every barrier and one over those a decision was scheduled
    // at, which here is every bar.
    for prefix in ["barriers ", "decision barriers "] {
        let line = stderr.lines().find(|l| l.starts_with(prefix)).unwrap_or_else(|| panic!("no `{}` line: {}", prefix, stderr));
        let fields: Vec<(&str, &str)> = line[prefix.len()..].split(' ').filter_map(|kv| kv.split_once('=')).collect();
        let get = |k: &str| fields.iter().find(|(n, _)| *n == k).unwrap_or_else(|| panic!("{} lacks {}", line, k)).1.parse::<f64>().unwrap();
        assert_eq!(get("n"), 60.0, "{}", line);
        assert!(0.0 < get("p50_ms") && get("p50_ms") <= get("p99_ms") && get("p99_ms") <= get("max_ms"), "{}", line);
        assert!(get("mean_ms") <= get("max_ms"), "{}", line);
    }
    // Without the flag there is no timing line.
    let (_, _, stderr) = abt(&["run", "--strategy", "sma_crossover", "--synthetic", "--days", "60", "--quiet", CATALOG, LIB, SMA]);
    assert!(!stderr.contains("timing ") && !stderr.contains("barriers "), "{}", stderr);
}

/// Under `ABT_TIMING_RELS` each derived relation has a line: its seconds,
/// its derivations and, of those, the ones that left a stuck instance or a
/// halt and the ones of a few tuples (all of them on a market of a few
/// names). That a stuck instance and a halt are counted is held by
/// `abt-tests/tests/kernel.rs`, whose programs leave them.
#[test]
fn the_relation_table_counts_each_relations_stuck_and_small_bars() {
    let out = Command::new(env!("CARGO_BIN_EXE_abt"))
        .env("ABT_TIMING_RELS", "1")
        .args(["run", "--strategy", "sma_crossover", "--synthetic", "--days", "60", "--timing", "--quiet", CATALOG, LIB, SMA])
        .current_dir(abt_tests::repo_root())
        .output()
        .expect("abt runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{}", stderr);
    let lines: Vec<Vec<&str>> = stderr.lines().filter(|l| l.starts_with("derive ")).map(|l| l.split_whitespace().collect()).collect();
    assert!(!lines.is_empty(), "{}", stderr);
    for f in &lines {
        // A library's instance has spaces in its name and a relation of a
        // few tuples takes under a millisecond: the counts are the line's
        // last six fields, and the seconds may print as zero.
        let [secs, "s", calls, "calls", stuck, small] = f[f.len().saturating_sub(6)..] else {
            panic!("{:?}", f)
        };
        assert!(secs.parse::<f64>().unwrap() >= 0.0, "{:?}", f);
        let calls: u64 = calls.parse().unwrap();
        assert_eq!(stuck.strip_prefix("stuck_bars=").map(|n| n.parse::<u64>().unwrap()), Some(0), "{:?}", f);
        assert_eq!(small.strip_prefix("small_bars=").map(|n| n.parse::<u64>().unwrap()), Some(calls), "{:?}", f);
    }
}

/// Under `ABT_TIMING_RELS` the `phases` line names every part of a run:
/// those that follow one another (`bind` to `post`), which fit in the run's
/// seconds, and the parts of `stream` (`wait` to `loop_other`), which add up
/// to it. Each is printed to the millisecond.
#[test]
fn the_phases_line_names_the_parts_of_a_run_and_of_its_stream() {
    let out = Command::new(env!("CARGO_BIN_EXE_abt"))
        .env("ABT_TIMING_RELS", "1")
        .args(["run", "--strategy", "sma_crossover", "--synthetic", "--days", "250", "--timing", "--quiet", CATALOG, LIB, SMA])
        .current_dir(abt_tests::repo_root())
        .output()
        .expect("abt runs");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{}", stderr);
    let line = |name: &str| -> Vec<(String, String)> {
        let lines: Vec<&str> = stderr.lines().filter(|l| l.starts_with(name)).collect();
        assert_eq!(lines.len(), 1, "{}", stderr);
        lines[0][name.len()..]
            .split(' ')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    };
    let phases: Vec<(String, f64)> = line("phases ").into_iter().map(|(k, v)| (k, v.parse().unwrap())).collect();
    let run = ["bind", "check", "build", "spec", "push", "open", "stream", "write", "post"];
    let stream = ["wait", "decode", "insert", "fill", "decide", "exec", "inv", "observe", "warm", "trim", "evict", "loop_other"];
    let names: Vec<&str> = phases.iter().map(|(k, _)| k.as_str()).collect();
    assert_eq!(names, run.iter().chain(&stream).chain(&["derive_total"]).copied().collect::<Vec<_>>());
    assert!(phases.iter().all(|(_, v)| *v >= 0.0), "{:?}", phases);
    let sum = |keys: &[&str]| -> f64 { phases.iter().filter(|(k, _)| keys.contains(&k.as_str())).map(|(_, v)| v).sum() };
    assert!((sum(&stream) - sum(&["stream"])).abs() < 0.01, "the parts of the stream: {:?}", phases);
    let run_s: f64 = line("timing ").iter().find(|(k, _)| k == "run_s").unwrap().1.parse().unwrap();
    assert!(sum(&["stream"]) > 0.0 && sum(&run) <= run_s + 0.01, "the parts of a run of {} s: {:?}", run_s, phases);
}

/// `--ledger` names its relations before the run, so a listing it names is
/// kept though no rule reads it (E-141): the book of the names that traded
/// writes the listing's ledger the book of the listed names writes on the
/// same market, a row per name and day. So do `abt table --rel` and the
/// `abt query` forms, which name the relation they read.
#[test]
fn a_ledger_of_the_listing_has_its_rows_when_no_rule_names_it() {
    let dir = std::env::temp_dir().join(format!("abt-cli-options-listed-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let listed = "universe(A, T) :- listed(A, T), traded@base(A, T).";
    let src = std::fs::read_to_string(abt_tests::repo_root().join(SMA)).unwrap();
    assert!(src.contains(listed));
    let traded = dir.join("sma_traded.dsl");
    std::fs::write(&traded, src.replace(listed, "universe(A, T) :- traded@base(A, T).")).unwrap();
    let rows = |strategy: &str, out: &str| -> (usize, usize) {
        let out = dir.join(out);
        let (code, _, stderr) = abt(&[
            "run",
            "--strategy",
            "sma_crossover",
            "--synthetic",
            "--days",
            "60",
            "--ledger",
            "listed,close",
            "--ledger-out",
            out.to_str().unwrap(),
            "--quiet",
            CATALOG,
            LIB,
            strategy,
        ]);
        assert_eq!(code, 0, "{}", stderr);
        let n = |rel: &str| abt_kernel::table::Table::read(&out.join(format!("{}.parquet", rel))).unwrap().len();
        (n("listed"), n("close"))
    };
    let named = rows(SMA, "named");
    assert!(named.0 > 0 && named.1 > 0, "{:?}", named);
    assert_eq!(rows(traded.to_str().unwrap(), "traded"), named);
    let traded = traded.to_str().unwrap();
    let extension = |strategy: &str| -> usize {
        let (code, stdout, stderr) = abt(&[
            "table",
            "--strategy",
            "sma_crossover",
            "--table",
            "extension",
            "--rel",
            "listed",
            "--json",
            "--synthetic",
            "--days",
            "60",
            CATALOG,
            LIB,
            strategy,
        ]);
        assert_eq!(code, 0, "{}", stderr);
        serde_json::from_str::<serde_json::Value>(&stdout).unwrap()["rows"].as_array().unwrap().len()
    };
    assert!(extension(SMA) > 0);
    assert_eq!(extension(traded), extension(SMA));
    let why = |strategy: &str| -> String {
        let (code, stdout, stderr) = abt(&[
            "query",
            "--strategy",
            "sma_crossover",
            "--text",
            "why listed(E1, 2022-01-20)",
            "--synthetic",
            "--days",
            "60",
            CATALOG,
            LIB,
            strategy,
        ]);
        assert_eq!(code, 0, "{}", stderr);
        stdout
    };
    assert!(why(SMA).contains("supplied"), "{}", why(SMA));
    assert_eq!(why(traded), why(SMA));
    let _ = std::fs::remove_dir_all(&dir);
}
