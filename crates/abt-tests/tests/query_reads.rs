//! The query layer asks the data layer for what it reads and no more
//! (08-levels, L-8.2): a window of a relation as the window, a count as a
//! count, a run's holdings only where a metric reads them, the prices of a
//! forward return from the first time one is taken at. Each narrowed read
//! is the whole read's rows that its reader kept, to the bit, on every
//! corpus program's stored market and run.

#![allow(clippy::result_large_err)]

use abt_kernel::kernel::{DataClient, ExecConfig, Replay, RunResult};
use abt_query::data::Data;
use abt_query::feed::{class_rows, class_rows_within, ClassRows};
use abt_query::plan::inputs;
use abt_query::run::Run;
use abt_tests as common;
use abt_tests::golden_inputs;

fn run_writing(path: &std::path::Path) -> (abt_kernel::check::Program, RunResult, Data) {
    let (p, ds) = golden_inputs(path).unwrap();
    let svc = abt::serve_dataset(&ds, &p).unwrap();
    let kernel_client = DataClient::connect(abt_data::service::inproc(&svc)).unwrap();
    let opts = Replay {
        write_outputs: true,
        ..Default::default()
    };
    let r = abt_kernel::kernel::run_on(&p, None, &kernel_client, ExecConfig::from_program(&p), &opts).unwrap();
    let data = Data::connect(abt_data::service::inproc(&svc)).unwrap();
    (p, r, data)
}

/// The stored name of a market relation of the served dataset.
fn stored(data: &Data, rel: &str) -> Option<String> {
    data.relations("", rel)
        .unwrap()
        .into_iter()
        .map(|(r, _)| r)
        .find(|r| !r.starts_with("kernel.") && (r == rel || r.ends_with(&format!(".{}", rel))))
}

/// The rows as their bits, so that a NaN compares as itself.
fn bits(x: &ClassRows) -> String {
    let nums: Vec<(&String, Vec<u64>)> = x.nums.iter().map(|(k, v)| (k, v.iter().map(|f| f.to_bits()).collect())).collect();
    format!("{:?} {:?} {:?} {:?} {:?} {:?}", x.entity, x.t, x.r, nums, x.labels, x.times)
}

fn rows_of(batches: &[arrow::record_batch::RecordBatch]) -> usize {
    batches.iter().map(|b| b.num_rows()).sum()
}

#[test]
fn a_window_of_a_relation_asked_as_the_window_is_the_whole_reads_rows_within_it() {
    let mut windows = 0;
    for path in common::golden_programs() {
        let (p, _, data) = run_writing(&path);
        let name = p.strategy.clone();
        for rel in ["close", "volume"] {
            let Some(rel) = stored(&data, rel) else { continue };
            let rel = rel.as_str();
            let Some(whole) = class_rows(&data, rel).unwrap() else { continue };
            if whole.len() < 8 {
                continue;
            }
            let mut ts = whole.t.clone();
            ts.sort_unstable();
            ts.dedup();
            let (lo, hi) = (ts[ts.len() / 4], ts[3 * ts.len() / 4]);
            // Both ends, each end alone, a window of one instant, one that
            // holds no row, and none.
            for w in [
                (Some(lo), Some(hi)),
                (Some(lo), None),
                (None, Some(hi)),
                (Some(lo), Some(lo)),
                (Some(ts[0] - 2), Some(ts[0] - 1)),
                (None, None),
            ] {
                let kept = class_rows(&data, rel).unwrap().map(|x| x.within(w));
                let asked = class_rows_within(&data, rel, w).unwrap();
                assert_eq!(kept.as_ref().map(bits), asked.as_ref().map(bits), "{}: `{}` within {:?}", name, rel, w);
                windows += 1;
            }
            // The request itself carries the window: the data layer sends
            // the rows inside it and no other.
            let inside = whole.t.iter().filter(|&&t| t >= lo && t <= hi).count();
            assert_eq!(rows_of(&data.scan_span(rel, Some(lo), Some(hi)).unwrap()), inside, "{}: `{}`", name, rel);
            assert!(inside < whole.len(), "{}: the window is a part of `{}`", name, rel);
            // The registry names the time a span bounds, so the window
            // went out with the request and was not only applied here.
            assert!(data.event_time(rel).unwrap().is_some(), "{}: `{}`", name, rel);
        }
    }
    assert!(windows >= 12, "the corpus stores a market to window: {}", windows);
    // A relation the store does not hold stays one it does not hold.
    let (_, _, data) = run_writing(&common::golden_programs()[0]);
    assert!(class_rows_within(&data, "no_such_relation", (Some(0), None)).unwrap().is_none());
}

#[test]
fn a_count_of_a_relation_is_the_number_of_rows_its_scan_sends() {
    for path in common::golden_programs() {
        let (p, r, data) = run_writing(&path);
        let name = p.strategy.clone();
        for rel in [
            stored(&data, "close").unwrap_or_default(),
            format!("kernel.{}.decisions", r.run_id),
            format!("kernel.{}.book", r.run_id),
        ] {
            let scanned = match data.scan(&rel) {
                Ok(b) => rows_of(&b),
                Err(abt_query::data::Error::Missing(_)) => 0,
                Err(e) => panic!("{}: {}", name, e),
            };
            assert_eq!(data.count(&rel).unwrap(), scanned, "{}: {}", name, rel);
        }
        assert_eq!(data.count("no_such_relation").unwrap(), 0, "{}", name);
    }
}

#[test]
fn a_run_read_without_its_holdings_is_the_run_but_for_them() {
    let (mut held, mut decided) = (0usize, 0usize);
    for path in common::golden_programs() {
        let (p, r, data) = run_writing(&path);
        let name = p.strategy.clone();
        let whole = Run::read(&data, &r.run_id).unwrap();
        let trading = Run::read_trading(&data, &r.run_id).unwrap();
        assert!(trading.holdings.is_empty(), "{}", name);
        assert_eq!(format!("{:?}", whole.book), format!("{:?}", trading.book), "{}", name);
        assert_eq!(format!("{:?}", whole.fills), format!("{:?}", trading.fills), "{}", name);
        assert_eq!(format!("{:?}", whole.option_events), format!("{:?}", trading.option_events), "{}", name);
        assert_eq!(format!("{:?}", whole.position_events), format!("{:?}", trading.position_events), "{}", name);
        assert_eq!(format!("{:?}", whole.report), format!("{:?}", trading.report), "{}", name);
        assert_eq!((whole.decisions, whole.dropped), (trading.decisions, trading.dropped), "{}", name);
        // The count the data layer made is the number of decisions the run
        // wrote.
        let scanned = data.scan(&format!("kernel.{}.decisions", r.run_id)).map(|b| rows_of(&b)).unwrap_or(0);
        assert_eq!(whole.decisions, scanned, "{}", name);
        held += whole.holdings.len();
        decided += whole.decisions;
    }
    assert!(held > 0 && decided > 0, "the corpus holds and decides: {} {}", held, decided);
}

#[test]
fn the_forward_returns_from_the_first_time_asked_are_those_of_the_whole_panel() {
    let mut taken = 0usize;
    for path in common::golden_programs() {
        let (p, _, data) = run_writing(&path);
        let name = p.strategy.clone();
        let Some(close) = stored(&data, "close") else { continue };
        let binding = vec![(close.clone(), String::new())];
        let Some(whole) = class_rows(&data, &close).unwrap() else { continue };
        if whole.len() < 16 {
            continue;
        }
        let panel = inputs::feed(&data, &binding, "close", None, &|_| true).unwrap();
        // The rows a claim's features sit at: every third row of the later
        // half, and a time before any price of an instrument that has one.
        let mut at: Vec<(i64, u64)> = (whole.len() / 2..whole.len()).step_by(3).map(|i| (whole.t[i], whole.entity[i])).collect();
        at.push((at[0].0 + 1, whole.entity[0]));
        let from = inputs::prices_from(&data, &binding, "close", &at).unwrap();
        assert!(
            from.time.as_ref().map_or(0, |t| t.len()) < panel.time.as_ref().map_or(0, |t| t.len()),
            "{}: fewer prices are read",
            name
        );
        for horizon in [1usize, 5, 21] {
            let a: Vec<u64> = inputs::forward_returns(&panel, horizon, &at).into_iter().map(f64::to_bits).collect();
            let b: Vec<u64> = inputs::forward_returns(&from, horizon, &at).into_iter().map(f64::to_bits).collect();
            assert_eq!(a, b, "{}: horizon {}", name, horizon);
            taken += a.len();
        }
    }
    assert!(taken > 0);
}
