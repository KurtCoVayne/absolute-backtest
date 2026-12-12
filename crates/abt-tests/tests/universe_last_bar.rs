//! 08-levels, L-9.3: the universe's view on a coarser calendar read at each
//! bucket's last bar (rewrite R10, warning A013). The checker writes the
//! view as the count of a bucket's bars at which the universe holds; where
//! the universe's rules show that an instrument in it at a bar of a bucket
//! is in it at every later bar of the bucket, the kernel reads the
//! universe at the bucket's last bar alone. These tests hold the two
//! against each other: the run and the view's rows as written
//! (`ExecConfig::last_bar` off) and at the last bar, at the end of each
//! bucket and inside an open one; the rules the guard refuses; and the
//! sessions the kernel refuses (guard G6).

#![allow(clippy::result_large_err)]

use abt_tests as common;

use abt_kernel::analysis::{analyse, Analysis};
use abt_kernel::compiler::{compile, normalise, CompileOptions, Stage};
use abt_kernel::ir::Term;
use abt_kernel::kernel::{Dataset, ExecConfig, Replay, Value};
use abt_kernel::verify::tv;
use abt_kernel::{Lit, Program};

const MIN: i64 = 60_000_000_000;

/// The roots of R8L's instruments table.
const ROOTS: [&str; 26] = [
    "ES", "NQ", "KC", "6J", "ZB", "ZF", "ZN", "RTY", "ZT", "CL", "GC", "HE", "HO", "LE", "NG", "PL", "RB", "SI", "ZC", "ZL", "ZM", "ZS", "ZW", "GF", "SB", "ETH",
];

const AS_WRITTEN: &str = "universe(A, T) :- instruments(A, From), session_of(A, T, _), T >= From.";

/// R8L with its universe's rule replaced and its windows shortened to a
/// market of a few days.
fn r8l_with(universe: &str) -> Program {
    let src = common::corpus_source("company", "r8l");
    assert!(src.contains(AS_WRITTEN), "r8l's universe is no longer the rule these tests replace");
    let (mut p, _) = common::golden_inputs_of(&src.replace(AS_WRITTEN, universe), "r8l").unwrap_or_else(|e| panic!("{}: {}", universe, e));
    for (name, v) in [("atr_rows", 3), ("med_rows", 6), ("med_min", 3)] {
        for params in p.params.values_mut() {
            if let Some(x) = params.get_mut(name) {
                x.value = Lit::Int(v);
            }
        }
    }
    p
}

fn market(p: &Program, days: usize) -> Dataset {
    abt_kernel::data::synthetic_for_program(p, &ROOTS, (2022, 1, 3), days, 11)
}

/// Every instrument of the table from the instant `from`, in place of its
/// date: an instant inside a session, which a date is not.
fn starting_at(mut p: Program, from: i64) -> Program {
    let mut rows = 0;
    for rule in p.rules.iter_mut().filter(|r| r.head.name == "instruments") {
        let sp = rule.head.span;
        rule.head.terms[2] = Term::Lit(Lit::Time(from), sp);
        rows += 1;
    }
    assert!(rows > 0, "the program has no instruments table");
    p
}

fn analysed(p: &Program) -> Analysis {
    analyse(p, &normalise(p), None, -40)
}

fn config(p: &Program, last_bar: bool) -> ExecConfig {
    let mut cfg = ExecConfig::from_program(p);
    cfg.last_bar = last_bar;
    cfg
}

/// The market's sessions as (root, open, label), as its `session` facts
/// hold them (the root, the label, the open).
fn sessions(ds: &Dataset) -> Vec<(Value, i64, i64)> {
    ds.facts
        .get("session")
        .expect("the market has sessions")
        .iter()
        .map(|tu| match (&tu[0], &tu[1], &tu[2]) {
            (root, Value::Time(label), Value::Time(open)) => (root.clone(), *open, *label),
            other => panic!("a session row is {:?}", other),
        })
        .collect()
}

/// The sessions of the market's first root as (open, label), in order.
fn sessions_of_first(ds: &Dataset) -> Vec<(i64, i64)> {
    let all = sessions(ds);
    let first = all[0].0.clone();
    let mut v: Vec<(i64, i64)> = all.iter().filter(|(root, _, _)| *root == first).map(|(_, open, label)| (*open, *label)).collect();
    v.sort_by_key(|(_, l)| *l);
    v
}

/// The view's rows at every label, from a kernel holding the whole market.
fn view_at_labels(p: &Program, ds: &Dataset, view: &str, labels: &[i64], last_bar: bool) -> Vec<(i64, Vec<String>)> {
    let mut k = common::loaded_kernel(p, ds, config(p, last_bar));
    labels
        .iter()
        .map(|&l| {
            let mut rows: Vec<String> = k
                .query(view, l, &[])
                .unwrap_or_else(|e| panic!("{} at {}: {}", view, l, e))
                .iter()
                .map(|t| format!("{:?}", t))
                .collect();
            rows.sort();
            (l, rows)
        })
        .collect()
}

/// The view's rows at `label`, asked of a run that stopped at the decision
/// bar `at`: the session so far, where `at` is inside it.
fn view_in_a_run_stopped_at(p: &Program, ds: &Dataset, view: &str, at: i64, label: i64, last_bar: bool) -> (Vec<String>, Vec<String>) {
    let opts = Replay {
        horizon: Some(at),
        read_after_any: true,
        ..Default::default()
    };
    let (r, rows) = common::run_keeping(p, None, ds, config(p, last_bar), &opts, |_, k| {
        let mut rows: Vec<String> = k.query(view, label, &[])?.iter().map(|t| format!("{:?}", t)).collect();
        rows.sort();
        Ok(rows)
    })
    .unwrap_or_else(|e| panic!("{} stopped at {}: {}", p.strategy, at, e));
    assert_eq!(r.bars.last(), Some(&at), "the run stops at the bar asked");
    (tv::digest(&r), rows)
}

fn derivations(k: &abt_kernel::kernel::Kernel, relation: &str) -> usize {
    k.coverage().iter().find(|c| c.name == relation).map(|c| c.calls).unwrap_or(0)
}

/// R8L as the corpus writes it: the analysis names the view, the compiler
/// warns and logs the rewrite, the kernel reads it at the last bar, the
/// run is the run as written, the view's rows are the rows as written at
/// every session's label, and the universe is derived a small part as
/// often.
#[test]
fn r8ls_universe_on_its_sessions_is_read_at_each_sessions_last_bar_and_the_run_is_the_run_as_written() {
    let p = r8l_with(AS_WRITTEN);
    let a = analysed(&p);
    let last: Vec<(&str, &str, bool)> = a.levels.last_bars.iter().map(|l| (l.relation.as_str(), l.calendar.as_str(), l.sessions)).collect();
    assert_eq!(last, vec![("universe@session", "session", true)]);
    let a013: Vec<&str> = a.warnings.iter().filter(|w| w.code == "A013").map(|w| w.message.as_str()).collect();
    assert_eq!(a013.len(), 1, "{:?}", a013);
    assert!(
        a013[0].starts_with("`universe@session` is read at the last bar of each `session` bucket") && a013[0].contains("L-9.3") && a013[0].contains("sessions overlap"),
        "{}",
        a013[0]
    );
    assert!(
        a.text()
            .contains("the universe on coarser calendars (read at each bucket's last bar, L-9.3):\n  universe@session on `session`  <- view::universe@session#1: count(T1) over"),
        "{}",
        a.text()
    );
    let c = compile(&p, &CompileOptions::default());
    let r10: Vec<_> = c.rewritten.log.entries.iter().filter(|e| e.rewrite == "R10").collect();
    assert_eq!(r10.len(), 1, "{:?}", r10);
    assert_eq!(
        (r10[0].before.as_str(), r10[0].after.as_str()),
        (
            "count(T1) over (T1 in bucket(session, T), universe(A, T1)) > 0",
            "universe(A, T1), T1 the last bar of bucket(session, T)"
        )
    );
    assert!(r10[0].law.contains("L-9.3") && r10[0].measure[0] == r10[0].measure[1], "{:?}", r10[0]);
    let plain = compile(
        &p,
        &CompileOptions {
            optimise: false,
            ..Default::default()
        },
    );
    assert!(plain.rewritten.log.entries.is_empty());

    let ds = market(&p, 12);
    let (written, k0) = common::run_kernel(&p, &ds, config(&p, false)).unwrap();
    let (read, k1) = common::run_kernel(&p, &ds, config(&p, true)).unwrap();
    assert!(written.fills.len() > 10, "{} fills", written.fills.len());
    let (d0, d1) = (tv::digest(&written), tv::digest(&read));
    if d0 != d1 {
        let (at, x, y) = tv::first_difference(&d0, &d1).unwrap_or((0, String::new(), String::new()));
        panic!("the run at the last bar differs at line {}:\n  as written: {}\n  last bar:   {}", at, x, y);
    }
    assert_eq!(k1.last_bar_views(), vec!["universe@session".to_string()]);
    // The universe at every minute as written; at the decision bars and the
    // sessions' last bars otherwise.
    let (n0, n1) = (derivations(&k0, "universe"), derivations(&k1, "universe"));
    assert!(n1 > 0 && n1 * 10 < n0, "`universe` derived {} times as written, {} at the last bar", n0, n1);

    let labels: Vec<i64> = sessions_of_first(&ds).iter().map(|(_, l)| *l).collect();
    let rows0 = view_at_labels(&p, &ds, "universe@session", &labels, false);
    let rows1 = view_at_labels(&p, &ds, "universe@session", &labels, true);
    assert!(
        rows0.iter().all(|(_, rows)| rows.len() == ROOTS.len()),
        "every root is in every session's universe: {:?}",
        rows0.first()
    );
    assert_eq!(rows0, rows1);
}

/// A universe that opens inside a session (the table's instant in place of
/// its date): the view at the session's label, asked at its end and at the
/// decision bar inside it with the instant before and after that bar, is
/// the view as written, and so is the run stopped there.
#[test]
fn a_universe_that_opens_inside_a_session_is_the_view_as_written_at_its_end_and_inside_it() {
    let base = r8l_with(AS_WRITTEN);
    let ds = market(&base, 8);
    let sessions = sessions_of_first(&ds);
    let (open, label) = sessions[5];
    // The decision bar of the session: its open and thirty minutes.
    let at = open + 30 * MIN;
    for from in [open + 10 * MIN, open + 45 * MIN] {
        let p = starting_at(r8l_with(AS_WRITTEN), from);
        assert_eq!(analysed(&p).levels.last_bars.len(), 1);
        let labels: Vec<i64> = sessions.iter().map(|(_, l)| *l).collect();
        let rows0 = view_at_labels(&p, &ds, "universe@session", &labels, false);
        let rows1 = view_at_labels(&p, &ds, "universe@session", &labels, true);
        assert_eq!(rows0, rows1, "from {}", from);
        // No session before the instant's holds a universe bar; its own and
        // every later one hold every root.
        let held: Vec<usize> = rows0.iter().map(|(_, rows)| rows.len()).collect();
        assert_eq!(held, [vec![0; 5], vec![ROOTS.len(); sessions.len() - 5]].concat(), "from {}", from);
        let (d0, inside0) = view_in_a_run_stopped_at(&p, &ds, "universe@session", at, label, false);
        let (d1, inside1) = view_in_a_run_stopped_at(&p, &ds, "universe@session", at, label, true);
        assert_eq!(d0, d1, "from {}", from);
        assert_eq!(inside0, inside1, "from {}", from);
        // Thirty minutes in, the session holds a universe bar when the
        // universe opened at its tenth minute and none when at its
        // forty-fifth.
        assert_eq!(inside0.len(), if from < at { ROOTS.len() } else { 0 }, "from {}", from);
    }
}

/// The rules the guard refuses keep the view as written: a universe that
/// stops holding inside a bucket (`T <= From`), one that tests the
/// session's label, one that reads the bars. For the first, with the
/// instant inside a session, the view's rows and the run are those with the
/// switch off: the bucket's early bars are universe bars and its last is
/// not.
#[test]
fn a_universe_that_does_not_hold_on_keeps_its_view_as_written() {
    for universe in [
        "universe(A, T) :- instruments(A, From), session_of(A, T, _), T <= From.",
        "universe(A, T) :- instruments(A, From), session_of(A, T, _), T < From.",
        "universe(A, T) :- instruments(A, From), session_of(A, T, S), S >= From.",
        "universe(A, T) :- instruments(A, From), close(A, T, _), T >= From.",
        "universe(A, T) :- instruments(A, From), session_of(A, T, _), T >= From, close(A, T, _).",
    ] {
        let p = r8l_with(universe);
        let a = analysed(&p);
        assert!(a.levels.last_bars.is_empty(), "{}: {:?}", universe, a.levels.last_bars);
        assert!(a.warnings.iter().all(|w| w.code != "A013"), "{}", universe);
        assert!(compile(&p, &CompileOptions::default()).rewritten.log.entries.iter().all(|e| e.rewrite != "R10"), "{}", universe);
    }
    let base = r8l_with(AS_WRITTEN);
    let ds = market(&base, 8);
    let sessions = sessions_of_first(&ds);
    let (open, label) = sessions[5];
    let p = starting_at(r8l_with("universe(A, T) :- instruments(A, From), session_of(A, T, _), T <= From."), open + 10 * MIN);
    let k = common::loaded_kernel(&p, &ds, config(&p, true));
    assert!(k.last_bar_views().is_empty(), "{:?}", k.last_bar_views());
    let labels: Vec<i64> = sessions.iter().map(|(_, l)| *l).collect();
    let rows0 = view_at_labels(&p, &ds, "universe@session", &labels, false);
    let rows1 = view_at_labels(&p, &ds, "universe@session", &labels, true);
    assert_eq!(rows0, rows1);
    // The session of the instant holds universe bars (its first ten), and
    // its last bar is none.
    let held: Vec<usize> = rows0.iter().map(|(_, rows)| rows.len()).collect();
    assert_eq!(held, [vec![ROOTS.len(); 6], vec![0; sessions.len() - 6]].concat());
    let at = open + 30 * MIN;
    let (d0, inside0) = view_in_a_run_stopped_at(&p, &ds, "universe@session", at, label, false);
    let (d1, inside1) = view_in_a_run_stopped_at(&p, &ds, "universe@session", at, label, true);
    assert_eq!((d0, &inside0), (d1, &inside1));
    assert_eq!(inside0.len(), ROOTS.len());
}

/// Guard G6: where an instrument's sessions are not apart (one inside
/// another), a bar of a session's bucket need not be a bar of that session,
/// and the kernel keeps the view as written; the view's rows are then the
/// rows with the switch off.
#[test]
fn sessions_that_are_not_apart_keep_the_view_as_written() {
    let p = r8l_with(AS_WRITTEN);
    let apart = market(&p, 6);
    assert_eq!(common::loaded_kernel(&p, &apart, config(&p, true)).last_bar_views(), vec!["universe@session".to_string()]);
    let mut nested = apart.clone();
    let (root, open, label) = sessions(&apart)[2].clone();
    nested.add("session", vec![root, Value::Time(label - 20 * MIN), Value::Time(open + 20 * MIN)]);
    let k = common::loaded_kernel(&p, &nested, config(&p, true));
    assert!(k.last_bar_views().is_empty(), "{:?}", k.last_bar_views());
    let labels: Vec<i64> = sessions_of_first(&nested).iter().map(|(_, l)| *l).collect();
    assert_eq!(
        view_at_labels(&p, &nested, "universe@session", &labels, false),
        view_at_labels(&p, &nested, "universe@session", &labels, true)
    );
}

/// A calendar that is not an instrument's own: a table of equities on
/// minute bars with a half-hour view, the table's instant inside a half
/// hour. The view is read at each half hour's last bar and is the view as
/// written; with `session_of` in the rule it is not (a half hour is no
/// session).
#[test]
fn a_tables_universe_on_a_shared_calendar_is_read_at_each_buckets_last_bar() {
    let program = |universe: &str| {
        let src = common::StrategyParts {
            name: "table".into(),
            needs: "need bars @1m   need listing".into(),
            calendars: Some("m30 = minutes(30)".into()),
            universe: format!("instruments {{ AAA from 2022-01-04; XYZ; BBB from 2022-01-05 }}\n    {}", universe),
            params: "    qty : Quantity<Shares> = 1 shares".into(),
            // A rows window on the half hours is anchored on the universe there.
            rules: "    rel avg30(A: Equity, @T: m30, V: Price<USD>)\n    avg30(A, T, V) :- V = mean(C) over (T1 in rows[3], close@m30(A, T1, C)).\n    observe avg30".into(),
            decides: "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T).".into(),
            ..Default::default()
        }
        .render();
        common::program(&src, "table")
    };
    let p = program("universe(A, T) :- instruments(A, From), T >= From.");
    let a = analysed(&p);
    let last: Vec<(&str, &str, bool)> = a.levels.last_bars.iter().map(|l| (l.relation.as_str(), l.calendar.as_str(), l.sessions)).collect();
    assert_eq!(last, vec![("universe@m30", "m30", false)]);
    let a013: Vec<&str> = a.warnings.iter().filter(|w| w.code == "A013").map(|w| w.message.as_str()).collect();
    assert!(a013.len() == 1 && !a013[0].contains("sessions overlap"), "{:?}", a013);

    let ds = abt_kernel::data::synthetic_for_program(&p, &["AAA", "XYZ", "BBB"], (2022, 1, 3), 6, 11);
    let k = common::loaded_kernel(&p, &ds, config(&p, true));
    assert_eq!(k.last_bar_views(), vec!["universe@m30".to_string()]);
    let labels: Vec<i64> = k.labels_of("m30");
    assert!(labels.len() >= 10, "{} half hours", labels.len());
    // The table's instant inside the fifth half hour, ten minutes after its
    // first bar: the bucket's first bars are before it and its last is not.
    let p = starting_at(p, labels[4] - 20 * MIN);
    let rows0 = view_at_labels(&p, &ds, "universe@m30", &labels, false);
    let rows1 = view_at_labels(&p, &ds, "universe@m30", &labels, true);
    assert_eq!(rows0, rows1);
    let held: Vec<usize> = rows0.iter().map(|(_, rows)| rows.len()).collect();
    assert_eq!(held, [vec![0; 4], vec![3; labels.len() - 4]].concat());
    let (written, _) = common::run_kernel(&p, &ds, config(&p, false)).unwrap();
    let (read, _) = common::run_kernel(&p, &ds, config(&p, true)).unwrap();
    assert!(!written.fills.is_empty());
    assert_eq!(tv::digest(&written), tv::digest(&read));

    // `session_of` on a calendar that is not the instruments' own: refused.
    let stopped = program("universe(A, T) :- instruments(A, From), T <= From.");
    assert!(analysed(&stopped).levels.last_bars.is_empty());
}
