//! Memo eviction (src/kernel/mod.rs `evict_memo`, run by the fold at every
//! decision bar): forced at every bar, it changes no decision, fill or cash
//! figure of any daily corpus strategy; and a run that keeps its whole
//! history, its memo evicted, derives what the run keeping the memo
//! derives, each result at most twice (ERRATA E-190), while a run whose
//! stores are trimmed keeps no result for the run.

#![allow(clippy::result_large_err)]

use abt_tests as common;

use abt_kernel::data::synthetic_daily;
use abt_kernel::kernel::{DataClient, Dataset, ExecConfig, Replay, Value};
use abt_kernel::verify::tv;
use abt_wire::generated::abt::wire::{QueryForm, Scan, View};
use arrow::array::{Array, AsArray};
use arrow::datatypes::DataType;

#[test]
fn forced_eviction_changes_no_result() {
    // The daily market renames its second name and delists its last; the
    // names the strategies cite ("AAA", "BBB", "SPY") stay listed.
    let ds = synthetic_daily(&["AAA", "XYZ", "BBB", "SPY", "DDD"], (2022, 1, 3), 300, 3);
    let mut checked = 0;
    for f in common::dsl_files("strategies") {
        let name = f.file_stem().unwrap().to_string_lossy().to_string();
        let src = std::fs::read_to_string(&f).unwrap();
        if !src.contains("bars @1d") {
            continue;
        }
        let p = common::program(&src, &name);
        let client = common::client(&p, &ds);
        let run = |force: bool| {
            let opts = abt_kernel::kernel::Replay {
                force_memo_eviction: force,
                ..Default::default()
            };
            abt_kernel::kernel::run_on(&p, None, &client, ExecConfig::frictionless(), &opts)
        };
        let (a, b) = (run(false), run(true));
        match (a, b) {
            (Ok(a), Ok(b)) => {
                assert_eq!(a.decisions.len(), b.decisions.len(), "{}", name);
                assert_eq!(a.fills.len(), b.fills.len(), "{}", name);
                assert_eq!(a.final_cash.to_bits(), b.final_cash.to_bits(), "{}", name);
                checked += 1;
            }
            (Err(a), Err(b)) => assert_eq!(a.to_string(), b.to_string(), "{}", name),
            (a, b) => panic!("{}: {:?} vs {:?}", name, a.map(|r| r.final_cash), b.map(|r| r.final_cash)),
        }
    }
    assert!(checked >= 10, "{} strategies checked", checked);
}

/// `synthetic_daily` over `n` names and `days` business days, with a
/// point-in-time `SPX` list: a fifth of the names on it from the first bar,
/// the others joining one after another over the first four fifths of the
/// sample (each a first-time entrant with years of bars behind it, which
/// `prev_row`'s walk goes back over to the calendar's first bar), and one
/// name in four off it for the middle third of its stay and back (a walk
/// back over the gap, and chains stepping from the row before it).
fn listed_market(n: usize, days: usize) -> Dataset {
    let names: Vec<String> = (0..n).map(|i| format!("S{:03}", i)).collect();
    let syms: Vec<&str> = names.iter().map(String::as_str).collect();
    let start = (2008, 1, 2);
    let mut ds = synthetic_daily(&syms, start, days, 7);
    let bars = abt_kernel::data::business_days(start, days);
    let spx = Value::Label(ds.intern_label("SPX"));
    let first = n / 5;
    let joins = |i: usize| if i < first { 0 } else { (i - first) * (days * 4 / 5) / (n - first) };
    let on = |i: usize, k: usize| {
        let j = joins(i);
        let stay = days - j.min(days);
        k >= j && !(i % 4 == 1 && j + stay / 3 <= k && k < j + 2 * stay / 3)
    };
    let index = |ds: &Dataset, v: &Value| match v {
        Value::Equity(s) => ds.symbols.name(*s).strip_prefix('E').and_then(|i| i.parse::<usize>().ok()).map(|i| i - 1),
        _ => None,
    };
    let members = ds.facts.remove("member").unwrap_or_default();
    let kept: Vec<_> = members
        .into_iter()
        .filter(|tu| {
            if tu[2] != spx {
                return true;
            }
            match (index(&ds, &tu[0]), tu[1].as_time().and_then(|t| bars.binary_search(&t).ok())) {
                (Some(i), Some(k)) => on(i, k),
                _ => true,
            }
        })
        .collect();
    ds.facts.insert("member".into(), kept);
    ds
}

/// A relation of the store, every row as text, in the store's order.
fn scan(client: &DataClient, relation: &str) -> Vec<Vec<String>> {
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
    let mut rows = Vec::new();
    for b in &batches {
        // A time as its nanoseconds: the cast to text needs a time zone database.
        let cols: Vec<_> = b
            .columns()
            .iter()
            .map(|c| {
                let c = match c.data_type() {
                    DataType::Timestamp(..) => arrow::compute::cast(c, &DataType::Int64).unwrap(),
                    _ => c.clone(),
                };
                arrow::compute::cast(&c, &DataType::Utf8).unwrap()
            })
            .collect();
        for i in 0..b.num_rows() {
            rows.push(
                cols.iter()
                    .map(|c| c.as_string::<i32>())
                    .map(|s| if s.is_null(i) { String::new() } else { s.value(i).to_string() })
                    .collect(),
            );
        }
    }
    rows
}

/// What a run of `p` writes and derives with its whole history kept and the
/// memo evicted once it holds `memo_min` results: the digest, the ledgers
/// it writes after its last bar, its derivations (every derived relation's
/// memo misses, the ledgers' among them) by relation, the memo's size at
/// the end, and the largest as-of shortcut table at the end
/// (`Kernel::asof_memo_len`).
type Outcome = (Vec<String>, Vec<Vec<Vec<String>>>, Vec<(String, usize)>, usize, usize);

fn outcome(p: &abt_kernel::check::Program, client: &DataClient, memo_min: usize, threads: usize) -> Outcome {
    let mut cfg = ExecConfig::from_program(p);
    cfg.memo_min = memo_min;
    cfg.threads = threads;
    cfg.parallel_min_rows = 1;
    let opts = Replay {
        write_outputs: true,
        ..Default::default()
    };
    let (r, (calls, entries, asof)) = abt_kernel::kernel::run_keeping(p, None, client, cfg, &opts, |_, k| {
        let calls: Vec<(String, usize)> = k.coverage().into_iter().filter(|c| c.derived && c.calls > 0).map(|c| (c.name, c.calls)).collect();
        Ok((calls, k.memo_len(), k.asof_memo_len()))
    })
    .unwrap_or_else(|e| panic!("{} (memo_min {}, {} thread(s)): {}", p.strategy, memo_min, threads, e));
    let ledgers = p.observes.iter().map(|o| scan(client, &format!("kernel.{}.ledger.{}", r.run_id, o.rel))).collect();
    (tv::digest(&r), ledgers, calls, entries, asof)
}

/// The run keeping every result against runs evicting the memo at every
/// barrier and every few hundred results, alone and on four workers: the
/// same digest and ledgers, written into one store (whose duplicate check
/// holds the books equal row for row), and at most twice the derivations
/// of the run keeping every result on as many threads. Before E-190 an
/// as-of walk, a chain stepping back over a gap, and a ledger read after
/// the run derived every evicted bar again at each read.
fn evicted_derives_each_result_at_most_twice(p: &abt_kernel::check::Program, ds: &Dataset) {
    let client = common::client(p, ds);
    let (digest, ledgers, _, _, _) = outcome(p, &client, usize::MAX, 1);
    let fills = digest.iter().filter(|l| l.starts_with("fill ")).count();
    assert!(fills > 20, "{}: {} fills; the book does nothing", p.strategy, fills);
    for threads in [1, 4] {
        let (_, _, calls, entries, _) = outcome(p, &client, usize::MAX, threads);
        let total: usize = calls.iter().map(|c| c.1).sum();
        for memo_min in [0, 500] {
            let name = format!("{} (memo_min {}, {} thread(s))", p.strategy, memo_min, threads);
            let (d, l, c, e, _) = outcome(p, &client, memo_min, threads);
            if d != digest {
                let (at, a, b) = tv::first_difference(&digest, &d).unwrap_or((0, String::new(), String::new()));
                panic!("{}: the evicted run differs at line {}:\n  kept:    {}\n  evicted: {}", name, at, a, b);
            }
            for ((o, a), b) in p.observes.iter().zip(&ledgers).zip(&l) {
                assert!(!a.is_empty(), "{}: the ledger of `{}` is empty", name, o.rel);
                if let Some(i) = (0..a.len().max(b.len())).find(|&i| a.get(i) != b.get(i)) {
                    panic!(
                        "{}: the ledger of `{}` differs at row {} of {}:\n  kept:    {:?}\n  evicted: {:?}",
                        name,
                        o.rel,
                        i,
                        a.len(),
                        a.get(i),
                        b.get(i)
                    );
                }
            }
            assert!(e < entries, "{}: the memo holds {} results evicted and {} kept: nothing was evicted", name, e, entries);
            let evicted: usize = c.iter().map(|c| c.1).sum();
            eprintln!(
                "{}: {} derivations against {} with the memo kept; {} results held at the end against {}",
                name, evicted, total, e, entries
            );
            let over: Vec<String> = c
                .iter()
                .filter_map(|(r, n)| {
                    let k = calls.iter().find(|(q, _)| q == r).map(|q| q.1).unwrap_or(0);
                    (*n > 2 * k).then(|| format!("{} {} against {}", r, n, k))
                })
                .collect();
            assert!(evicted <= 2 * total, "{}: {} derivations evicted against {} kept; over twice: {:?}", name, evicted, total, over);
        }
    }
}

/// A book of the shape of the pipeline's `coin_wema_moo` (ERRATA E-190):
/// weekly closes adjusted by a split chain read `asof` the week, their EMA
/// (a recursion over the entity's previous weekly row) and the library's
/// `row_number` on the weekly calendar (`prev_row`'s walk), a weekly cross
/// read `asof` each day per entity, and a recursion over `prev` for the
/// weeks held.
fn weekly_asof_book() -> abt_kernel::check::Program {
    let rules = [
        "    rel wclose(A: Equity, @W: weekly, P: Price<USD>)",
        "    wclose(A, W, P) :- close@weekly(A, W, P0), cum_split(A, T, C) asof W, P = P0 * C.",
        "    rel wema(A: Equity, @W: weekly, E: Price<USD>)",
        "    wema(A, W, E) :- ewm[ema_l, wclose](A, W, E).",
        "    rel wnum(A: Equity, @W: weekly, K: Count)",
        "    wnum(A, W, K) :- wclose(A, W, _), row_number(A, W, K).",
        "    rel wabove(A: Equity, @W: weekly, X: Scalar)",
        "    wabove(A, W, X) :- wclose(A, W, P), wema(A, W, E), wnum(A, W, K), K >= ema_n, X = case { P > E -> 1 ; else -> 0 }.",
        "    rel wcross(A: Equity, @W: weekly, D: Price<USD>)",
        "    wcross(A, W, D) :- wabove(A, W, 1), S = sum(X) over (W1 in rows[2] min 2, wabove(A, W1, X)), S = 1,",
        "        wclose(A, W, P), wema(A, W, E), D = P - E.",
        "    rel wend(A: Equity, @T)",
        "    wend(A, T) :- universe(A, T), wclose(A, W, _) asof T, W = T.",
        "    rel eligible(A: Equity, @T)",
        "    eligible(A, T) :- universe(A, T), member(A, T, \"SPX\").",
        "    rel cand(A: Equity, @T, S: Scalar)",
        "    cand(A, T, S) :- eligible(A, T), flat(A, T), wcross(A, W, D) asof T, W = T, adj_close(A, T, P), P > 0 USD/share, S = D / P.",
        "    rel wk_held(A: Equity, @T, N: Scalar)",
        "    wk_held(A, T, N) :- in_book(A, T), prev(T, T0), not in_book(A, T0), N = case { wend(A, T) -> 1 ; else -> 0 }.",
        "    wk_held(A, T, N) :- in_book(A, T), prev(T, T0), wk_held(A, T0, N0), D = case { wend(A, T) -> 1 ; else -> 0 }, N = N0 + D.",
        "    rel exiting(A: Equity, @T)",
        "    exiting(A, T) :- held(A, T, _), wk_held(A, T, N), N >= hold_w.",
        "    rel keep(A: Equity, @T)",
        "    keep(A, T) :- held(A, T, _), not exiting(A, T).",
        "    rel n_keep(@T, N: Count)",
        "    n_keep(T, N) :- bar(T), N = count(A) over (keep(A, T)) within (T).",
        "    rel enter(A: Equity, @T)",
        "    enter(A, T) :- K = rank(cand(A, T, S) by (S desc, A asc)) within (T), n_keep(T, N), K + N <= max_pos.",
    ]
    .join("\n");
    let src = common::StrategyParts {
        name: "weekly_asof".into(),
        needs: "need bars @1d complete   need actions, listing   need lists \"SPX\"".into(),
        uses: "calendar, catalog, stat, bars, book, state".into(),
        calendars: Some("weekly = weeks(1)".into()),
        universe: "universe(A, T) :- listed(A, T), traded@base(A, T), member(A, T, \"SPX\").\n    universe(A, T) :- listed(A, T), traded@base(A, T), position(A, T, _).".into(),
        params: "    ema_n : Count = 10\n    ema_l : Scalar = 0.18\n    hold_w : Scalar = 4\n    max_pos : Count = 5\n    qty : Quantity<Shares> = 100 shares".into(),
        rules,
        decides: "    decide(T, hold(A, qty)) :- enter(A, T).\n    decide(T, hold(A, 0 shares)) :- exiting(A, T).".into(),
        execution: common::FRICTIONLESS.into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "weekly_asof")
}

/// A book of the shape of the pipeline's `pvdecouple_moo` (ERRATA E-190):
/// the whole universe ranked at each bar, `rows` windows over the ranks
/// (a derived cross-sectional relation), ranked again, an ATR over the
/// library's `true_range` (`prev_row`'s walk), and each of them observed,
/// two for one name, so that the ledgers read every bar after the run.
fn ranked_observed_book() -> abt_kernel::check::Program {
    let rules = [
        "    rel inputs(A: Equity, @T, P: Price<USD>, V: Quantity<Shares>)",
        "    inputs(A, T, P, V) :- universe(A, T), adj_close(A, T, P), volume(A, T, V0), cum_split(A, T, S), S > 0, V = V0 / S.",
        "    rel prank(A: Equity, @T, R: Count)",
        "    prank(A, T, R) :- R = rank(inputs(A, T, X, Y) by (X asc, A asc)) within (T).",
        "    rel vrank(A: Equity, @T, R: Count)",
        "    vrank(A, T, R) :- R = rank(inputs(A, T, X, Y) by (Y asc, A desc)) within (T).",
        "    rel population(@T, N: Count)",
        "    population(T, N) :- N = count(B) over (inputs(B, T, U, W)) within (T).",
        "    rel ranked(A: Equity, @T, P: Scalar, V: Scalar)",
        "    ranked(A, T, P, V) :- prank(A, T, R1), vrank(A, T, R2), population(T, N), N > 0, P = R1 / N, V = R2 / N.",
        "    rel covar(A: Equity, @T, C: Scalar)",
        "    covar(A, T, C) :- universe(A, T), N = count(X) over (T1 in rows[cov_n], ranked(A, T1, X, Y)), N = cov_n,",
        "        MP = mean(X) over (T1 in rows[cov_n], ranked(A, T1, X, Y)), MV = mean(Y) over (T1 in rows[cov_n], ranked(A, T1, X, Y)),",
        "        MPV = mean(X * Y) over (T1 in rows[cov_n], ranked(A, T1, X, Y)), C = (MPV - MP * MV) * (cov_n / (cov_n - 1)).",
        "    rel crank(A: Equity, @T, R: Count)",
        "    crank(A, T, R) :- R = rank(covar(A, T, C) by (C asc, A asc)) within (T).",
        "    rel covpopulation(@T, N: Count)",
        "    covpopulation(T, N) :- N = count(B) over (covar(B, T, X)) within (T).",
        "    rel factor(A: Equity, @T, F: Scalar)",
        "    factor(A, T, F) :- crank(A, T, R), covpopulation(T, N), N > 0, F = -(R / N).",
        "    rel atr(A: Equity, @T, V: Price<USD>)",
        "    atr(A, T, V) :- universe(A, T), V = mean(R) over (T1 in rows[atr_n], true_range(A, T1, R)).",
        "    rel selected(A: Equity, @T)",
        "    selected(A, T) :- factor(A, T, F), F >= -fraction.",
        // `E6` is the id of the security carrying `S005`: an observation's
        // literal is read as an id (`lit_value`), not resolved as a ticker
        // of a rule is.
        "    observe ranked where A = \"E6\"",
        "    observe covar",
        "    observe factor where A = \"E6\"",
        "    observe atr",
    ]
    .join("\n");
    let src = common::StrategyParts {
        name: "ranked_observed".into(),
        needs: "need bars @1d   need actions, listing   need lists \"SPX\"".into(),
        uses: "calendar, catalog, bars, book, stat".into(),
        universe: "universe(A, T) :- listed(A, T), member(A, T, \"SPX\"), traded@base(A, T).".into(),
        params: "    cov_n : Count = 5\n    fraction : Scalar = 0.2\n    atr_n : Count = 20\n    w : Scalar = 0.05".into(),
        rules,
        silence: "flat".into(),
        decides: "    decide(T, hold(A, w)) :- selected(A, T), atr(A, T, V), V > 0 USD/share.".into(),
        execution: common::FRICTIONLESS.into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "ranked_observed")
}

/// ERRATA E-190 on a weekly book read as of: the walks of `prev_row` and of
/// the program's own as-of reads over bars the eviction dropped, and the
/// chains stepping from a returning name's last row, derive each result at
/// most twice. Under the eviction of before (`scripts/mutations/
/// e-190-evict-all.patch`) every first-time entrant's walk derived every
/// evicted bar again.
#[test]
fn an_untrimmed_run_evicting_its_memo_derives_each_result_at_most_twice_on_a_weekly_book_read_as_of() {
    let p = weekly_asof_book();
    evicted_derives_each_result_at_most_twice(&p, &listed_market(40, 1500));
}

/// ERRATA E-190 on a ranked book with observations: the ledgers an
/// untrimmed run writes after its last bar read every bar of the observed
/// relations, which the eviction no longer drops, and are the ledgers of
/// the run keeping every result.
#[test]
fn an_untrimmed_run_evicting_its_memo_derives_each_result_at_most_twice_on_a_ranked_book_with_observations() {
    let p = ranked_observed_book();
    evicted_derives_each_result_at_most_twice(&p, &listed_market(40, 1500));
}

/// A book that reads a relation no pin holds at an old bar (ERRATA E-190):
/// each name's `vol` (a `rows` mean over the derived `ret`, which reads the
/// library's `prev_row`) at its last spike, found by an as-of read of the
/// sparse `spike`, and observed. `spike` (read through `asof`) and
/// `spike_vol` (observed) are pinned; `vol` is neither read through `asof`
/// nor temporally recursive nor observed, and its result at a spike months
/// behind the cutoff is read at every bar until the next spike.
fn lagged_window_book() -> abt_kernel::check::Program {
    let rules = [
        "    rel ret(A: Equity, @T, R: Scalar)",
        "    ret(A, T, R) :- adj_close(A, T, P), prev_row(A, T, T1), adj_close(A, T1, P1), P1 > 0 USD/share, R = P / P1 - 1.",
        "    rel vol(A: Equity, @T, V: Scalar)",
        "    vol(A, T, V) :- universe(A, T), V = mean(abs(R)) over (T1 in rows[vol_n] min vol_n, ret(A, T1, R)).",
        "    rel spike(A: Equity, @T, S: Scalar)",
        "    spike(A, T, S) :- ret(A, T, R), vol(A, T, V), V > 0, abs(R) > k * V, S = R / V.",
        "    rel spike_vol(A: Equity, @T, V: Scalar)",
        "    spike_vol(A, T, V) :- universe(A, T), spike(A, T1, _) asof T, vol(A, T1, V).",
        "    rel cand(A: Equity, @T, S: Scalar)",
        "    cand(A, T, S) :- spike_vol(A, T, V), V > 0, ret(A, T, R), member(A, T, \"SPX\"), S = R / V.",
        "    rel enter(A: Equity, @T)",
        "    enter(A, T) :- K = rank(cand(A, T, S) by (S asc, A asc)) within (T), K <= max_pos.",
        "    observe spike_vol",
    ]
    .join("\n");
    let src = common::StrategyParts {
        name: "lagged_window".into(),
        needs: "need bars @1d complete   need actions, listing   need lists \"SPX\"".into(),
        uses: "calendar, catalog, stat, bars, book, state".into(),
        universe: "universe(A, T) :- listed(A, T), traded@base(A, T), member(A, T, \"SPX\").".into(),
        params: "    vol_n : Count = 20\n    k : Scalar = 2\n    max_pos : Count = 4\n    wt : Scalar = 0.05".into(),
        rules,
        silence: "flat".into(),
        decides: "    decide(T, hold(A, wt)) :- enter(A, T).".into(),
        execution: common::FRICTIONLESS.into(),
        ..Default::default()
    }
    .render();
    common::program(&src, "lagged_window")
}

/// ERRATA E-190 on a book reading a window at an old bar: a result of a
/// relation no pin holds, asked for behind the cutoff (each name's `vol` at
/// its last spike), is derived once more there and kept for the run
/// (`Kernel::keeps_behind`), not derived again at every bar until the
/// name's next spike, as it was with nothing derived behind the cutoff
/// kept.
#[test]
fn an_untrimmed_run_evicting_its_memo_derives_each_result_at_most_twice_on_a_book_reading_a_window_at_an_old_bar() {
    let p = lagged_window_book();
    evicted_derives_each_result_at_most_twice(&p, &listed_market(40, 1500));
}

/// ERRATA E-190, the derived results and the as-of shortcuts weighed
/// apart: a coin-shaped book over 200 names, whose walks (`prev_row`'s over
/// each late entrant's years before it joined, and over each gap) hold
/// more shortcuts than the run derives results, its memo evicted at a
/// threshold the shortcuts pass and the derived results never reach. The
/// pass drops shortcuts only: the run holds every derived result the run
/// keeping the memo holds and derives each of them once, the same
/// digest. Under the gate of before the shortcuts took the derived results
/// with them.
#[test]
fn an_untrimmed_run_evicting_its_memo_for_its_as_of_shortcuts_alone_keeps_every_derived_result() {
    let p = weekly_asof_book();
    let client = common::client(&p, &listed_market(200, 1500));
    let (digest, _, calls, entries, asof) = outcome(&p, &client, usize::MAX, 1);
    let total: usize = calls.iter().map(|c| c.1).sum();
    let memo_min = entries + 1;
    assert!(
        asof > memo_min,
        "{} as-of shortcuts against {} derived results: the shortcuts alone no longer pass the threshold",
        asof,
        entries
    );
    let (d, _, c, e, a) = outcome(&p, &client, memo_min, 1);
    if d != digest {
        let (at, x, y) = tv::first_difference(&digest, &d).unwrap_or((0, String::new(), String::new()));
        panic!("the evicted run differs at line {}:\n  kept:    {}\n  evicted: {}", at, x, y);
    }
    let evicted: usize = c.iter().map(|c| c.1).sum();
    eprintln!(
        "weekly_asof over 200 names (memo_min {}): {} as-of shortcuts at the end against {} kept; {} results held against {}; {} derivations against {}",
        memo_min, a, asof, e, entries, evicted, total
    );
    assert!(a < asof, "{} as-of shortcuts at the end against {} kept: none was dropped", a, asof);
    assert_eq!((e, evicted), (entries, total), "(results held at the end, derivations) evicted against kept");
}

/// ERRATA E-190 keeps results for the run only in a run that keeps its
/// whole history: `Kernel::memo_pinned` is built only then, and
/// `Kernel::keeps_behind` holds only then. A run whose stores are trimmed
/// reads behind its horizon from what the eviction keeps of each entity
/// (E-184) and holds its horizon, not the history of the relations an
/// untrimmed run pins nor what it derived behind the cutoff. E-190's three
/// books, trimmed, alone and on four workers, keep no result for the run
/// (`Kernel::memo_kept_for_run`), where the same books keeping their whole
/// history, the memo evicted at every barrier, keep their pinned relations'
/// results. Under `scripts/mutations/e-190-kept-when-trimmed.patch` (a
/// result derived behind the cutoff kept whatever the history) the trimmed
/// runs keep some.
#[test]
fn a_trimmed_run_keeps_no_result_for_the_run_where_the_untrimmed_run_keeps_its_pinned_ones() {
    let ds = listed_market(40, 1500);
    let mut failed = Vec::new();
    for p in [weekly_asof_book(), ranked_observed_book(), lagged_window_book()] {
        let mut cfg = ExecConfig::from_program(&p);
        cfg.memo_min = 0;
        let (_, k) = common::run_kernel(&p, &ds, cfg).unwrap_or_else(|e| panic!("{}, untrimmed: {}", p.strategy, e));
        let pinned = k.memo_kept_for_run();
        if pinned == 0 {
            failed.push(format!("{}, untrimmed and evicted at every barrier: nothing kept for the run", p.strategy));
        }
        for threads in [1, 4] {
            let mut cfg = ExecConfig::from_program(&p);
            cfg.trim_stores = true;
            cfg.threads = threads;
            cfg.parallel_min_rows = 1;
            let (_, k) = common::run_kernel(&p, &ds, cfg).unwrap_or_else(|e| panic!("{}, trimmed on {} thread(s): {}", p.strategy, threads, e));
            let s = k.stats();
            eprintln!(
                "{} trimmed ({} thread(s)): {} rows dropped, {} results kept for the run (untrimmed: {}), {} memo entries, {} tuples kept per entity",
                p.strategy,
                threads,
                s.trimmed_rows,
                k.memo_kept_for_run(),
                pinned,
                s.memo_entries,
                s.kept_entity_rows
            );
            if s.trimmed_rows == 0 {
                failed.push(format!("{}, trimmed on {} thread(s): nothing trimmed", p.strategy, threads));
            }
            if k.memo_kept_for_run() > 0 {
                failed.push(format!("{}, trimmed on {} thread(s): {} results kept for the run", p.strategy, threads, k.memo_kept_for_run()));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
