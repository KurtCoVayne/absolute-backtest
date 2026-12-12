//! 08-levels, L-4: the level demand of a program, as the compiler states it
//! (warning A012, the `levels` of the analysed stage, the rewrites R7 and
//! R9 of the rewritten stage's log), and that the statement is the run's:
//! the relations the analysis says are read only through levels are the
//! relations a run on data that passes the guards counts and does not
//! carry.

#![allow(clippy::result_large_err)]

use abt_tests as common;

use abt_kernel::analysis::levels::Verdict;
use abt_kernel::analysis::{analyse, Analysis};
use abt_kernel::check::Program;
use abt_kernel::compiler::{compile, normalise, CompileOptions, Stage};
use abt_kernel::kernel::{ExecConfig, Replay};

/// A program on minute bars with a half-hour calendar: `parts` over the
/// defaults of a book that buys what it does not hold.
fn half_hour(name: &str, parts: common::StrategyParts) -> Program {
    let src = common::StrategyParts {
        name: name.into(),
        needs: "need bars @1m   need listing".into(),
        ..parts
    }
    .render();
    common::program(&src, name)
}

fn on_m30() -> common::StrategyParts {
    common::StrategyParts {
        calendars: Some("m30 = minutes(30)".into()),
        clock: "decide on m30".into(),
        universe: "universe(A, T) :- close@m30(A, T, _).".into(),
        params: "    qty : Quantity<Shares> = 1 shares".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T).".into(),
        report: "calendar m30   periods 3276 per year".into(),
        ..Default::default()
    }
}

fn analysed(p: &Program) -> Analysis {
    analyse(p, &normalise(p), None, -40)
}

fn a012(a: &Analysis, relation: &str) -> Vec<(bool, String)> {
    a.warnings
        .iter()
        .filter(|w| w.code == "A012" && w.message.starts_with(&format!("`{}` ", relation)))
        .map(|w| (w.note, w.message.clone()))
        .collect()
}

/// The relations a run on a synthetic market counts and does not carry.
fn left(p: &Program) -> Vec<String> {
    let ds = abt_kernel::data::synthetic_for_program(p, &["AAA", "XYZ", "BBB"], (2022, 1, 3), 10, 11);
    let (r, left) = common::run_keeping(p, None, &ds, ExecConfig::from_program(p), &Replay::default(), |_, k| Ok(k.left_relations())).unwrap_or_else(|e| panic!("{}: {}", p.strategy, e));
    assert!(!r.bars.is_empty(), "{}: the run has bars", p.strategy);
    left
}

#[test]
fn a_program_that_decides_on_a_coarser_calendar_is_told_the_levels_it_reads() {
    let p = half_hour("half_hour", on_m30());
    let a = analysed(&p);
    // The close: the bar view's last, and the price the execution marks at.
    let close = a.levels.relation("close").expect("close is a bar asked at the base");
    assert_eq!(close.verdict, Verdict::Levels, "{:?}", close);
    let who: Vec<(&str, &str)> = close
        .readers
        .iter()
        .map(|r| (r.who.as_str(), r.level.as_ref().map(|l| l.function.as_str()).unwrap_or("rows")))
        .collect();
    // The one reader: the bar view's rule. The execution marks the book at
    // the view (`close@m30` is its price relation), a rule's relation.
    assert_eq!(who, vec![("view::close@m30#1", "last")], "{:?}", close);
    assert_eq!(close.readers[0].what, "V = last(X) over (T1 in bucket(minutes(30), T), close(A, T1, X))");
    // The volume: the execution's alone, a level of its own.
    let volume = a.levels.relation("volume").unwrap();
    assert_eq!(
        (volume.verdict, volume.readers.len(), volume.readers[0].level.as_ref().unwrap().store.as_str()),
        (Verdict::Levels, 1, "level.volume.sum"),
        "{:?}",
        volume
    );
    // A market order reads no open, high or low: nothing reads them.
    for name in ["open", "high", "low"] {
        assert_eq!(a.levels.relation(name).map(|r| r.verdict), Some(Verdict::Unread), "{}", name);
    }
    // A012, a warning for each relation read on levels alone, in words.
    let w = a012(&a, "close");
    assert_eq!(w.len(), 1, "{:?}", a.warnings);
    assert!(!w[0].0, "a warning, not a note: {:?}", w);
    for part in ["is asked @1m and read only on `m30`", "last on `m30` (rule view::close@m30#1)", "no @1m row of `close`", "08-levels"] {
        assert!(w[0].1.contains(part), "{:?} lacks {:?}", w[0].1, part);
    }
    let w = a012(&a, "volume");
    assert!(w.len() == 1 && !w[0].0 && w[0].1.contains("sum on `m30` (execution)"), "{:?}", w);
    assert!(a012(&a, "open").is_empty() && a012(&a, "high").is_empty());
    // The analysed stage prints the demand.
    let text = a.text();
    assert!(
        text.contains("levels (bars asked @1m, decided on `m30`):") && text.contains("  close  [levels]") && text.contains("    sum on m30  <- execution"),
        "{}",
        text
    );
    // And the run does what the analysis says.
    assert_eq!(left(&p), a.levels.on_levels(), "the run's and the analysis's");
    assert_eq!(a.levels.on_levels(), vec!["close", "volume"]);
}

#[test]
fn an_order_filled_in_the_bar_reads_the_levels_of_its_range() {
    let p = half_hour(
        "half_hour_moo",
        common::StrategyParts {
            orders: "moo".into(),
            rules: "    rel bar_open(A: Equity, @T, O: Price<USD>)\n    bar_open(A, T, O) :- universe(A, T), O = first(X) over (T1 in bucket(m30, T), open(A, T1, X)).".into(),
            decides: "    decide(T, trade(A, qty)) :- bar_open(A, T, O), O > 0 USD/share, flat(A, T).".into(),
            ..on_m30()
        },
    );
    let a = analysed(&p);
    for (name, function) in [("high", "max"), ("low", "min")] {
        let r = a.levels.relation(name).unwrap();
        assert_eq!(r.verdict, Verdict::Levels, "{:?}", r);
        let l = r.readers[0].level.as_ref().unwrap();
        assert_eq!(
            (l.function.as_str(), l.calendar.as_str(), l.store.as_str()),
            (function, "m30", format!("level.{}.{}", name, function).as_str())
        );
        assert!(a012(&a, name).iter().any(|(note, _)| !note));
    }
    // The open: the rule's literal and the fill at the open read one level,
    // asked once and held in the literal's store.
    let open = a.levels.relation("open").unwrap();
    let read: Vec<(&str, &str, &str)> = open
        .readers
        .iter()
        .map(|r| (r.who.as_str(), r.level.as_ref().unwrap().function.as_str(), r.level.as_ref().unwrap().store.as_str()))
        .collect();
    assert_eq!(
        read,
        vec![
            ("half_hour_moo::bar_open#1", "first", "pushed.half_hour_moo::bar_open#1.1"),
            ("execution", "first", "pushed.half_hour_moo::bar_open#1.1")
        ]
    );
    assert!(a012(&a, "open")[0].1.contains("first on `m30` (execution, rule half_hour_moo::bar_open#1)"), "{:?}", a012(&a, "open"));
    assert_eq!(left(&p), a.levels.on_levels());
    assert_eq!(a.levels.on_levels(), vec!["close", "high", "low", "open", "volume"]);
}

#[test]
fn a_view_a_decision_bar_can_fall_inside_keeps_the_rows_and_the_note_names_it() {
    // A twenty-minute close read as of the half-hour: a half-hour bar can
    // fall inside a twenty-minute bucket (30 is no multiple of 20), which a
    // rule then reads open, from the minutes received so far. Its view's
    // window reads the minutes.
    let p = half_hour(
        "half_hour_rows",
        common::StrategyParts {
            calendars: Some("m30 = minutes(30)\n    m20 = minutes(20)".into()),
            decides: "    decide(T, trade(A, qty)) :- universe(A, T), close@m20(A, T0, P) asof T, P > 0 USD/share, flat(A, T).".into(),
            ..on_m30()
        },
    );
    let a = analysed(&p);
    let close = a.levels.relation("close").unwrap();
    assert_eq!(close.verdict, Verdict::Rows, "{:?}", close);
    let w = a012(&a, "close");
    assert_eq!(w.len(), 1, "{:?}", w);
    assert!(w[0].0, "a note: {:?}", w);
    for part in [
        "is asked @1m, the program decides on `m30`",
        "@1m rows stay in the stream",
        "rule view::close@m20#1 literal 1",
        "a calendar whose buckets a decision bar can fall inside",
    ] {
        assert!(w[0].1.contains(part), "{:?} lacks {:?}", w[0].1, part);
    }
    // The volume is on levels all the same.
    assert_eq!(a.levels.on_levels(), vec!["volume"]);
    assert_eq!(left(&p), vec!["volume"]);
}

#[test]
fn a_program_that_decides_on_its_base_has_no_level_to_read() {
    let p = half_hour(
        "minute",
        common::StrategyParts {
            params: "    qty : Quantity<Shares> = 1 shares".into(),
            decides: "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T).".into(),
            ..Default::default()
        },
    );
    let a = analysed(&p);
    assert!(a.levels.relations.is_empty());
    assert!(a.warnings.iter().all(|w| w.code != "A012"), "{:?}", a.warnings);
    assert!(left(&p).is_empty());
    assert!(!a.text().contains("levels (bars asked"));
}

#[test]
fn the_rewritten_stage_logs_each_level_read_and_each_relation_left_out_of_the_stream() {
    let p = half_hour("half_hour", on_m30());
    let c = compile(&p, &CompileOptions::default());
    let of = |rewrite: &str| c.rewritten.log.entries.iter().filter(|e| e.rewrite == rewrite).collect::<Vec<_>>();
    let r7 = of("R7");
    assert_eq!(r7.len(), 2, "{:?}", r7);
    let view = r7.iter().find(|e| e.rule == "view::close@m30#1").expect("the bar view's literal");
    assert_eq!(
        (view.before.as_str(), view.after.as_str()),
        (
            "V = last(X) over (T1 in bucket(minutes(30), T), close(A, T1, X))",
            "pushed.view::close@m30#1.0  [level (close, m30, last)]"
        )
    );
    assert!(view.law.contains("L-6.1"));
    let exec: Vec<(&str, &str)> = r7.iter().filter(|e| e.rule == "execution").map(|e| (e.before.as_str(), e.after.as_str())).collect();
    assert_eq!(
        exec,
        vec![(
            "the volume a fill takes part of (`bar_volume`): sum(volume) over bucket(m30)",
            "level.volume.sum  [level (volume, m30, sum)]"
        )]
    );
    // The measure: the readers of base rows, one fewer a recognition.
    assert_eq!(r7.iter().map(|e| e.measure).collect::<Vec<_>>(), vec![[2, 1], [1, 0]]);
    let r9 = of("R9");
    assert_eq!(r9.iter().map(|e| e.rule.as_str()).collect::<Vec<_>>(), vec!["close", "volume"]);
    assert!(
        r9[0].before == "stream carries `close` @1m" && r9[0].after.starts_with("stream counts `close` and carries pushed.view::close@m30#1.") && r9[0].after.ends_with("on `m30`"),
        "{:?}",
        r9[0]
    );
    assert!(r9[1].after.contains("level.volume.sum") && r9[1].law.contains("L-7.1"));
    // `abt ir` prints the log.
    let text = abt_kernel::rewrite::RewrittenStage { rewritten: &c.rewritten, prog: &p }.text();
    assert!(text.contains("R7 execution:") && text.contains("R9 volume: stream carries `volume` @1m"), "{}", text);
    // A program on its base logs none; nor does the unoptimised path.
    let base = half_hour(
        "minute",
        common::StrategyParts {
            params: "    qty : Quantity<Shares> = 1 shares".into(),
            decides: "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T).".into(),
            ..Default::default()
        },
    );
    assert!(compile(&base, &CompileOptions::default()).rewritten.log.entries.iter().all(|e| e.rewrite != "R7" && e.rewrite != "R9"));
    let plain = compile(
        &p,
        &CompileOptions {
            optimise: false,
            ..Default::default()
        },
    );
    assert!(plain.rewritten.log.entries.is_empty());
}

/// On every corpus program and both books: the relations the analysis
/// says are read through levels alone are those the run leaves out of its
/// stream, where the market passes the guards (the goldens' do).
#[test]
fn the_analysis_names_the_relations_every_corpus_run_leaves_out_of_its_stream() {
    let mut on_levels = Vec::new();
    for f in common::golden_programs() {
        let (p, ds) = common::golden_inputs(&f).unwrap_or_else(|e| panic!("{}: {}", f.display(), e));
        let a = analysed(&p);
        let said: Vec<String> = a.levels.on_levels().into_iter().map(String::from).collect();
        let ran = common::run_keeping(&p, None, &ds, ExecConfig::from_program(&p), &Replay::default(), |_, k| Ok(k.left_relations()));
        let Ok((_, did)) = ran else { continue };
        assert_eq!(said, did, "{}: the analysis says {:?}, the run leaves out {:?}\n{}", p.strategy, said, did, a.levels.text());
        // A012 is said of every such relation, and of no other as a warning.
        let warned: Vec<&str> = a.warnings.iter().filter(|w| w.code == "A012" && !w.note).map(|w| w.message.split('`').nth(1).unwrap_or("")).collect();
        assert_eq!(warned, said.iter().map(String::as_str).collect::<Vec<_>>(), "{}", p.strategy);
        if !said.is_empty() {
            on_levels.push(format!("{}: {}", p.strategy, said.join(" ")));
        }
    }
    assert_eq!(on_levels, vec!["resampled_momentum: close volume", "mw14: volume"], "the corpus's coarser deciders read levels");
}
