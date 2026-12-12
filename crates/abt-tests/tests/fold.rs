//! The fold over the data layer's stream (K-4.2): a run in process equals
//! the run over a Unix socket to the bit on every corpus strategy and on
//! crafted markets (Proposition P-5.1, G3); a stream truncated at a decision
//! barrier decides as the whole run did up to that bar (Proposition K-4.1,
//! G5, the causality theorem operationally); and the stream carries every
//! tuple of the primitives the program reads, in receipt order, with the
//! barriers of its calendars, and not the relations only its delivered
//! answers read.

#![allow(clippy::result_large_err)]

use abt_tests as common;

use abt_kernel::check::Program;
use abt_kernel::data::{synthetic_daily, synthetic_minute};
use abt_kernel::kernel::bind::{bind, stream_spec, Decoder, StreamEvent};
use abt_kernel::kernel::{Dataset, ExecConfig, Kernel, Replay, RunResult, Value};
use abt_kernel::Kind;
use abt_tests::{run, run_socket};

fn corpus_strategies() -> Vec<(String, Program)> {
    common::dsl_files("strategies")
        .into_iter()
        .map(|f| {
            let name = f.file_stem().unwrap().to_string_lossy().to_string();
            (name.clone(), common::corpus_program(&name))
        })
        .collect()
}

/// The names of the synthetic markets, in the order the acceptance test
/// uses: the daily market renames its second name halfway and delists its
/// last, so the tickers the strategies cite (`AAA`, `BBB`, `SPY`) stay.
const SYMS: [&str; 5] = ["AAA", "XYZ", "BBB", "SPY", "DDD"];

/// The synthetic market of a program's base: minute bars for a sub-daily
/// base, else the daily market with its catalog. Four hundred daily bars,
/// so that every strategy, the twelve-month momentum included, decides.
fn dataset_for(p: &Program, seed: u64) -> Dataset {
    if p.base.is_sub_daily() {
        synthetic_minute(&SYMS, (2024, 1, 2), 30, 320, seed)
    } else {
        synthetic_daily(&SYMS, (2022, 1, 3), 400, seed)
    }
}

/// Everything a run produced, as comparable text and bits.
fn digest(r: &RunResult) -> Vec<String> {
    let mut out = Vec::new();
    out.push(format!("bars {:?}", r.bars));
    for d in &r.decisions {
        out.push(format!("decision {} {} {}", d.t, r.describe_decision(&d.decision), d.rule));
    }
    for f in &r.fills {
        out.push(format!(
            "fill {} {} {:x} {:x} {} {:x} {:x} {:x} {:x} {:x} {} {}",
            f.t,
            r.symbols[f.equity as usize],
            f.quantity.to_bits(),
            f.price.to_bits(),
            f.at_last_price,
            f.commission.to_bits(),
            f.fee.to_bits(),
            f.slippage.to_bits(),
            f.impact.to_bits(),
            f.participation.to_bits(),
            f.partial,
            f.forced
        ));
    }
    for (t, d, why) in &r.dropped {
        out.push(format!("dropped {} {} {}", t, r.describe_decision(d), why));
    }
    for (t, e) in &r.equity_curve {
        out.push(format!("equity {} {:x}", t, e.to_bits()));
    }
    for e in &r.exposure {
        out.push(format!(
            "exposure {} {:x} {:x} {:x} {:x}",
            e.t,
            e.cash.to_bits(),
            e.gross.to_bits(),
            e.net.to_bits(),
            e.leverage.to_bits()
        ));
    }
    for a in &r.actions {
        out.push(format!("action {} {} {:?} {:x}", a.t, r.symbols[a.equity as usize], a.action, a.cash.to_bits()));
    }
    out.push(format!("costs {:?}", r.costs));
    out.push(format!("liquidity {:?}", r.liquidity));
    out.push(format!("funding {:?}", r.funding));
    out.push(format!("warnings {:?}", r.warnings));
    out.push(format!("final_cash {:x}", r.final_cash.to_bits()));
    out.push(format!("final_positions {:?}", r.final_positions));
    out
}

fn assert_same(name: &str, a: &RunResult, b: &RunResult) {
    let (da, db) = (digest(a), digest(b));
    if da != db {
        let first = da.iter().zip(&db).position(|(x, y)| x != y).unwrap_or(da.len().min(db.len()));
        panic!(
            "{}: in process and over a socket differ at line {} of {} / {}:\n  in process: {}\n  socket:     {}",
            name,
            first,
            da.len(),
            db.len(),
            da.get(first).cloned().unwrap_or_default(),
            db.get(first).cloned().unwrap_or_default()
        );
    }
}

/// The run in process against the run over a socket on the corpus
/// strategies whose base matches `sub_daily`, every one of which must decide
/// something.
fn inproc_equals_socket(sub_daily: bool) {
    let mut seen = 0;
    for (name, p) in corpus_strategies() {
        if p.base.is_sub_daily() != sub_daily {
            continue;
        }
        seen += 1;
        let ds = dataset_for(&p, 11);
        let cfg = ExecConfig::from_program(&p);
        let a = run(&p, &ds, cfg.clone()).unwrap_or_else(|e| panic!("{}: {}", name, e));
        let b = run_socket(&p, &ds, cfg).unwrap_or_else(|e| panic!("{} (socket): {}", name, e));
        assert_same(&name, &a, &b);
        assert!(!b.decisions.is_empty(), "{} decided nothing", name);
    }
    assert!(seen > 0);
}

#[test]
fn a_run_in_process_equals_the_run_over_a_socket_on_every_daily_corpus_strategy() {
    inproc_equals_socket(false);
}

/// The strategies on a minute base (`opening_gap`, `resampled_momentum`),
/// whose daily catalog is keyed at the date.
#[test]
fn a_run_in_process_equals_the_run_over_a_socket_on_every_minute_corpus_strategy() {
    inproc_equals_socket(true);
}

#[test]
fn a_run_in_process_equals_the_run_over_a_socket_on_crafted_markets() {
    // Missing prices, a liquidation at the last price, a delisting, a split
    // and a dividend: the crafted cases of the executor tests. The name is
    // in the universe while listed, so that a bar with no price is still a
    // bar at which its position is decided on.
    let round_trip = common::StrategyParts {
        name: "round_trip".into(),
        universe: "universe(A, T) :- listed(A, T).".into(),
        params: "    qty : Quantity<Shares> = 10 shares".into(),
        decides: "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), Q = -Q0.".into(),
        ..Default::default()
    }
    .render();
    let p = common::program(&round_trip, "round_trip");
    let mut ds = Dataset::new();
    let x = ds.add_security("X", "X", common::day("2024-01-08"), None);
    for (d, price) in [("2024-01-08", Some(10.0)), ("2024-01-09", Some(12.0)), ("2024-01-10", None), ("2024-01-11", None), ("2024-01-12", None)] {
        let t = common::day(d);
        if let Some(p) = price {
            for rel in ["open", "high", "low", "close"] {
                ds.add(rel, vec![Value::Equity(x), Value::Time(t), Value::Num(p)]);
            }
        }
        ds.add("volume", vec![Value::Equity(x), Value::Time(t), Value::Num(1000.0)]);
        ds.add("listed", vec![Value::Equity(x), Value::Time(t)]);
    }
    ds.derive_tickers();
    let cfg = ExecConfig {
        initial_cash: 1000.0,
        ..ExecConfig::frictionless()
    };
    let batch = run(&p, &ds, cfg.clone()).unwrap();
    assert_same("round_trip", &batch, &run_socket(&p, &ds, cfg).unwrap());
    assert!(!batch.decisions.is_empty());
    // The catalog market under the execution block, with a margin preset
    // and a tight participation cap too.
    let p = common::corpus_program("total_return_momentum");
    let ds = synthetic_daily(&SYMS, (2022, 1, 3), 400, 5);
    let block = ExecConfig::from_program(&p);
    for cfg in [
        block.clone(),
        ExecConfig::reg_t(),
        ExecConfig {
            participation_cap: 0.001,
            on_leverage: abt_kernel::kernel::OnLeverage::Reject,
            ..block
        },
    ] {
        assert_same("total_return_momentum", &run(&p, &ds, cfg.clone()).unwrap(), &run_socket(&p, &ds, cfg).unwrap());
    }
}

#[test]
fn a_stream_truncated_at_a_decision_barrier_decides_as_the_whole_run() {
    let p = common::corpus_program("momentum_top_n");
    let ds = synthetic_daily(&SYMS, (2022, 1, 3), 200, 7);
    let cfg = ExecConfig::from_program(&p);
    let client = common::client(&p, &ds);
    let full = abt_kernel::kernel::run_on(&p, None, &client, cfg.clone(), &Replay::default()).unwrap();
    let bars = full.bars.clone();
    for &cut in &[bars[60], bars[133], bars[199]] {
        let early = abt_kernel::kernel::run_on(
            &p,
            None,
            &client,
            cfg.clone(),
            &Replay {
                horizon: Some(cut),
                ..Replay::default()
            },
        )
        .unwrap();
        assert_eq!(*early.bars.last().unwrap(), cut, "the stream ends after the barrier of {}", cut);
        assert_eq!(early.bars, bars.iter().copied().filter(|b| *b <= cut).collect::<Vec<_>>());
        for &t in early.bars.iter() {
            let d = |r: &RunResult| -> Vec<String> { r.decisions_at(t).into_iter().map(|d| r.describe_decision(d)).collect() };
            assert_eq!(d(&early), d(&full), "decisions at {} with the stream cut at {}", t, cut);
        }
        // The book before the cut bar is the whole run's.
        let before = |r: &RunResult| -> Vec<(i64, u64)> { r.equity_curve.iter().filter(|(t, _)| *t < cut).map(|(t, e)| (*t, e.to_bits())).collect() };
        assert_eq!(before(&early), before(&full));
    }
}

#[test]
fn the_stream_carries_the_programs_primitives_in_receipt_order_with_its_barriers() {
    let p = common::corpus_program("sma_crossover");
    let ds = synthetic_daily(&SYMS, (2022, 1, 3), 20, 1);
    let cfg = ExecConfig::from_program(&p);
    let client = common::client(&p, &ds);
    let bound = bind(&p, &client).unwrap();
    let mut k = Kernel::bound(&p, &bound, cfg).unwrap();
    assert!(k.decision_bars().is_empty(), "a bound kernel starts with no bars");
    let (spec, cal_of) = stream_spec(&k, &bound, &client, "test").unwrap();
    let mut decoder = Decoder::new(&k, &bound, cal_of);
    let mut sub = client.subscribe(spec, 1, None).unwrap();
    let mut events = Vec::new();
    while let Some(b) = sub.next_batch().unwrap() {
        events.extend(decoder.events(&mut k, &bound, &b).unwrap());
    }
    // Gap-free from 1; tuples in (receipt time, relation) order; a barrier
    // of the decision calendar at every bar.
    let seqs: Vec<u64> = events
        .iter()
        .map(|e| match e {
            StreamEvent::Tuple { seq, .. } | StreamEvent::Barrier { seq, .. } | StreamEvent::Session { seq, .. } => *seq,
        })
        .collect();
    assert_eq!(seqs, (1..=events.len() as u64).collect::<Vec<_>>());
    let keys: Vec<(i64, usize)> = events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::Tuple { r, rel, .. } => Some((*r, *rel)),
            _ => None,
        })
        .collect();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(keys, sorted);
    let barriers = events.iter().filter(|e| matches!(e, StreamEvent::Barrier { cal, .. } if *cal == p.decision_cal)).count();
    assert_eq!(barriers, 20);
    // Every tuple of a primitive the run reads, once (the stream carries no
    // other: the projection of 06-performance 3.3, E-127); the catalog the
    // demand does not ask for (the index membership) is not in the stream,
    // nor are the bound primitives nothing reads (the open, high and low
    // of a book that fills at the close, the listing, the tickers).
    let read: std::collections::BTreeSet<String> = k.read_relations().into_iter().map(|r| k.relation_name(r).to_string()).collect();
    let expected: usize = ds
        .facts
        .iter()
        .filter(|(name, _)| matches!(p.relations.get(name.as_str()).map(|s| &s.kind), Some(Kind::Primitive { .. })) && read.contains(name.as_str()))
        .map(|(_, tuples)| tuples.len())
        .sum();
    assert!(
        ds.facts.contains_key("member") && !p.relations.contains_key("member"),
        "the market has a membership the demand does not read"
    );
    assert_eq!(keys.len(), expected);
    assert!(read.contains("close"), "the price relation is read: {:?}", read);
    assert!(read.contains("listed"), "the universe reads the listing: {:?}", read);
    assert!(
        !read.contains("open") && !read.contains("ticker"),
        "a relation nothing reads is projected away (market orders fill at the close): {:?}",
        read
    );
    assert!((5 * 16..7 * 5 * 16).contains(&expected), "what the book reads, not the seven primitives: {}", expected);
}

/// The events of a program's whole stream over a market as text (a label
/// as the kernel's number for it, given in the order labels are first
/// met): decoded by `Decoder::events`, or a cell at a time. And whether a
/// batch interleaved the tuples of two relations (one relation's tuples
/// on both sides of another's).
fn decoded(p: &Program, ds: &Dataset, by_cell: bool) -> (Vec<String>, bool) {
    let client = common::client(p, ds);
    let bound = bind(p, &client).unwrap();
    let mut k = Kernel::bound(p, &bound, ExecConfig::from_program(p)).unwrap();
    let (spec, cal_of) = stream_spec(&k, &bound, &client, "test").unwrap();
    let mut decoder = Decoder::new(&k, &bound, cal_of);
    let mut sub = client.subscribe(spec, 1, None).unwrap();
    let (mut out, mut interleaved) = (Vec::new(), false);
    while let Some(b) = sub.next_batch().unwrap() {
        let events = if by_cell {
            decoder.events_by_cell(&mut k, &bound, &b)
        } else {
            decoder.events(&mut k, &bound, &b)
        }
        .unwrap();
        let mut runs: Vec<usize> = Vec::new();
        for e in &events {
            if let StreamEvent::Tuple { rel, .. } = e {
                if runs.last() != Some(rel) {
                    runs.push(*rel);
                }
            }
        }
        interleaved |= runs.len() > runs.iter().collect::<std::collections::BTreeSet<_>>().len();
        out.extend(events.iter().map(|e| format!("{:?}", e)));
    }
    (out, interleaved)
}

#[test]
fn a_batch_decodes_to_the_same_events_with_its_relations_resolved_once() {
    // Every corpus strategy's stream over its golden market, and a
    // list-gated program's over the daily market (a membership's labels,
    // a delisting's reason, a dividend's dates): the events `events` gives
    // are those of the decoding that looked every tuple's relation up by
    // name and every cell's type up at the cell, in the same order, with
    // the same labels interned in the same order.
    let gated = common::program(
        &common::StrategyParts {
            name: "gated".into(),
            needs: "need bars @1d   need actions, listing   need lists \"SPX\"".into(),
            universe: "universe(A, T) :- listed(A, T), traded@base(A, T), member(A, T, \"SPX\").".into(),
            params: "    w : Scalar = 0.1".into(),
            rules: "    rel paid(A: Equity, @T)\n    paid(A, T) :- dividend(A, T, Ex, Pay, Amount), Amount > 0 USD/share.\n    rel gone(A: Equity, @T)\n    gone(A, T) :- delisted(A, T, Why).".into(),
            decides: "    decide(T, hold(A, w)) :- universe(A, T), not gone(A, T).".into(),
            ..Default::default()
        }
        .render(),
        "gated",
    );
    let mut streams: Vec<(Program, Dataset)> = common::golden_programs().iter().map(|f| common::golden_inputs(f).unwrap()).collect();
    streams.push((gated, synthetic_daily(&SYMS, (2022, 1, 3), 120, 3)));
    let mut seen = std::collections::BTreeSet::new();
    let (mut tuples, mut interleaved) = (0, false);
    for (p, ds) in &streams {
        let ((events, mixed), (by_cell, _)) = (decoded(p, ds, false), decoded(p, ds, true));
        interleaved |= mixed;
        assert_eq!(events.len(), by_cell.len(), "{}", p.strategy);
        if let Some(i) = (0..events.len()).find(|&i| events[i] != by_cell[i]) {
            panic!("{}: event {} is {} and was {}", p.strategy, i, events[i], by_cell[i]);
        }
        tuples += events.iter().filter(|e| e.starts_with("Tuple")).count();
        // Two relations' tuples beside each other, and the kinds of value
        // the streams carry.
        for kind in ["Equity(", "Label(", "Time(", "Num(", "Count(", "NaN"] {
            if events.iter().any(|e| e.starts_with("Tuple") && e.contains(kind)) {
                seen.insert(kind);
            }
        }
    }
    assert!(tuples > 10_000, "{} tuples", tuples);
    assert!(interleaved, "no batch interleaved two relations' tuples");
    assert!(["Equity(", "Label(", "Time(", "Num("].iter().all(|k| seen.contains(k)), "{:?}", seen);
}

/// The relations the stream of `p` over `ds` carries a tuple of.
fn streamed(p: &Program, ds: &Dataset) -> std::collections::BTreeSet<String> {
    let client = common::client(p, ds);
    let bound = bind(p, &client).unwrap();
    let mut k = Kernel::bound(p, &bound, ExecConfig::from_program(p)).unwrap();
    let (spec, cal_of) = stream_spec(&k, &bound, &client, "test").unwrap();
    let mut decoder = Decoder::new(&k, &bound, cal_of);
    let mut sub = client.subscribe(spec, 1, None).unwrap();
    let mut rels = std::collections::BTreeSet::new();
    while let Some(b) = sub.next_batch().unwrap() {
        for e in decoder.events(&mut k, &bound, &b).unwrap() {
            if let StreamEvent::Tuple { rel, .. } = e {
                rels.insert(k.relation_name(rel).to_string());
            }
        }
    }
    rels
}

#[test]
fn a_listing_no_rule_names_is_not_streamed_and_one_a_rule_names_is() {
    // Three books over one market, alike but for who reads the listing: a
    // universe of the names that traded, which no rule names `listed` in;
    // the same with the listing observed; the universe of listed names.
    let book = |name: &str, universe: &str, rules: &str| {
        let src = common::StrategyParts {
            name: name.into(),
            needs: "need bars @1d   need actions, listing".into(),
            universe: universe.into(),
            params: "    qty : Quantity<Shares> = 10 shares".into(),
            rules: rules.into(),
            decides: "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), Q = -Q0.".into(),
            ..Default::default()
        }
        .render();
        common::program(&src, name)
    };
    let unnamed = book("unnamed", "universe(A, T) :- traded@base(A, T).", "");
    let observed = book("observed", "universe(A, T) :- traded@base(A, T).", "    observe listed");
    let named = book("named", "universe(A, T) :- listed(A, T), traded@base(A, T).", "");
    // The market splits and renames its second name and delists its last:
    // a listing with something to say, bound by all three (`need listing`).
    let ds = synthetic_daily(&SYMS, (2022, 1, 3), 120, 3);
    let listing = ds.facts["listed"].len();
    assert!(listing > 0 && [&unnamed, &observed, &named].iter().all(|p| p.relations.contains_key("listed")));
    let carried = streamed(&unnamed, &ds);
    assert!(carried.contains("close") && !carried.contains("listed"), "no rule names the listing: {:?}", carried);
    assert!(streamed(&observed, &ds).contains("listed"), "an observation reads the listing");
    assert!(streamed(&named, &ds).contains("listed"), "the universe reads the listing");
    // The run without the listing is the run that keeps every relation of
    // the binding, read or not: the listing, the companions, the tickers.
    let cfg = ExecConfig::from_program(&unnamed);
    let client = common::client(&unnamed, &ds);
    let projected = abt_kernel::kernel::run_on(&unnamed, None, &client, cfg.clone(), &Replay::default()).unwrap();
    let whole = abt_kernel::kernel::run_on(
        &unnamed,
        None,
        &client,
        cfg,
        &Replay {
            keep_unread: true,
            ..Replay::default()
        },
    )
    .unwrap();
    assert!(
        projected.fills.len() > 100 && projected.actions.len() > 1,
        "the book trades through the split and the dividends: {:?}",
        projected.actions
    );
    assert_eq!(digest(&projected), digest(&whole));
    let held = |r: &RunResult, name: &str| r.coverage.iter().find(|c| c.name == name).map(|c| c.tuples);
    assert_eq!((held(&projected, "listed"), held(&whole, "listed")), (Some(0), Some(listing)));
    assert_eq!(held(&projected, "close"), held(&whole, "close"));
    assert!(whole.stats.received_rows >= projected.stats.received_rows + listing);
}

/// A run's result and the relations its stream brought a tuple of to the
/// kernel's stores (one dropped at the fold's door, E-158, is not one), the
/// relations of the binding nothing reads kept or not.
fn carried(p: &Program, ds: &Dataset, keep_unread: bool) -> (RunResult, std::collections::BTreeSet<String>) {
    let opts = Replay { keep_unread, ..Replay::default() };
    common::run_keeping(p, None, ds, ExecConfig::from_program(p), &opts, |_, k| {
        let kept: Vec<String> = k.read_relations().into_iter().map(|r| k.relation_name(r).to_string()).collect();
        Ok(k.store_counts().into_iter().map(|(name, _, _)| name).filter(|n| kept.contains(n)).collect())
    })
    .unwrap_or_else(|e| panic!("{}: {}", p.strategy, e))
}

#[test]
fn a_stream_whose_aggregates_are_delivered_carries_their_answers_and_not_their_inputs() {
    // A weekly book that reads the daily bars only through weekly answers
    // the stream delivers (E-157): its weekly first open and the weekly last
    // close it is priced at. With market orders nothing else reads the
    // daily open and close, and the fold drops both (E-158). When an
    // order fills at the open the executor reads the week's first open
    // through `bar_open`: the level the rule's own literal asks, so one
    // answer serves both and the daily open is dropped all the same
    // (08-levels, L-5; ERRATA E-222). Every fill records its participation
    // of the bar's volume, read through `bar_volume`: the week's summed
    // volume comes as its level, and the daily volume is dropped too. Each
    // run is the run that keeps every relation.
    let book_of = |orders: &str, last_high: bool| {
        // With `last_high`, a rule reads the week's last daily high as well,
        // through an answer the stream delivers.
        let (high_rule, high_read) = if last_high {
            (
                "\n    rel week_high(A: Equity, @T, H: Price<USD>)\n    week_high(A, T, H) :- universe(A, T), H = last(X) over (T1 in bucket(weekly, T), high(A, T1, X)).",
                "week_high(A, T, H), H >= P, ",
            )
        } else {
            ("", "")
        };
        let src = common::StrategyParts {
            name: format!("open_{}", orders),
            needs: "need bars @1d   need listing".into(),
            calendars: Some("weekly = weeks(1)".into()),
            clock: "decide on weekly".into(),
            universe: "universe(A, T) :- listed@weekly(A, T).".into(),
            params: "    qty : Quantity<Shares> = 10 shares".into(),
            rules: format!("    rel week_open(A: Equity, @T, O: Price<USD>)\n    week_open(A, T, O) :- universe(A, T), O = first(X) over (T1 in bucket(weekly, T), open(A, T1, X)).{}", high_rule),
            orders: orders.into(),
            decides: format!("    decide(T, trade(A, qty)) :- week_open(A, T, O), close@weekly(A, T, P), {}P > O, flat(A, T).\n    decide(T, trade(A, Q)) :- held(A, T, Q0), week_open(A, T, O), close@weekly(A, T, P), P < O, Q = -Q0.", high_read),
            report: "calendar weekly   periods 52 per year".into(),
            ..Default::default()
        }
        .render();
        common::program(&src, &format!("open_{}", orders))
    };
    let book = |orders: &str| book_of(orders, false);
    let ds = synthetic_daily(&SYMS, (2022, 1, 3), 160, 3);
    for orders in ["market", "moo"] {
        let p = book(orders);
        let (projected, rels) = carried(&p, &ds, false);
        let (whole, all) = carried(&p, &ds, true);
        assert!(rels.iter().filter(|n| n.starts_with("pushed.")).count() == 2, "{}: {:?}", orders, rels);
        assert!(all.contains("open") && all.contains("close") && all.contains("volume"), "{}: {:?}", orders, all);
        assert_eq!(
            (rels.contains("open"), rels.contains("close"), rels.contains("volume")),
            (false, false, false),
            "{}: {:?}",
            orders,
            rels
        );
        // The volume's level is the executor's own; the open's is the
        // rule's literal's, asked once. An order at the open is filled
        // within the bar's range, so it reads the week's high and low too,
        // which no rule asks.
        let levels: Vec<&str> = rels.iter().filter(|n| n.starts_with("level.")).map(|n| n.as_str()).collect();
        let expected: &[&str] = if orders == "moo" {
            &["level.high.max", "level.low.min", "level.volume.sum"]
        } else {
            &["level.volume.sum"]
        };
        assert_eq!(levels, expected, "{}: {:?}", orders, rels);
        assert!(projected.fills.len() > 5, "{}: {} fills", orders, projected.fills.len());
        assert_eq!(digest(&projected), digest(&whole), "{}", orders);
    }
    // A daily high that is no number, in a book whose rule reads the week's
    // last high through a delivered answer. The week's maximum over ordered
    // values has an inexact row (08-levels L-3, G5), so that level is not
    // delivered and an order at the open reads the daily highs through
    // `bar_high`. The delivered answer is then the only rule reader of
    // `high`, which stays in the stream because the executor names it
    // (E-158); a book of market orders, which reads no high, drops it. The
    // low comes as its level all the same.
    let mut odd = ds.clone();
    let highs = odd.facts.get_mut("high").unwrap();
    // A row that is not the last of its week, so that the rule's answer is
    // a number: a Tuesday or a Wednesday of the fixture's weeks.
    let k = (0..highs.len())
        .find(|&i| {
            let day = highs[i][1].as_time().unwrap().div_euclid(86_400_000_000_000);
            i > highs.len() / 2 && matches!((day + 4).rem_euclid(7), 2 | 3)
        })
        .expect("a mid-week bar");
    let value = highs[k].len() - 1;
    highs[k][value] = Value::Num(f64::NAN);
    for orders in ["market", "moo"] {
        let p = book_of(orders, true);
        let (projected, rels) = carried(&p, &odd, false);
        let (whole, _) = carried(&p, &odd, true);
        assert_eq!(rels.iter().filter(|n| n.starts_with("pushed.")).count(), 3, "{}: {:?}", orders, rels);
        assert!(!rels.contains("level.high.max"), "{}: {:?}", orders, rels);
        assert_eq!(rels.contains("high"), orders == "moo", "{}: {:?}", orders, rels);
        assert_eq!((rels.contains("low"), rels.contains("level.low.min")), (false, orders == "moo"), "{}: {:?}", orders, rels);
        assert!(!rels.contains("open"), "{}: {:?}", orders, rels);
        assert!(projected.fills.len() > 5, "{}: {} fills", orders, projected.fills.len());
        assert_eq!(digest(&projected), digest(&whole), "{}", orders);
    }
    // The weekly book: its weekly last close, its weekly count of bars and
    // its weekly mean dollar volume are delivered, the count in the last
    // close's answer (E-159); its daily close stays, the membership test
    // reading the name's last daily close of the week as of the label
    // (E-160); its daily volume comes as the week's level (E-222).
    let (p, ds) = common::golden_inputs(&common::corpus_dir().join("company").join("mw14.dsl")).unwrap();
    let (projected, rels) = carried(&p, &ds, false);
    let (whole, _) = carried(&p, &ds, true);
    assert_eq!(rels.iter().filter(|n| n.starts_with("pushed.")).count(), 2, "{:?}", rels);
    assert!(rels.contains("close") && !rels.contains("volume") && rels.contains("level.volume.sum"), "{:?}", rels);
    assert!(projected.fills.len() > 10, "the book trades: {} fills", projected.fills.len());
    assert_eq!(digest(&projected), digest(&whole));
}
