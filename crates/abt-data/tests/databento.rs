//! The Databento adapters (D-7.7) on DBN streams written by the codec, on
//! the bucket's Parquet layout, through a mock historical API and a mock
//! live gateway:
//!
//! - futures: the root from each contract's definition, spreads left out, a
//!   bar without a definition refused; an id the vendor gave to two
//!   contracts, each bar of the listing it is of (E-210) and each contract
//!   an instrument of its own (E-211); sessions from the bars' gaps; the
//!   roll by the session before's volume, never back to an earlier expiry;
//!   the roll `volume_return`, which a thin contract does not leave on one
//!   session's volume and which returns to a nearer contract (E-212);
//!   the back-adjusted series, its gaps measured at one minute (E-213),
//!   `continuous` and `future_spec`; a point value by day (E-214);
//! - equities: the symbols of the metadata's mappings joined to the
//!   store's tickers, a symbol no ticker carries refused (A-D24); receipt
//!   at the bar's close plus the processing delay;
//! - the historical API's request (the key as the basic-auth user, the form)
//!   answered with Zstandard-compressed DBN;
//! - the live gateway's challenge, answer, subscription and stream, every
//!   record stamped at acceptance.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use abt_data::adapter::Security;
use abt_data::adapters::databento::{equities, futures, Databento, Locator, Options, Raw, Roll, Undefined, Window};
use abt_data::adapters::databento_live::{cram, Gateway};
use abt_data::adapters::dbn::{self, rtype, Decoded, Header, InstrumentDef, Metadata, Record};
use abt_data::adapters::http::Historical;
use abt_data::adapters::{Adapter, Feed, FetchRequest, Fetched, Keys};
use abt_data::{RowFilter, Store};
use arrow::array::{Array, ArrayRef, AsArray, Float64Array, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt32Array, UInt64Array};
use arrow::datatypes::{Field, Float64Type, Schema, TimestampNanosecondType, UInt64Type};
use parquet::arrow::ArrowWriter;

const MIN: i64 = 60_000_000_000;
const DAY: i64 = 86_400 * 1_000_000_000;

fn t(s: &str) -> i64 {
    abt_wire::scalar::parse_timestamp(s).unwrap()
}

fn meta(schema: Option<u16>, mappings: Vec<dbn::SymbolMapping>) -> Metadata {
    Metadata {
        version: 3,
        dataset: "GLBX.MDP3".into(),
        schema,
        start: t("2024-03-01") as u64,
        end: Some(t("2024-03-31") as u64),
        limit: None,
        stype_in: Some(1),
        stype_out: 0,
        ts_out: false,
        symbol_cstr_len: 71,
        symbols: vec![],
        partial: vec![],
        not_found: vec![],
        mappings,
    }
}

fn rec(record: Record) -> Decoded {
    Decoded { record, ts_out: None }
}

fn fixed(x: f64) -> i64 {
    (x * 1e9).round() as i64
}

fn bar(id: u32, start: i64, close: f64, volume: u64) -> Decoded {
    rec(Record::Ohlcv {
        hd: Header {
            rtype: rtype::OHLCV_1M,
            publisher_id: 1,
            instrument_id: id,
            ts_event: start as u64,
        },
        open: fixed(close - 0.25),
        high: fixed(close + 0.5),
        low: fixed(close - 0.5),
        close: fixed(close),
        volume,
    })
}

fn def(id: u32, symbol: &str, class: u8, expiration: &str) -> Decoded {
    def_of(id, symbol, "ES", class, expiration, 0.25)
}

fn def_of(id: u32, symbol: &str, asset: &str, class: u8, expiration: &str, tick: f64) -> Decoded {
    rec(Record::InstrumentDef(Box::new(InstrumentDef {
        hd: Header {
            rtype: rtype::INSTRUMENT_DEF,
            publisher_id: 1,
            instrument_id: id,
            ts_event: t("2024-03-01") as u64,
        },
        ts_recv: t("2024-03-01") as u64,
        raw_symbol: symbol.into(),
        asset: asset.into(),
        instrument_class: class,
        expiration: t(expiration) as u64,
        // A contract is listed before it expires: the streams of 2010 and
        // 2012 state an activation two years before their expiries (a bar
        // without a symbol is of the listing whose span holds its day,
        // E-210).
        activation: match t(expiration) {
            x if x > t("2023-06-16") => t("2023-06-16"),
            x => x - 730 * DAY,
        } as u64,
        min_price_increment: fixed(tick),
        unit_of_measure_qty: fixed(50.0),
        currency: "USD".into(),
        ..InstrumentDef::default()
    })))
}

/// A bar at cent prices around `close` (the open a cent below, the high
/// two above, the low two below), as a contract with a 0.01 tick trades.
fn cent_bar(id: u32, start: i64, close: f64, volume: u64) -> Decoded {
    rec(Record::Ohlcv {
        hd: Header {
            rtype: rtype::OHLCV_1M,
            publisher_id: 1,
            instrument_id: id,
            ts_event: start as u64,
        },
        open: fixed(close - 0.01),
        high: fixed(close + 0.02),
        low: fixed(close - 0.02),
        close: fixed(close),
        volume,
    })
}

/// Three sessions of a cent-tick root (as CL trades): H4 (id 11) trades
/// most in the first two sessions and M4 (id 12) in the second, so the
/// third session rolls to M4 with a gap of 1.15 that `f64` arithmetic
/// cannot keep on the cent grid.
fn cent_stream() -> Vec<u8> {
    let mut records = vec![def_of(11, "CLH4", "CL", b'F', "2024-03-20T18:30:00", 0.01), def_of(12, "CLM4", "CL", b'F', "2024-05-20T18:30:00", 0.01)];
    for (d, day) in ["2024-03-11", "2024-03-12", "2024-03-13"].iter().enumerate() {
        for m in 0..5 {
            let start = t(day) + 14 * 60 * MIN + 30 * MIN + m * MIN;
            let (vh, vm) = match d {
                0 => (900, 100),
                1 => (300, 800),
                _ => (50, 1000),
            };
            // `fixed` rounds to the cent: the DBN prices are exact ticks.
            records.push(cent_bar(11, start, 70.01 + d as f64 * 0.10 + m as f64 * 0.01, vh));
            records.push(cent_bar(12, start, 71.16 + d as f64 * 0.10 + m as f64 * 0.01, vm));
        }
    }
    dbn::encode(&meta(Some(6), vec![]), &records)
}

/// Three sessions of ES (2024-03-11 to 13, 14:30 to 14:34 UTC): H4 (id 1)
/// trades the most on the first two days and M4 (id 2) on the second, so
/// the third session rolls to M4; a spread (id 3) trades beside them.
fn es_stream() -> Vec<u8> {
    let mut records = vec![
        def(1, "ESH4", b'F', "2024-03-15T13:30:00"),
        def(2, "ESM4", b'F', "2024-06-21T13:30:00"),
        def(3, "ESH4-ESM4", b'S', "2024-03-15"),
    ];
    for (d, day) in ["2024-03-11", "2024-03-12", "2024-03-13"].iter().enumerate() {
        for m in 0..5 {
            let start = t(day) + 14 * 60 * MIN + 30 * MIN + m * MIN;
            let (vh, vm) = match d {
                0 => (900, 100),
                1 => (300, 800),
                _ => (50, 1000),
            };
            records.push(bar(1, start, 5000.0 + d as f64 * 10.0 + m as f64, vh));
            records.push(bar(2, start, 5050.0 + d as f64 * 10.0 + m as f64, vm));
            records.push(bar(3, start, -50.0, 5));
        }
    }
    dbn::encode(&meta(Some(6), vec![]), &records)
}

fn column(b: &RecordBatch, name: &str) -> Vec<f64> {
    let c = arrow::compute::cast(b.column_by_name(name).unwrap(), &arrow::datatypes::DataType::Float64).unwrap();
    c.as_primitive::<Float64Type>().values().to_vec()
}

fn times(b: &RecordBatch, name: &str) -> Vec<i64> {
    b.column_by_name(name).unwrap().as_primitive::<TimestampNanosecondType>().values().to_vec()
}

fn strings(b: &RecordBatch, name: &str) -> Vec<String> {
    let c = arrow::compute::cast(b.column_by_name(name).unwrap(), &arrow::datatypes::DataType::Utf8).unwrap();
    let a = c.as_string::<i32>();
    (0..a.len()).map(|i| a.value(i).to_string()).collect()
}

fn relation<'a>(f: &'a Fetched, name: &str) -> &'a RecordBatch {
    &f.relations.iter().find(|(r, _)| r == name).unwrap_or_else(|| panic!("no {}", name)).1
}

/// A-D53: the back-adjustment is computed in the contract's tick units,
/// so every adjusted price stays on the vendor's grid where `f64`
/// addition would leave it an ulp off.
#[test]
fn back_adjustment_in_tick_units_keeps_cent_prices_on_the_grid() {
    use abt_codec::tick::{exponent, Source};
    // The teeth: the gap and the adjusted first close, in `f64`, are off
    // the cent grid.
    let naive_gap = 71.30f64 - 70.15f64;
    let naive = 70.01f64 + naive_gap;
    assert_ne!(exponent(&[naive_gap, naive], Source::F64), Some(2), "{} {}", naive_gap, naive);
    let mut raw = Raw::default();
    raw.add_dbn(&cent_stream(), "cl").unwrap();
    let (f, report) = futures(&raw, &Options::default()).unwrap();
    let cl = &report.roots["CL"];
    assert_eq!((cl.contracts, cl.sessions), (2, 3));
    assert_eq!(cl.rolls.len(), 1, "{:?}", cl.rolls);
    assert!(cl.rolls[0].starts_with("2024-03-13 CLH4 -> CLM4, gap 1.15"), "{:?}", cl.rolls);
    for name in ["open", "high", "low", "close"] {
        let rel = relation(&f, &format!("future.{}", name));
        let p = column(rel, rel.schema().field(rel.num_columns() - 2).name());
        assert_eq!(p.len(), 15);
        assert_eq!(exponent(&p, Source::F64), Some(2), "{}: {:?}", name, p);
    }
    let p = column(relation(&f, "future.close"), "P");
    // H4's closes shifted by the gap, exactly: (7001 + 115) / 100.
    assert_eq!(p[0], 71.16);
    assert_eq!(p[9], 71.30);
    // M4's own from the third session.
    assert_eq!(p[10], 71.36);
    let cont = relation(&f, "continuous");
    assert_eq!(column(cont, "adjustment")[0], 1.15);
    assert_eq!(column(cont, "adjustment")[14], 0.0);
}

#[test]
fn futures_roll_by_volume_into_a_back_adjusted_series() {
    let mut raw = Raw::default();
    raw.add_dbn(&es_stream(), "es").unwrap();
    let opts = Options {
        processing_delay: 2_000_000_000,
        ..Options::default()
    };
    let (f, report) = futures(&raw, &opts).unwrap();
    assert_eq!(report.dropped["not_an_outright_future"], 15, "the spread's bars");
    let es = &report.roots["ES"];
    assert_eq!((es.contracts, es.sessions), (2, 3));
    // H4 traded most in the first session, M4 in the second: the third
    // session holds M4.
    assert_eq!(es.rolls.len(), 1, "{:?}", es.rolls);
    assert!(es.rolls[0].starts_with("2024-03-13 ESH4 -> ESM4, gap 50"), "{:?}", es.rolls);
    let close = relation(&f, "future.close");
    assert_eq!(close.num_rows(), 15);
    let p = column(close, "P");
    // The first two sessions are H4's closes shifted by the gap (M4's last
    // close of the session before minus H4's: 5064 - 5014 = 50); the third
    // is M4's own.
    assert_eq!(p[0], 5000.0 + 50.0);
    assert_eq!(p[9], 5014.0 + 50.0);
    assert_eq!(p[10], 5070.0);
    assert!(strings(close, "A").iter().all(|k| k == "ES.v.0"));
    // Keyed at the bar's close, received two seconds after it.
    let ts = times(close, "T");
    assert_eq!(ts[0], t("2024-03-11") + 14 * 60 * MIN + 31 * MIN);
    assert_eq!(times(close, "r")[0], ts[0] + 2_000_000_000);
    // `continuous` names each bar's contract and adjustment.
    let cont = relation(&f, "continuous");
    assert_eq!(strings(cont, "contract_id")[0], "1");
    assert_eq!(strings(cont, "contract_id")[14], "2");
    assert_eq!(column(cont, "adjustment")[0], 50.0);
    assert_eq!(column(cont, "adjustment")[14], 0.0);
    // The sessions: labelled at their last bar's close, opening at their
    // first bar's start.
    let sessions = relation(&f, "future.session");
    assert_eq!(sessions.num_rows(), 3);
    assert_eq!(times(sessions, "S")[0], t("2024-03-11") + 14 * 60 * MIN + 35 * MIN);
    assert_eq!(times(sessions, "Open")[0], t("2024-03-11") + 14 * 60 * MIN + 30 * MIN);
    let spec = relation(&f, "future_spec");
    assert_eq!(strings(spec, "id"), vec!["1", "2"]);
    assert_eq!(column(spec, "point_value"), vec![50.0, 50.0]);
    assert_eq!(column(spec, "tick"), vec![0.25, 0.25]);
    assert_eq!(times(spec, "expiry")[0], t("2024-03-15T13:30:00"));
    assert_eq!(f.attributes["prices"], "back_adjusted");
    assert_eq!(f.attributes["calendar"], "1m");
    // By expiry, the series holds H4 throughout (it trades every session).
    let (by_expiry, r2) = futures(
        &raw,
        &Options {
            roll: Roll::Expiry,
            ..Options::default()
        },
    )
    .unwrap();
    assert!(r2.roots["ES"].rolls.is_empty());
    assert!(strings(relation(&by_expiry, "future.close"), "A").iter().all(|k| k == "ES.c.0"));
    // Ingested under the registry's ids: the root and the contracts.
    let mut store = Store::temporary("databento-futures").unwrap();
    let got = f.ingest(&mut store, "databento", "databento", &BTreeMap::new()).unwrap();
    for r in ["future.close", "future.session", "continuous", "future_spec"] {
        assert!(got.versions.contains_key(r), "{} not ingested: {:?}", r, got.versions.keys());
    }
    let ins = abt_data::adapter::instruments(&store).unwrap();
    let root = ins.iter().find(|i| i.key == "ES.v.0").unwrap();
    assert_eq!((root.class.as_str(), root.multiplier), ("future", Some(50.0)));
    assert!(ins.iter().any(|i| i.key == "1") && ins.iter().any(|i| i.key == "2"));
}

/// E-101: a root whose deferred month trades thinly (SOL, monthly crypto
/// contracts): after the roll into J5, a session in which only the expiring
/// H5 printed kept the series from going on: no contract expiring at or after
/// the one held traded, and the loop ended the root there. Such a session
/// keeps the contract held and has no bar; the series continues when J5
/// trades again.
#[test]
fn a_session_without_the_held_contract_does_not_end_the_series() {
    let mut records = vec![def_of(1, "SOLH5", "SOL", b'F', "2025-03-28T15:00:00", 0.5), def_of(2, "SOLJ5", "SOL", b'F', "2025-04-25T15:00:00", 0.5)];
    // H5 trades most the first day, J5 the second (the roll is on the
    // third); on the fourth only H5 prints; on the fifth J5 trades again.
    let days = ["2025-03-20", "2025-03-21", "2025-03-24", "2025-03-25", "2025-03-26"];
    for (d, day) in days.iter().enumerate() {
        for m in 0..5 {
            let start = t(day) + 14 * 60 * MIN + 30 * MIN + m * MIN;
            let (v1, v2) = match d {
                0 => (Some(900), Some(10)),
                1 => (Some(100), Some(800)),
                2 => (Some(50), Some(900)),
                3 => (Some(40), None),
                _ => (None, Some(700)),
            };
            if let Some(v) = v1 {
                records.push(bar(1, start, 130.0 + d as f64 + m as f64 * 0.5, v));
            }
            if let Some(v) = v2 {
                records.push(bar(2, start, 131.0 + d as f64 + m as f64 * 0.5, v));
            }
        }
    }
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "sol").unwrap();
    let (f, report) = futures(&raw, &Options::default()).unwrap();
    let sol = &report.roots["SOL"];
    assert_eq!(sol.sessions, 5, "{:?}", sol);
    assert_eq!(sol.rolls.len(), 1, "{:?}", sol.rolls);
    assert!(sol.rolls[0].starts_with("2025-03-24 SOLH5 -> SOLJ5"), "{:?}", sol.rolls);
    let close = relation(&f, "future.close");
    let ts = times(close, "T");
    // H5's two sessions, J5's roll session, no bar on the fourth, J5's fifth.
    assert_eq!(close.num_rows(), 20, "{:?}", ts);
    assert_eq!(*ts.last().unwrap(), t("2025-03-26") + 14 * 60 * MIN + 35 * MIN);
    assert!(!ts.iter().any(|x| (*x - t("2025-03-25")).div_euclid(DAY) == 0), "no bar of the held contract on the fourth day");
    assert_eq!(strings(relation(&f, "continuous"), "contract_id").last().unwrap(), "2");
    // The five sessions are the root's, the fourth among them.
    assert_eq!(relation(&f, "future.session").num_rows(), 5);
}

/// E-102: `future.tick` is the minimum price increment of the contract the
/// series holds, at each session's day, beside `point_value`: it follows
/// the roll, and a session without a bar of the held contract still states
/// it.
#[test]
fn the_tick_is_the_held_contracts_minimum_increment() {
    let mut records = vec![def_of(1, "SOLH5", "SOL", b'F', "2025-03-28T15:00:00", 0.5), def_of(2, "SOLJ5", "SOL", b'F', "2025-04-25T15:00:00", 1.0)];
    let days = ["2025-03-20", "2025-03-21", "2025-03-24", "2025-03-25"];
    for (d, day) in days.iter().enumerate() {
        for m in 0..3 {
            let start = t(day) + 14 * 60 * MIN + 30 * MIN + m * MIN;
            let (v1, v2) = match d {
                0 => (Some(900), Some(10)),
                1 => (Some(100), Some(800)),
                2 => (Some(50), Some(900)),
                _ => (Some(40), None),
            };
            if let Some(v) = v1 {
                records.push(bar(1, start, 130.0 + d as f64, v));
            }
            if let Some(v) = v2 {
                records.push(bar(2, start, 131.0 + d as f64, v));
            }
        }
    }
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "sol").unwrap();
    let (f, _) = futures(&raw, &Options::default()).unwrap();
    let tick = relation(&f, "future.tick");
    // Four sessions: H5 held on the first two, J5 from the roll on the third,
    // and on the fourth (no bar of J5) still J5's.
    assert_eq!(column(tick, "Size"), vec![0.5, 0.5, 1.0, 1.0]);
    assert_eq!(times(tick, "T"), days.iter().map(|d| t(d)).collect::<Vec<_>>());
    assert!(strings(tick, "A").iter().all(|k| k == "SOL.v.0"));
    assert_eq!(times(tick, "T"), times(relation(&f, "future.point_value"), "T"), "stated where the point value is");
}

/// A definition that states no minimum price increment, as the vendor's do
/// for most of the history of some roots (E-182).
fn def_without_tick(id: u32, symbol: &str, asset: &str, expiration: &str) -> Decoded {
    let mut d = def_of(id, symbol, asset, b'F', expiration, 0.0);
    if let Record::InstrumentDef(def) = &mut d.record {
        def.min_price_increment = dbn::UNDEF_PRICE;
    }
    d
}

const TICKLESS_DAYS: [&str; 4] = ["2024-03-11", "2024-03-12", "2024-03-13", "2024-03-14"];

/// Four sessions of a cent-tick root: H4 (id 11), whose definition states
/// no tick, is held on the first two; M4 (id 12), whose definition states
/// 0.01, from the roll on the third, at `cent_stream`'s gap of 1.15; U4
/// (id 13), without a tick either, prints once and is never held.
fn tickless_stream() -> Vec<u8> {
    cl_stream(None, None)
}

/// `tickless_stream` with what H4's and U4's definitions state as their
/// tick: `None` for no value, or a value (one that is no increment, such
/// as zero, counts as none, E-182).
fn cl_stream(h4: Option<f64>, u4: Option<f64>) -> Vec<u8> {
    let def = |id: u32, symbol: &str, expiration: &str, tick: Option<f64>| match tick {
        Some(tick) => def_of(id, symbol, "CL", b'F', expiration, tick),
        None => def_without_tick(id, symbol, "CL", expiration),
    };
    let mut records = vec![
        def(11, "CLH4", "2024-03-20T18:30:00", h4),
        def_of(12, "CLM4", "CL", b'F', "2024-05-20T18:30:00", 0.01),
        def(13, "CLU4", "2024-08-20T18:30:00", u4),
    ];
    for (d, day) in TICKLESS_DAYS.iter().enumerate() {
        for m in 0..5 {
            let start = t(day) + 14 * 60 * MIN + 30 * MIN + m * MIN;
            let (vh, vm) = [(900, 100), (300, 800), (50, 1000), (0, 1000)][d];
            if vh > 0 {
                records.push(cent_bar(11, start, 70.01 + d as f64 * 0.10 + m as f64 * 0.01, vh));
            }
            records.push(cent_bar(12, start, 71.16 + d as f64 * 0.10 + m as f64 * 0.01, vm));
        }
    }
    records.push(cent_bar(13, t(TICKLESS_DAYS[0]) + 14 * 60 * MIN + 30 * MIN, 72.50, 5));
    dbn::encode(&meta(Some(6), vec![]), &records)
}

/// Two reads that differ in the ticks alone: `future.tick`, and the `tick`
/// of `future_spec`.
fn assert_same_but_the_ticks(a: &Fetched, b: &Fetched) {
    assert_eq!((&a.securities, &a.terms, &a.attributes), (&b.securities, &b.terms, &b.attributes));
    assert_eq!(a.relations.len(), b.relations.len());
    for ((name, x), (other, y)) in a.relations.iter().zip(&b.relations) {
        assert_eq!(name, other);
        match name.as_str() {
            "future.tick" => {}
            "future_spec" => {
                for field in x.schema().fields().iter().filter(|f| f.name() != "tick") {
                    assert_eq!(x.column_by_name(field.name()), y.column_by_name(field.name()), "future_spec.{}", field.name());
                }
            }
            _ => assert_eq!(x, y, "{}", name),
        }
    }
}

/// E-182: `tick_sizes` states a root's minimum price increment where a
/// contract's definition states none, and only there. Without it the days
/// on which the held contract's definition has no tick have no `future.tick`
/// row, as before. With it those days state the root's, the days of a
/// contract whose definition has one state the definition's, and
/// `future_spec` carries the same for each contract, held or not. Nothing
/// else of the read moves, whatever the value: it is not read for the
/// root's grid (A-D53).
#[test]
fn a_stated_tick_fills_the_days_whose_held_contract_states_none_and_replaces_no_definitions() {
    use abt_codec::tick::{exponent, Source};
    let mut raw = Raw::default();
    raw.add_dbn(&tickless_stream(), "cl").unwrap();
    let days: Vec<i64> = TICKLESS_DAYS.iter().map(|d| t(d)).collect();
    let (bare, bare_report) = futures(&raw, &Options::default()).unwrap();
    let tick = relation(&bare, "future.tick");
    assert_eq!(times(tick, "T"), days[2..].to_vec(), "no row while H4 is held");
    assert_eq!(column(tick, "Size"), vec![0.01, 0.01]);
    let spec = relation(&bare, "future_spec");
    assert_eq!(strings(spec, "id"), vec!["11", "12", "13"]);
    let ticks = column(spec, "tick");
    assert!(ticks[0].is_nan() && ticks[1] == 0.01 && ticks[2].is_nan(), "{:?}", ticks);
    let cl = &bare_report.roots["CL"];
    assert_eq!((cl.sessions, cl.ticks_from_definition, cl.ticks_stated), (4, 2, 0));
    let stated = |v: f64| Options {
        tick_sizes: BTreeMap::from([("CL".to_string(), v)]),
        ..Options::default()
    };
    let (f, report) = futures(&raw, &stated(0.05)).unwrap();
    let tick = relation(&f, "future.tick");
    assert_eq!(times(tick, "T"), days);
    // H4's two days take the stated tick; M4's keep its definition's.
    assert_eq!(column(tick, "Size"), vec![0.05, 0.05, 0.01, 0.01]);
    assert!(strings(tick, "A").iter().all(|k| k == "CL.v.0"));
    assert_eq!(times(tick, "T"), times(relation(&f, "future.point_value"), "T"), "stated where the point value is");
    assert_eq!(column(relation(&f, "future_spec"), "tick"), vec![0.05, 0.01, 0.05]);
    let cl = &report.roots["CL"];
    assert_eq!((cl.sessions, cl.ticks_from_definition, cl.ticks_stated), (4, 2, 2));
    assert_same_but_the_ticks(&f, &bare);
    // A value on no decimal grid: the back-adjusted prices stay on theirs.
    assert_eq!(exponent(&[1e-11], Source::F64), None);
    let (odd, _) = futures(&raw, &stated(1e-11)).unwrap();
    assert_same_but_the_ticks(&odd, &bare);
    let p = column(relation(&odd, "future.close"), "P");
    assert_eq!((p.len(), p[0], exponent(&p, Source::F64)), (20, 71.16, Some(2)));
}

/// E-182: for a root whose definitions all state a tick the option changes
/// nothing: the same rows, and the same versions in a store. A root it
/// names that the read does not hold is passed over, as one named in
/// `point_values` is.
#[test]
fn a_stated_tick_changes_nothing_where_every_definition_states_one() {
    let mut raw = Raw::default();
    raw.add_dbn(&es_stream(), "es").unwrap();
    let (bare, bare_report) = futures(&raw, &Options::default()).unwrap();
    let opts = Options {
        tick_sizes: BTreeMap::from([("ES".to_string(), 0.5), ("ZZ".to_string(), 1.0)]),
        ..Options::default()
    };
    let (f, report) = futures(&raw, &opts).unwrap();
    assert_eq!(f.relations, bare.relations);
    assert_eq!((&f.securities, &f.terms, &f.attributes), (&bare.securities, &bare.terms, &bare.attributes));
    assert_eq!(report, bare_report);
    let es = &report.roots["ES"];
    assert_eq!((es.sessions, es.ticks_from_definition, es.ticks_stated), (3, 3, 0));
    assert!(!report.roots.contains_key("ZZ"));
    assert_eq!(column(relation(&f, "future.tick"), "Size"), vec![0.25; 3]);
    assert_eq!(column(relation(&f, "future_spec"), "tick"), vec![0.25; 2]);
    let versions = |f: &Fetched, tag: &str| {
        let mut store = Store::temporary(tag).unwrap();
        f.ingest(&mut store, "databento", "databento", &BTreeMap::new()).unwrap().versions
    };
    assert_eq!(versions(&f, "databento-ticks-stated"), versions(&bare, "databento-ticks-bare"));
}

/// E-182: the setting, as an ingest writes it: `ROOT=V;...`, each value a
/// positive finite number. Anything else is refused at the option.
#[test]
fn a_tick_that_is_not_a_positive_finite_number_is_refused() {
    let setting = |v: &str| Databento::from_settings(&BTreeMap::from([("files".to_string(), "/nowhere".to_string()), ("tick_sizes".to_string(), v.to_string())]));
    let read = setting("MES=0.25; MNQ=0.25;6B=1e-4").unwrap();
    let want = BTreeMap::from([("6B".to_string(), 0.0001), ("MES".to_string(), 0.25), ("MNQ".to_string(), 0.25)]);
    assert_eq!(read.options().tick_sizes, want);
    for bad in ["MES=0", "MES=-0.25", "MES=inf", "MES=NaN", "MES=quarter", "MES=", "MES", "MES=0.25;MNQ=0"] {
        let err = setting(bad).err().unwrap_or_else(|| panic!("`{}` was taken", bad)).to_string();
        assert!(err.contains("`tick_sizes`"), "{}: {}", bad, err);
    }
}

/// E-182: `--tick-sizes 'ROOT=V;...'` through the data layer's program, on the
/// stream above. The ingest says what the option did to the root it names,
/// `--report` counts each root's sessions by where their day's tick came from, the
/// store answers the ticks, and a value that is no tick ends the ingest.
#[test]
fn the_tick_sizes_option_of_an_ingest_is_noted_counted_and_stored() {
    let dir = scratch("ticks-cli");
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    std::fs::write(dir.join("cl.dbn"), tickless_stream()).unwrap();
    let (from, report) = (path("cl.dbn"), path("report.json"));
    let run = |args: &[&str]| -> (Option<i32>, String, String) {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_abt-data")).args(args).output().expect("abt-data runs");
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    };
    let ingest = |store: &str, ticks: &str| run(&["ingest", "--store", store, "--adapter", "databento", "--from", &from, "--tick-sizes", ticks, "--report", &report]);
    let store = path("store");
    let (code, out, err) = ingest(&store, "CL=0.05;ZZ=1");
    assert_eq!(code, Some(0), "{}\n{}", out, err);
    assert!(err.contains("note: CL: 2 sessions take the tick --tick-sizes states (0.05), 2 the definition's"), "{}", err);
    assert!(!err.contains("note: ZZ"), "a root the read does not hold is passed over: {}", err);
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
    let cl = &v["roots"]["CL"];
    assert_eq!(
        (cl["sessions"].as_u64(), cl["ticks_stated"].as_u64(), cl["ticks_from_definition"].as_u64()),
        (Some(4), Some(2), Some(2)),
        "{}",
        v
    );
    let (code, rows, err) = run(&["query", "--store", &store, "future.tick over 2024-03-10..2024-03-15"]);
    assert_eq!(code, Some(0), "{}\n{}", rows, err);
    let with = |value: &str| rows.lines().filter(|l| l.contains(value)).count();
    assert_eq!((rows.lines().count(), with("| 0.05 |"), with("| 0.01 |")), (2 + 4, 2, 2), "{}", rows);
    // Zero is no increment: the ingest ends at the option.
    let (code, _, err) = ingest(&path("refused"), "CL=0");
    assert_eq!(code, Some(2), "{}", err);
    assert!(err.contains("`tick_sizes`") && err.contains("a positive finite number"), "{}", err);
    // The note's two counts, each in its place: a root whose definitions
    // all state a tick takes the stated one on no session.
    std::fs::write(dir.join("es.dbn"), es_stream()).unwrap();
    let (code, out, err) = run(&["ingest", "--store", &path("es"), "--adapter", "databento", "--from", &path("es.dbn"), "--tick-sizes", "ES=0.5"]);
    assert_eq!(code, Some(0), "{}\n{}", out, err);
    assert!(err.contains("note: ES: 0 sessions take the tick --tick-sizes states (0.5), 3 the definition's"), "{}", err);
    // `--ticks` is `query`'s flag: an ingest given it is refused, not run
    // without the ticks it was meant to state.
    let (code, _, err) = run(&["ingest", "--store", &path("misnamed"), "--adapter", "databento", "--from", &from, "--ticks", "CL=0.05"]);
    assert_eq!(code, Some(2), "{}", err);
    assert!(err.contains("--tick-sizes"), "{}", err);
    let _ = std::fs::remove_dir_all(&dir);
}

/// E-182: a day states one tick. Two sessions of a root can close on one
/// UTC day (the day session, then an evening that prints for minutes after
/// the break and not again until a later day), and `future.tick` states
/// each session's tick at that day. When the series rolls between the two,
/// from a contract whose definition states no tick to one whose definition
/// does or the other way, a stated tick beside the definition's would be
/// two rows of one identity that differ, which a store refuses
/// (`rows::dedupe`). The day states the definition's, since one of its
/// sessions has it, and the read is written as it is without the option.
#[test]
fn a_day_of_two_sessions_states_the_definitions_tick_and_never_the_stated_one_beside_it() {
    // (day, the first bar's minute in UTC, H4's volume, M4's). Tuesday has
    // its day session and, after the break (17:45 New York, 21:45 UTC), an
    // evening that prints for five minutes and not again until Thursday:
    // both close on 2024-03-12, H4 held in the first and M4 in the second.
    let sessions: [(&str, i64, u64, u64); 4] = [
        ("2024-03-11", 14 * 60 + 30, 900, 100),
        ("2024-03-12", 14 * 60 + 30, 300, 800),
        ("2024-03-12", 23 * 60, 50, 1000),
        ("2024-03-14", 14 * 60 + 30, 0, 1000),
    ];
    let read = |h4: Option<f64>, m4: Option<f64>| -> Raw {
        let def = |id: u32, symbol: &str, expiration: &str, tick: Option<f64>| match tick {
            Some(tick) => def_of(id, symbol, "CL", b'F', expiration, tick),
            None => def_without_tick(id, symbol, "CL", expiration),
        };
        let mut records = vec![def(11, "CLH4", "2024-03-20T18:30:00", h4), def(12, "CLM4", "2024-05-20T18:30:00", m4)];
        for (s, &(day, minute, vh, vm)) in sessions.iter().enumerate() {
            for m in 0..5 {
                let start = t(day) + (minute + m) * MIN;
                if vh > 0 {
                    records.push(cent_bar(11, start, 70.01 + s as f64 * 0.10 + m as f64 * 0.01, vh));
                }
                records.push(cent_bar(12, start, 71.16 + s as f64 * 0.10 + m as f64 * 0.01, vm));
            }
        }
        let mut raw = Raw::default();
        raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "cl").unwrap();
        raw
    };
    let ingest = |f: &Fetched, tag: &str| -> Result<usize, String> {
        let mut store = Store::temporary(tag).unwrap();
        f.ingest(&mut store, "databento", "databento", &BTreeMap::new()).map(|g| g.versions.len()).map_err(|e| e.to_string())
    };
    let ticks = |f: &Fetched| -> Vec<(i64, f64)> {
        let tick = relation(f, "future.tick");
        times(tick, "T").into_iter().zip(column(tick, "Size")).collect()
    };
    let stated = Options {
        tick_sizes: BTreeMap::from([("CL".to_string(), 0.05)]),
        ..Options::default()
    };
    let days = [t("2024-03-11"), t("2024-03-12"), t("2024-03-14")];
    // H4 without a tick, M4 with one: the roll is inside 2024-03-12.
    let raw = read(None, Some(0.01));
    let (bare, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.roots["CL"].rolls, vec!["2024-03-12 CLH4 -> CLM4, gap 1.15".to_string()]);
    assert_eq!(ticks(&bare), vec![(days[1], 0.01), (days[2], 0.01)]);
    assert!(ingest(&bare, "databento-two-sessions-bare").is_ok());
    let (f, report) = futures(&raw, &stated).unwrap();
    // Monday states the root's; Tuesday one tick, M4's, for both sessions.
    assert_eq!(ticks(&f), vec![(days[0], 0.05), (days[1], 0.01), (days[2], 0.01)]);
    let cl = &report.roots["CL"];
    assert_eq!((cl.sessions, cl.ticks_from_definition, cl.ticks_stated), (4, 3, 1));
    assert_eq!(ingest(&f, "databento-two-sessions-stated"), ingest(&bare, "databento-two-sessions-bare-again"));
    // The other way: H4 with a tick, M4 without. Tuesday still states one
    // tick, H4's, and the stated one begins on Thursday.
    let raw = read(Some(0.01), None);
    let (bare, _) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(ticks(&bare), vec![(days[0], 0.01), (days[1], 0.01)]);
    let (f, report) = futures(&raw, &stated).unwrap();
    assert_eq!(ticks(&f), vec![(days[0], 0.01), (days[1], 0.01), (days[2], 0.05)]);
    let cl = &report.roots["CL"];
    assert_eq!((cl.sessions, cl.ticks_from_definition, cl.ticks_stated), (4, 3, 1));
    assert!(ingest(&f, "databento-two-sessions-stated-after").is_ok());
}

/// E-182: a definition's tick that is no increment (zero, negative) is no
/// tick. Without the option `future_spec` carries what the definition
/// holds, as before, and the days of such a contract have no row; with it
/// they take the stated one, like a definition that states none.
#[test]
fn a_definitions_tick_that_is_no_increment_is_no_tick() {
    let mut raw = Raw::default();
    raw.add_dbn(&cl_stream(Some(0.0), Some(-0.01)), "cl").unwrap();
    let (bare, _) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(column(relation(&bare, "future_spec"), "tick"), vec![0.0, 0.01, -0.01]);
    assert_eq!(column(relation(&bare, "future.tick"), "Size"), vec![0.01, 0.01]);
    let opts = Options {
        tick_sizes: BTreeMap::from([("CL".to_string(), 0.05)]),
        ..Options::default()
    };
    let (f, report) = futures(&raw, &opts).unwrap();
    assert_eq!(column(relation(&f, "future_spec"), "tick"), vec![0.05, 0.01, 0.05]);
    assert_eq!(column(relation(&f, "future.tick"), "Size"), vec![0.05, 0.05, 0.01, 0.01]);
    let cl = &report.roots["CL"];
    assert_eq!((cl.sessions, cl.ticks_from_definition, cl.ticks_stated), (4, 2, 2));
}

/// E-104: a session in which only a far contract prints (a fragment of a
/// session, a holiday's thin trading) must not roll the series to it. The
/// volume roll compared the contracts printing in the session at hand by
/// their volume in the session before, so the far month RBZ0, alone in a
/// fragment, became the series, and the rule that a roll never goes to an
/// earlier expiry kept it there: RB's series held sparse far months. The
/// roll now compares, in the latest session the held contract traded in,
/// the contracts that traded there and have not expired; and a spread's bar
/// without a definition is counted as a spread, not as undefined.
#[test]
fn a_far_contract_alone_in_a_session_does_not_take_the_series() {
    let mut records = vec![
        def_of(1, "RBQ0", "RB", b'F', "2010-07-30T18:30:00", 0.0001),
        def_of(2, "RBU0", "RB", b'F', "2010-08-31T18:30:00", 0.0001),
        def_of(3, "RBZ0", "RB", b'F', "2010-11-30T18:30:00", 0.0001),
    ];
    let price = |id: u32, d: usize| 2.0 + id as f64 * 0.01 + d as f64 * 0.001;
    // Q0 front and heavy; on the second day only Z0 prints (a fragment);
    // U0 overtakes Q0 on the fourth day, so the series rolls on the fifth.
    let days = ["2010-07-06", "2010-07-07", "2010-07-08", "2010-07-09", "2010-07-12"];
    for (d, day) in days.iter().enumerate() {
        let vols: Vec<(u32, u64)> = match d {
            0 => vec![(1, 900), (2, 100), (3, 5)],
            1 => vec![(3, 3)],
            2 => vec![(1, 800), (2, 300)],
            3 => vec![(1, 200), (2, 900), (3, 10)],
            _ => vec![(1, 100), (2, 950)],
        };
        for m in 0..3 {
            let start = t(day) + 14 * 60 * MIN + 30 * MIN + m * MIN;
            for &(id, v) in &vols {
                records.push(bar(id, start, price(id, d), v));
            }
        }
    }
    // A spread's bar whose instrument has no definition (the bucket's
    // definition files hold the outrights only), named by its symbol.
    let start = t("2010-07-06") + 14 * 60 * MIN + 30 * MIN;
    records.push(bar(77, start, 0.01, 50));
    let mappings = vec![dbn::SymbolMapping {
        raw_symbol: "RBQ0-RBU0".into(),
        intervals: vec![dbn::MappingInterval {
            start_date: 20100701,
            end_date: 20100801,
            symbol: "77".into(),
        }],
    }];
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), mappings), &records), "rb").unwrap();
    let (f, report) = futures(&raw, &Options::default()).unwrap();
    let rb = &report.roots["RB"];
    assert_eq!(rb.rolls.len(), 1, "{:?}", rb.rolls);
    assert!(rb.rolls[0].starts_with("2010-07-12 RBQ0 -> RBU0"), "{:?}", rb.rolls);
    let held: Vec<String> = strings(relation(&f, "continuous"), "contract_id");
    assert!(!held.contains(&"3".to_string()), "the far month never held: {:?}", held);
    // Q0's three bars on days one and three and four, U0's on day five; none
    // on the fragment.
    assert_eq!(relation(&f, "future.close").num_rows(), 12);
    assert_eq!(report.dropped.get("no_definition"), None, "{:?}", report.dropped);
    assert_eq!(report.dropped["not_an_outright_future"], 1);
}

/// A day of the roll tests' streams (E-212): its date and, for each contract
/// trading in it, `(id, bars, volume, close)`.
type RollDay = (&'static str, Vec<(u32, i64, u64, f64)>);

/// A root's stream for the roll tests: a session a day from 14:30 UTC, in
/// which each contract of the day prints its one-minute bars from the
/// session's first minute, each bar of `volume` contracts and closing at
/// `close` (its open a quarter below, as `bar` makes it).
fn roll_stream(defs: Vec<Decoded>, days: &[RollDay]) -> Vec<u8> {
    let mut records = defs;
    for (day, contracts) in days {
        for &(id, bars, volume, close) in contracts {
            for m in 0..bars {
                records.push(bar(id, t(day) + (14 * 60 + 30 + m) * MIN, close, volume));
            }
        }
    }
    dbn::encode(&meta(Some(6), vec![]), &records)
}

fn roll_read(defs: Vec<Decoded>, days: &[RollDay]) -> Raw {
    let mut raw = Raw::default();
    raw.add_dbn(&roll_stream(defs, days), "rolls").unwrap();
    raw
}

/// A thin root's near month (id 1) and a month four years out (id 2).
fn near_and_far() -> Vec<Decoded> {
    vec![def_of(1, "6LU4", "6L", b'F', "2024-08-30T14:15:00", 0.25), def_of(2, "6LZ8", "6L", b'F', "2028-11-30T14:15:00", 0.25)]
}

/// A thin root's months for the hand-over tests: N4 (id 1) the one held,
/// then Q4 (id 5), U4 (id 3) with a twin of the same expiry (id 4), and X4
/// (id 6). The ids are not in the order of the expiries.
fn dairy() -> Vec<Decoded> {
    vec![
        def_of(1, "DCN4", "DC", b'F', "2024-07-30T17:10:00", 0.25),
        def_of(5, "DCQ4", "DC", b'F', "2024-09-04T17:10:00", 0.25),
        def_of(3, "DCU4", "DC", b'F', "2024-10-01T17:10:00", 0.25),
        def_of(4, "DCU4W", "DC", b'F', "2024-10-01T17:10:00", 0.25),
        def_of(6, "DCX4", "DC", b'F', "2024-12-03T17:10:00", 0.25),
    ]
}

fn volume_return() -> Options {
    Options {
        roll: Roll::VolumeReturn,
        ..Options::default()
    }
}

/// 6L's near month and the far one, six days: the far month out-trades the
/// near one on the first, when the near one prints 100 bars, and the near
/// month trades more in every session after.
fn out_and_back() -> Vec<RollDay> {
    vec![
        ("2024-07-08", vec![(1, 100, 1, 100.0), (2, 1, 500, 112.0)]),
        ("2024-07-09", vec![(1, 5, 10, 101.0), (2, 1, 5, 114.0)]),
        ("2024-07-10", vec![(1, 5, 10, 102.0)]),
        ("2024-07-11", vec![(1, 5, 10, 103.0), (2, 1, 5, 118.0)]),
        ("2024-07-12", vec![(1, 5, 10, 104.0), (2, 1, 5, 120.0)]),
        ("2024-07-15", vec![(1, 5, 10, 105.0)]),
    ]
}

/// The contract of each bar of the series, with the bar's close.
fn held_closes(f: &Fetched) -> Vec<(String, f64)> {
    strings(relation(f, "continuous"), "contract_id").into_iter().zip(column(relation(f, "future.close"), "P")).collect()
}

/// E-212, the first rule of `volume_return`: a thin contract does not hand
/// over on one session. 6L's near month prints five bars a session, 30
/// contracts; on the second day a month four years out trades 100 in one
/// bar and never again (6LZ5 against 6LU1 on 2011-07-13). By volume the
/// series rolls to it on that one session and stays, since a roll never
/// returns to an earlier expiry: no bar after the second day. Under
/// `volume_return` the near month printed fewer than 100 bars in the session
/// compared, the far one did not out-trade it in each of the sessions before,
/// and the series stays.
#[test]
fn a_far_month_that_out_trades_a_thin_contract_in_one_session_does_not_take_the_series() {
    let near = |close: f64| (1u32, 5i64, 6u64, close);
    let days: Vec<RollDay> = vec![
        ("2024-07-08", vec![near(100.0)]),
        ("2024-07-09", vec![near(101.0), (2, 1, 100, 112.0)]),
        ("2024-07-10", vec![near(102.0)]),
        ("2024-07-11", vec![near(103.0)]),
        ("2024-07-12", vec![near(104.0)]),
    ];
    let raw = roll_read(near_and_far(), &days);
    let (by_volume, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.roots["6L"].rolls, vec!["2024-07-10 6LU4 -> 6LZ8, gap 11".to_string()]);
    assert_eq!(report.roots["6L"].sessions, 5);
    assert_eq!(relation(&by_volume, "future.close").num_rows(), 10, "the near month's two sessions, and no bar of the far one after");
    assert_eq!(by_volume.attributes["roll"], "volume");
    let (f, report) = futures(&raw, &volume_return()).unwrap();
    let root = &report.roots["6L"];
    assert_eq!((root.sessions, root.rolls.len()), (5, 0), "{:?}", root.rolls);
    let expected: Vec<(String, f64)> = [100.0, 101.0, 102.0, 103.0, 104.0].iter().flat_map(|p| vec![("1".to_string(), *p); 5]).collect();
    assert_eq!(held_closes(&f), expected);
    // The key is the vendor's volume roll's for both rules; the version
    // says which made the series.
    assert!(strings(relation(&f, "future.close"), "A").iter().all(|k| k == "6L.v.0"));
    assert_eq!(f.attributes["roll"], "volume_return");
}

/// E-212, the second rule: the way back. The near month prints 100 bars on
/// the first day, so the far month that out-trades it there takes the series
/// on the second, as by volume. From then the near month out-trades the far
/// one every session. By volume the series never returns. Under
/// `volume_return` it returns on the fifth day, the first with three
/// sessions before it in each of which the near month traded more (the
/// second, third and fourth: on the third and fourth days the first day is
/// still among the three). The gaps and the adjusted prices, by hand:
///
/// - the roll out, 07-09: Z8's last close of 07-08 less U4's, 112 - 100 = 12;
/// - the roll back, 07-12: U4's last close of 07-11, the last session Z8
///   traded in, less Z8's, 103 - 118 = -15;
/// - the adjustment of a session is the sum of the later gaps: -3 on the
///   first day (12 - 15), -15 while Z8 is held, 0 from the return.
#[test]
fn a_series_in_a_far_month_returns_to_the_near_one_once_it_out_traded_it_in_three_sessions() {
    let raw = roll_read(near_and_far(), &out_and_back());
    let (f, report) = futures(&raw, &volume_return()).unwrap();
    let root = &report.roots["6L"];
    assert_eq!(root.sessions, 6);
    assert_eq!(root.rolls, vec!["2024-07-09 6LU4 -> 6LZ8, gap 12".to_string(), "2024-07-12 6LZ8 -> 6LU4, gap -15".to_string()]);
    // U4's 100 bars at 100 - 3; Z8's bar of 07-09 at 114 - 15 and of 07-11
    // at 118 - 15 (none on 07-10, when it did not trade); U4's own from
    // 07-12. Across the return the series moves as U4 did, 103 to 104.
    let mut expected = vec![("1".to_string(), 97.0); 100];
    expected.extend([("2".to_string(), 99.0), ("2".to_string(), 103.0)]);
    expected.extend(vec![("1".to_string(), 104.0); 5]);
    expected.extend(vec![("1".to_string(), 105.0); 5]);
    assert_eq!(held_closes(&f), expected);
    let adjustment = column(relation(&f, "continuous"), "adjustment");
    assert_eq!(
        (adjustment[0], adjustment[99], adjustment[100], adjustment[101], adjustment[102], adjustment[111]),
        (-3.0, -3.0, -15.0, -15.0, 0.0, 0.0)
    );
    // The other prices are shifted as the closes: a bar's open is a quarter
    // below its close, its high a half above.
    assert_eq!((column(relation(&f, "future.open"), "O")[0], column(relation(&f, "future.high"), "H")[101]), (96.75, 103.5));
    // The terms follow the contract held, the way back too: six sessions'
    // days, each with its point value and its tick.
    assert_eq!(relation(&f, "future.tick").num_rows(), 6);
    assert_eq!(relation(&f, "future.session").num_rows(), 6);
    // By volume the series stays in the far month: one roll, and of the
    // last four days only Z8's two bars.
    let (by_volume, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.roots["6L"].rolls, vec!["2024-07-09 6LU4 -> 6LZ8, gap 12".to_string()]);
    assert_eq!(relation(&by_volume, "future.close").num_rows(), 103);
    assert_eq!(held_closes(&by_volume).last().unwrap(), &("2".to_string(), 120.0));
}

/// E-212: a contract that printed 100 bars or more in the session compared
/// hands over as by volume. ES's H4 and M4 print 100 bars a session and M4
/// out-trades H4 on the second day: both rules roll on the third, and the
/// two reads differ in the `roll` they state and in nothing else. With 99
/// bars of H4 from the second day, `volume` rolls on the same third day and
/// `volume_return` waits for three sessions out-traded: the fifth.
#[test]
fn a_contract_that_printed_a_hundred_bars_hands_over_on_the_session_volume_rolls_on() {
    let es = || vec![def(1, "ESH4", b'F', "2024-03-15T13:30:00"), def(2, "ESM4", b'F', "2024-06-21T13:30:00")];
    let days = |h4: i64| -> Vec<RollDay> {
        vec![
            ("2024-03-04", vec![(1, 100, 9, 5000.0), (2, 100, 1, 5050.0)]),
            ("2024-03-05", vec![(1, h4, 3, 5010.0), (2, 100, 8, 5060.0)]),
            ("2024-03-06", vec![(1, h4, 1, 5020.0), (2, 100, 10, 5070.0)]),
            ("2024-03-07", vec![(1, h4, 1, 5030.0), (2, 100, 10, 5080.0)]),
            ("2024-03-08", vec![(1, h4, 1, 5040.0), (2, 100, 10, 5090.0)]),
        ]
    };
    let raw = roll_read(es(), &days(100));
    let (by_volume, r1) = futures(&raw, &Options::default()).unwrap();
    let (f, r2) = futures(&raw, &volume_return()).unwrap();
    assert_eq!(r1.roots["ES"].rolls, vec!["2024-03-06 ESH4 -> ESM4, gap 50".to_string()]);
    assert_eq!(r1, r2, "the reports");
    assert_eq!((&f.securities, &f.terms), (&by_volume.securities, &by_volume.terms));
    assert_eq!(f.relations.len(), by_volume.relations.len());
    for ((name, x), (other, y)) in f.relations.iter().zip(&by_volume.relations) {
        assert_eq!((name, x), (other, y), "{}", name);
    }
    let but_the_roll = |f: &Fetched| -> BTreeMap<String, String> { f.attributes.iter().filter(|(k, _)| k.as_str() != "roll").map(|(k, v)| (k.clone(), v.clone())).collect() };
    assert_eq!(but_the_roll(&f), but_the_roll(&by_volume));
    assert_eq!((f.attributes["roll"].as_str(), by_volume.attributes["roll"].as_str()), ("volume_return", "volume"));
    // One bar fewer than a hundred, and the contract is thin.
    let raw = roll_read(es(), &days(99));
    let (_, r1) = futures(&raw, &Options::default()).unwrap();
    let (_, r2) = futures(&raw, &volume_return()).unwrap();
    assert_eq!(r1.roots["ES"].rolls, vec!["2024-03-06 ESH4 -> ESM4, gap 50".to_string()]);
    assert_eq!(r2.roots["ES"].rolls, vec!["2024-03-08 ESH4 -> ESM4, gap 50".to_string()]);
}

/// E-212: a thin contract hands over to one that out-traded it in each of
/// the three sessions before, consecutive ones; two are not enough. DC's Q4
/// trades more than the N4 held on the second and third days, less on the
/// fourth, and more from the fifth on. By volume the series rolls on the
/// third day. Under `volume_return` it holds N4 on the third and fourth
/// days (one session out-traded, then two), on the fifth (N4 traded more
/// the day before), on the sixth and seventh (one and two again), and rolls
/// on the eighth.
#[test]
fn a_thin_contract_hands_over_after_three_consecutive_sessions_out_traded_and_not_after_two() {
    let dates = [
        "2024-06-03",
        "2024-06-04",
        "2024-06-05",
        "2024-06-06",
        "2024-06-07",
        "2024-06-10",
        "2024-06-11",
        "2024-06-12",
        "2024-06-13",
    ];
    let days: Vec<RollDay> = dates
        .iter()
        .enumerate()
        .map(|(d, day)| {
            // Two bars each a session: N4 trades 10 (30 on the fourth day),
            // Q4 20 from the second day.
            let mut contracts = vec![(1u32, 2i64, if d == 3 { 15u64 } else { 5 }, 20.0 + d as f64)];
            if d > 0 {
                contracts.push((5, 2, 10, 21.5 + d as f64));
            }
            (*day, contracts)
        })
        .collect();
    let raw = roll_read(dairy(), &days);
    let (_, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.roots["DC"].rolls, vec!["2024-06-05 DCN4 -> DCQ4, gap 1.5".to_string()]);
    let (f, report) = futures(&raw, &volume_return()).unwrap();
    assert_eq!(report.roots["DC"].rolls, vec!["2024-06-12 DCN4 -> DCQ4, gap 1.5".to_string()]);
    // N4's two bars a session through the seventh day, shifted by the gap;
    // Q4's own on the last two.
    let expected: Vec<(String, f64)> = (0..9)
        .flat_map(|d| vec![if d < 7 { ("1".to_string(), 21.5 + d as f64) } else { ("5".to_string(), 21.5 + d as f64) }; 2])
        .collect();
    assert_eq!(held_closes(&f), expected);
    // Seven days of the stream end where two sessions were out-traded: no
    // roll.
    let (_, report) = futures(&roll_read(dairy(), &days[..7]), &volume_return()).unwrap();
    assert_eq!((report.roots["DC"].sessions, report.roots["DC"].rolls.len()), (7, 0), "{:?}", report.roots["DC"].rolls);
}

/// E-212: of the contracts that out-traded a thin one in each of the three
/// sessions before, the series takes the most traded in the last of them,
/// then the earlier expiry, then the smaller id. N4 is held and trades 10 a
/// session; Q4 (id 5), U4 (id 3), U4's twin of the same expiry (id 4) and X4
/// (id 6) out-trade it on the second, third and fourth days, and the fifth
/// session rolls by the fourth day's volumes.
#[test]
fn of_the_contracts_that_out_traded_a_thin_one_the_most_traded_in_the_last_session_takes_the_series() {
    // The fourth day's volumes of Q4, U4, the twin and X4.
    let rolled_to = |last: [u64; 4]| -> String {
        let others = |v: [u64; 4], d: usize| -> Vec<(u32, i64, u64, f64)> { [5u32, 3, 4, 6].iter().zip(v).map(|(id, v)| (*id, 1, v, 21.0 + *id as f64 + d as f64)).collect() };
        let dates = ["2024-06-03", "2024-06-04", "2024-06-05", "2024-06-06", "2024-06-07"];
        let days: Vec<RollDay> = dates
            .iter()
            .enumerate()
            .map(|(d, day)| {
                let mut contracts = vec![(1u32, 1i64, 10u64, 20.0 + d as f64)];
                match d {
                    1 | 2 => contracts.extend(others([50, 20, 20, 20], d)),
                    3 => contracts.extend(others(last, d)),
                    _ => {}
                }
                (*day, contracts)
            })
            .collect();
        let (_, report) = futures(&roll_read(dairy(), &days), &volume_return()).unwrap();
        let rolls = &report.roots["DC"].rolls;
        assert_eq!(rolls.len(), 1, "{:?}", rolls);
        rolls[0].split(", gap").next().unwrap().to_string()
    };
    // U4 traded the most on the fourth day; Q4 the most over the three.
    assert_eq!(rolled_to([15, 20, 12, 12]), "2024-06-07 DCN4 -> DCU4");
    // Q4, U4 and X4 as much as each other: Q4 expires first. Its id is
    // neither the smallest of the three nor the largest.
    assert_eq!(rolled_to([20, 20, 12, 20]), "2024-06-07 DCN4 -> DCQ4");
    // U4 and its twin as much as each other, one expiry: the smaller id.
    assert_eq!(rolled_to([15, 20, 20, 12]), "2024-06-07 DCN4 -> DCU4");
}

/// E-212: the gap of a roll to a contract that traded neither in the last
/// session the outgoing one traded in nor in the roll's own session is
/// taken at its last close before that session. N4 last trades on the
/// second day (Q4 out-trades it there, once); U4 trades alone on the next
/// three days and takes the series on the sixth, a session in which only Q4
/// prints. The gap is U4's close of the fifth day less N4's of the second,
/// 26 - 21 = 5, and across the roll the series moves as U4 did, 26 to 28.
/// By volume no roll picks such a contract.
#[test]
fn a_roll_to_a_contract_without_a_bar_at_either_end_takes_its_last_close_before() {
    let days: Vec<RollDay> = vec![
        ("2024-06-03", vec![(1, 1, 10, 20.0)]),
        ("2024-06-04", vec![(1, 1, 10, 21.0), (5, 1, 20, 22.5)]),
        ("2024-06-05", vec![(3, 1, 5, 24.0)]),
        ("2024-06-06", vec![(3, 1, 5, 25.0)]),
        ("2024-06-07", vec![(3, 1, 5, 26.0)]),
        ("2024-06-10", vec![(5, 1, 5, 27.5)]),
        ("2024-06-11", vec![(3, 1, 5, 28.0)]),
    ];
    let raw = roll_read(dairy(), &days);
    let (f, report) = futures(&raw, &volume_return()).unwrap();
    let root = &report.roots["DC"];
    assert_eq!(root.sessions, 7);
    assert_eq!(root.rolls, vec!["2024-06-10 DCN4 -> DCU4, gap 5".to_string()]);
    assert_eq!(held_closes(&f), vec![("1".to_string(), 25.0), ("1".to_string(), 26.0), ("3".to_string(), 28.0)]);
    // The same bars by volume: the roll to Q4 on the third day, as before.
    let (_, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.roots["DC"].rolls, vec!["2024-06-05 DCN4 -> DCQ4, gap 1.5".to_string()]);
}

/// E-212: `roll` names the three rules, for a source's setting and for
/// `--roll` of an ingest, which writes the rule into its versions; another
/// name is refused with the three. The ingest is of the stream above, whose
/// series leaves its contract and returns to it: the store holds a contract
/// on two stretches and answers the series as the read made it.
#[test]
fn the_roll_setting_names_the_three_rules_and_an_ingest_states_the_one_it_was_given() {
    let setting = |v: &str| Databento::from_settings(&BTreeMap::from([("files".to_string(), "/nowhere".to_string()), ("roll".to_string(), v.to_string())]));
    for (name, roll) in [("volume", Roll::Volume), ("expiry", Roll::Expiry), ("volume_return", Roll::VolumeReturn)] {
        assert_eq!(setting(name).unwrap().options().roll, roll, "{}", name);
        assert_eq!((roll.name(), Roll::named(name)), (name, Some(roll)));
    }
    assert!(setting("volume-return").is_err());
    // Through the data layer's program.
    let dir = scratch("roll-cli");
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    std::fs::write(dir.join("6l.dbn"), roll_stream(near_and_far(), &out_and_back())).unwrap();
    let run = |args: &[&str]| -> (Option<i32>, String, String) {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_abt-data")).args(args).output().expect("abt-data runs");
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    };
    // An ingest by `roll`: its report's rolls and bars, the roll its
    // versions state, and the closes the store answers, each with its count.
    let staged = |roll: &str, rolls: usize, bars: usize, closes: &[(&str, usize)]| {
        let (store, report) = (path(&format!("store-{}", roll)), path(&format!("report-{}.json", roll)));
        let (code, out, err) = run(&["ingest", "--store", &store, "--adapter", "databento", "--from", &path("6l.dbn"), "--roll", roll, "--report", &report]);
        assert_eq!(code, Some(0), "{}\n{}", out, err);
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&report).unwrap()).unwrap();
        assert_eq!(
            (v["roots"]["6L"]["rolls"].as_array().map(|r| r.len()), v["bars_out"].as_u64()),
            (Some(rolls), Some(bars as u64)),
            "{}: {}",
            roll,
            v
        );
        let (code, out, err) = run(&["stats", "--store", &store, "--relation", "future.close", "--json"]);
        assert_eq!(code, Some(0), "{}\n{}", out, err);
        let v: serde_json::Value = serde_json::from_str(out.lines().next().unwrap()).unwrap();
        assert_eq!(v["version"]["attributes"]["roll"], roll, "{}", v);
        // Either way the series is the root's `ROOT.v.0`.
        let (code, rows, err) = run(&["query", "--store", &store, "future.close over 2024-07-08..2024-07-16 for 6L.v.0"]);
        assert_eq!(code, Some(0), "{}\n{}", rows, err);
        assert_eq!(rows.lines().count(), 2 + bars, "{}: {}", roll, rows);
        for (close, count) in closes {
            assert_eq!(rows.lines().filter(|l| l.contains(close)).count(), *count, "{} {}: {}", roll, close, rows);
        }
    };
    // U4's first day less 3, Z8's two bars less 15 and U4's own after its
    // return; by volume U4's first day plus 12 and Z8's three bars.
    staged("volume_return", 2, 112, &[("| 97.0 |", 100), ("| 99.0 |", 1), ("| 103.0 |", 1), ("| 104.0 |", 5), ("| 105.0 |", 5)]);
    staged("volume", 1, 103, &[("| 112.0 |", 100), ("| 114.0 |", 1), ("| 118.0 |", 1), ("| 120.0 |", 1)]);
    // A dry run reads and reports, and writes no store: a rule measured on
    // the vendor's files.
    let (code, _, err) = run(&[
        "ingest",
        "--store",
        &path("dry"),
        "--adapter",
        "databento",
        "--from",
        &path("6l.dbn"),
        "--roll",
        "volume_return",
        "--report",
        &path("dry.json"),
        "--dry-run",
    ]);
    assert_eq!(code, Some(0), "{}", err);
    assert!(err.contains("dry run: nothing written") && !dir.join("dry").exists(), "{}", err);
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path("dry.json")).unwrap()).unwrap();
    assert_eq!(
        (v["roots"]["6L"]["rolls"].as_array().map(|r| r.len()), v["roots"]["6L"]["rolls_back"].as_u64()),
        (Some(2), Some(1)),
        "{}",
        v
    );
    let (code, _, err) = run(&["ingest", "--store", &path("refused"), "--adapter", "databento", "--from", &path("6l.dbn"), "--roll", "volume-return"]);
    assert_eq!(code, Some(2), "{}", err);
    assert!(err.contains("`roll`") && err.contains("volume, expiry or volume_return"), "{}", err);
    let _ = std::fs::remove_dir_all(&dir);
}

/// E-104: a session ends at a gap that holds the middle of the venue's daily
/// break (17:45 in New York by default, E-108: CME's 17:00 to 18:00, 21:45
/// UTC in June), not at any gap over `session_gap`: RB's thin nights (an hour
/// without a trade at 04:00) split each trade date into fragments. A long
/// gap inside a trade date (an illiquid root's afternoon) stays in it.
#[test]
fn a_thin_nights_gaps_stay_inside_the_trade_date() {
    let mut records = vec![def_of(1, "RBQ0", "RB", b'F', "2010-07-30T18:30:00", 0.0001)];
    // Two trade dates: each opens at 22:00 UTC the evening before, trades at
    // 22:01 and 03:30, pauses 82 minutes, trades at 04:52, then not for seven
    // hours (an illiquid stretch), at 12:00 and 16:00, and closes at 21:14
    // before the break.
    for (d, day) in ["2010-06-13", "2010-06-14"].iter().enumerate() {
        let eve = t(day) + 22 * 60 * MIN;
        for (k, offset) in [0, 1, 5 * 60 + 30, 6 * 60 + 52, 14 * 60, 18 * 60, 23 * 60 + 14].iter().enumerate() {
            records.push(bar(1, eve + offset * MIN, 2.0 + d as f64 * 0.01 + k as f64 * 0.001, 10));
        }
    }
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "rb").unwrap();
    let (f, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.roots["RB"].sessions, 2, "{:?}", report.roots["RB"]);
    let sessions = relation(&f, "future.session");
    assert_eq!(times(sessions, "Open"), vec![t("2010-06-13") + 22 * 60 * MIN, t("2010-06-14") + 22 * 60 * MIN]);
    // With a break whose middle the 82-minute gap holds (00:00 in New York,
    // 04:00 UTC in June), it ends sessions and the evening's gap does not:
    // three sessions, the option being the venue's.
    let (_, r2) = futures(
        &raw,
        &Options {
            session_break: 0,
            ..Options::default()
        },
    )
    .unwrap();
    assert_eq!(r2.roots["RB"].sessions, 3, "{:?}", r2.roots["RB"]);
}

/// E-108: one session per trade date in each era of CME Globex's hours for
/// the equity indexes. Until 2012-11 ES traded 18:00 to 16:15 New York with a
/// halt to 16:30, then to 17:30, its break 17:30 to 18:00 (30 minutes, 31
/// from close to close); then to 17:15, a print in the break's first minute
/// on some days (2013-07-08's last bar closes at 17:16, 45 minutes from the
/// reopening's close); since 2015 to 17:00. A break starting at 17:30 does
/// not hold 17:30, and 31 or 45 minutes are not over 45: the defaults before
/// merged 2010-06 to 2012-11 into weekly sessions.
#[test]
fn the_daily_break_ends_a_session_in_every_era_of_cme_hours() {
    let mut records = vec![
        def(1, "ESU0", b'F', "2010-09-17T13:30:00"),
        def(2, "ESU3", b'F', "2013-09-20T13:30:00"),
        def(3, "ESH6", b'F', "2016-03-18T13:30:00"),
    ];
    // (contract, trade dates, the evening's open and the minutes after it
    // that print, in UTC): New York is four hours behind in June and July,
    // five in March.
    let eras: [(u32, [&str; 3], i64, &[i64]); 3] = [
        // 22:00 open; 20:14 the last bar before the halt (16:15), 20:30 to
        // 21:29 after it, nothing from 21:30 (17:30 New York) to 22:00.
        (1, ["2010-06-06", "2010-06-07", "2010-06-08"], 22 * 60, &[0, 1, 10 * 60, 22 * 60 + 14, 22 * 60 + 30, 23 * 60 + 29]),
        // 22:00 open; the last bar 21:14 (17:14), and on the first day one
        // in the break's first minute, 21:15.
        (2, ["2013-07-07", "2013-07-08", "2013-07-09"], 22 * 60, &[0, 1, 10 * 60, 23 * 60 + 14]),
        // 23:00 open (18:00 EST); the last bar 21:59 (16:59).
        (3, ["2016-02-28", "2016-02-29", "2016-03-01"], 23 * 60, &[0, 1, 10 * 60, 22 * 60 + 59]),
    ];
    for &(id, days, open, minutes) in &eras {
        for (d, day) in days.iter().enumerate() {
            let eve = t(day) + open * MIN;
            for (k, m) in minutes.iter().enumerate() {
                records.push(bar(id, eve + m * MIN, 1000.0 + d as f64 + k as f64 * 0.25, 10));
            }
            if id == 2 && d == 0 {
                records.push(bar(id, eve + (23 * 60 + 15) * MIN, 1000.0, 1));
            }
        }
    }
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "es").unwrap();
    let (f, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.roots["ES"].sessions, 9, "{:?}", report.roots["ES"]);
    let opens: Vec<i64> = eras.iter().flat_map(|&(_, days, open, _)| days.map(|day| t(day) + open * MIN)).collect();
    assert_eq!(times(relation(&f, "future.session"), "Open"), opens);
}

/// E-176: a root given session windows keeps the bars inside its day's
/// window, and its session of a day opens when the window does. The corn
/// window of the book this was written for: 10:30 to 14:15 New York until
/// 2012-04-09, 09:30 to 14:20 from that day. New York is five hours behind
/// UTC on 2012-03-09 and four from 2012-03-11.
#[test]
fn a_root_with_session_windows_keeps_its_windows_bars_and_opens_with_the_window() {
    let mut records = vec![def_of(1, "ZCK2", "ZC", b'F', "2012-05-14T17:00:00", 0.25), def(2, "ESM2", b'F', "2012-06-15T13:30:00")];
    let at = |day: &str, h: i64, m: i64| t(day) + (h * 60 + m) * MIN;
    // (the bar's start in UTC, whether its window holds it)
    let corn = [
        // Winter time: the window is 15:30 to 19:15 UTC.
        (at("2012-03-09", 15, 29), false),
        (at("2012-03-09", 15, 30), true),
        (at("2012-03-09", 19, 14), true),
        // The evening session of the next trade date.
        (at("2012-03-11", 23, 0), false),
        // Summer time: 14:30 to 18:15 UTC. The first bar prints 17 minutes
        // after the open; the last one inside closes with the window.
        (at("2012-03-12", 14, 29), false),
        (at("2012-03-12", 14, 47), true),
        (at("2012-03-12", 15, 0), true),
        (at("2012-03-12", 18, 14), true),
        (at("2012-03-12", 18, 15), false),
        // The last day of the first window: 13:30 UTC is before it.
        (at("2012-04-05", 13, 30), false),
        (at("2012-04-05", 14, 30), true),
        // The second window, 13:30 to 18:20 UTC.
        (at("2012-04-09", 13, 30), true),
        (at("2012-04-09", 18, 19), true),
    ];
    for (k, &(start, _)) in corn.iter().enumerate() {
        records.push(bar(1, start, 650.0 + k as f64 * 0.25, 10));
    }
    // A root with no window: one session across the evening and the day.
    records.push(bar(2, at("2012-03-11", 23, 0), 1370.0, 10));
    records.push(bar(2, at("2012-03-12", 14, 0), 1371.0, 10));
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "zc").unwrap();
    let day = |d: &str| t(d).div_euclid(DAY);
    let windows = vec![
        Window {
            from: i64::MIN,
            open: (10 * 60 + 30) * MIN,
            close: (14 * 60 + 15) * MIN,
        },
        Window {
            from: day("2012-04-09"),
            open: (9 * 60 + 30) * MIN,
            close: (14 * 60 + 20) * MIN,
        },
    ];
    let opts = Options {
        session_windows: BTreeMap::from([("ZC".to_string(), windows.clone())]),
        ..Options::default()
    };
    let (f, report) = futures(&raw, &opts).unwrap();
    assert_eq!(report.dropped["outside_session_window"], corn.iter().filter(|(_, kept)| !kept).count());
    let close = relation(&f, "future.close");
    let keys = strings(close, "A");
    let kept: Vec<i64> = times(close, "T").into_iter().zip(&keys).filter(|(_, k)| k.starts_with("ZC")).map(|(t, _)| t).collect();
    assert_eq!(kept, corn.iter().filter(|(_, kept)| *kept).map(|(start, _)| start + MIN).collect::<Vec<_>>());
    // Four sessions of corn, each open at its window's first instant and
    // closed at its last bar; one of ES, from its bars' gaps.
    let sessions = relation(&f, "future.session");
    let of = |root: &str, col: &str| -> Vec<i64> {
        times(sessions, col)
            .into_iter()
            .zip(strings(sessions, "A"))
            .filter(|(_, k)| k.starts_with(root))
            .map(|(t, _)| t)
            .collect()
    };
    assert_eq!(
        of("ZC", "Open"),
        vec![at("2012-03-09", 15, 30), at("2012-03-12", 14, 30), at("2012-04-05", 14, 30), at("2012-04-09", 13, 30)]
    );
    assert_eq!(
        of("ZC", "S"),
        vec![at("2012-03-09", 19, 15), at("2012-03-12", 18, 15), at("2012-04-05", 14, 31), at("2012-04-09", 18, 20)]
    );
    assert_eq!((of("ES", "Open"), of("ES", "S")), (vec![at("2012-03-11", 23, 0)], vec![at("2012-03-12", 14, 1)]));
    assert_eq!((report.roots["ZC"].sessions, report.roots["ES"].sessions), (4, 1));
    // The setting, as an ingest writes it.
    let setting = |v: &str| Databento::from_settings(&BTreeMap::from([("files".to_string(), "/nowhere".to_string()), ("session_windows".to_string(), v.to_string())]));
    let read = setting("ZC=10:30-14:15,09:30-14:20@2012-04-09;ES=09:30-16:00").unwrap();
    assert_eq!(read.options().session_windows["ZC"], windows);
    assert_eq!(read.options().session_windows["ES"].len(), 1);
    // A window outside 03:00 to 19:00 New York, a later window without its
    // date, a first window with one, dates out of order: each refused.
    for bad in [
        "ES=18:00-17:00",
        "ES=02:30-10:00",
        "ES=09:30-19:01",
        "ES=09:30-16:00,08:30-16:00",
        "ES=09:30-16:00@2012-01-01",
        "ES=09:30-16:00,08:30-16:00@2012-04-09,08:00-16:00@2012-04-09",
    ] {
        assert!(setting(bad).is_err(), "{}", bad);
    }
}

#[test]
fn a_futures_bar_without_its_definition_is_refused_naming_it() {
    let records = vec![
        def(1, "ESH4", b'F', "2024-03-15"),
        bar(1, t("2024-03-11T14:30:00"), 5000.0, 10),
        bar(9, t("2024-03-11T14:30:00"), 1.0, 1),
    ];
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "x").unwrap();
    let err = futures(&raw, &Options::default()).err().unwrap().to_string();
    assert!(err.contains("instrument 9") && err.contains("no definition"), "{}", err);
}

/// AAA and BBB as Norgate's assets 1 and 2 in the store, with tickers from
/// 2020.
fn store_with_tickers(tag: &str) -> Store {
    let mut store = Store::temporary(tag).unwrap();
    let sec = |k: &str, s: &str| Security {
        key: k.into(),
        ticker: s.into(),
        from: t("2020-01-01"),
        to: None,
    };
    let schema = Arc::new(Schema::new(vec![
        Field::new("A", arrow::datatypes::DataType::Utf8, false),
        Field::new("T", arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, None), false),
        Field::new("P", arrow::datatypes::DataType::Float64, true),
    ]));
    let rows = RecordBatch::try_new(
        schema,
        vec![
            Arc::new(StringArray::from(vec!["1", "2"])) as ArrayRef,
            Arc::new(TimestampNanosecondArray::from(vec![t("2024-01-02"), t("2024-01-02")])),
            Arc::new(Float64Array::from(vec![10.0, 20.0])),
        ],
    )
    .unwrap();
    abt_data::adapter::ingest_keyed(
        &mut store,
        "norgate",
        &[sec("1", "AAA"), sec("2", "BBB")],
        &[],
        &[("equity.close".into(), rows)],
        "norgate",
        &BTreeMap::new(),
    )
    .unwrap();
    store
}

fn equity_stream(symbols: &[(&str, u32)]) -> Vec<u8> {
    let mappings = symbols
        .iter()
        .map(|(s, id)| dbn::SymbolMapping {
            raw_symbol: s.to_string(),
            intervals: vec![dbn::MappingInterval {
                start_date: 20240102,
                end_date: 20240103,
                symbol: id.to_string(),
            }],
        })
        .collect();
    let mut records = Vec::new();
    for m in 0..3 {
        for (_, id) in symbols {
            records.push(bar(*id, t("2024-01-02T14:30:00") + m * MIN, 100.0 + *id as f64 + m as f64, 1000));
        }
    }
    let mut md = meta(Some(6), mappings);
    md.dataset = "XNAS.ITCH".into();
    dbn::encode(&md, &records)
}

#[test]
fn equities_are_joined_to_the_stores_tickers() {
    let mut raw = Raw::default();
    raw.add_dbn(&equity_stream(&[("AAA", 100), ("BBB", 200)]), "eq").unwrap();
    let opts = Options {
        class: "equity".into(),
        processing_delay: 5_000_000_000,
        ..Options::default()
    };
    let (f, report) = equities(&raw, &opts).unwrap();
    assert_eq!((report.bars_out, report.symbols), (6, 2));
    let close = relation(&f, "equity.close");
    assert_eq!(strings(close, "A")[0], "AAA");
    assert_eq!(times(close, "T")[0], t("2024-01-02T14:31:00"));
    assert_eq!(times(close, "r")[0], t("2024-01-02T14:31:05"));
    assert_eq!(f.attributes["dataset"], "XNAS.ITCH");
    let mut store = store_with_tickers("databento-eq");
    let got = f.ingest(&mut store, "databento", "databento", &BTreeMap::new()).unwrap();
    // The rows carry the Norgate assets' ids.
    let v = &got.versions["equity.close"];
    let rows = store.read_all(v).unwrap();
    let ids: Vec<u64> = rows.column(0).as_primitive::<arrow::datatypes::UInt64Type>().values().to_vec();
    let ins = abt_data::adapter::instruments(&store).unwrap();
    let id_of = |k: &str| ins.iter().find(|i| i.key == k).unwrap().id;
    assert!(ids.iter().all(|i| *i == id_of("1") || *i == id_of("2")), "{:?}", ids);
    // A symbol no ticker carries refuses the read, naming the row.
    let mut raw = Raw::default();
    raw.add_dbn(&equity_stream(&[("AAA", 100), ("ZZZ", 300)]), "eq").unwrap();
    let (f, _) = equities(&raw, &opts).unwrap();
    let err = f.ingest(&mut store, "databento", "databento", &BTreeMap::new()).err().unwrap().to_string();
    assert!(err.contains("`ZZZ`") && err.contains("equity."), "{}", err);
}

fn write_parquet(path: &Path, cols: Vec<(&str, ArrayRef)>) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let schema = Arc::new(Schema::new(cols.iter().map(|(n, a)| Field::new(*n, a.data_type().clone(), true)).collect::<Vec<_>>()));
    let batch = RecordBatch::try_new(schema.clone(), cols.into_iter().map(|(_, a)| a).collect()).unwrap();
    let mut w = ArrowWriter::try_new(std::fs::File::create(path).unwrap(), schema, None).unwrap();
    w.write(&batch).unwrap();
    w.close().unwrap();
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("abt-databento-{}-{}", tag, std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The bucket's layout: a day's minute bars of a root's contracts with
/// decoded prices, and the root's definitions.
#[test]
fn the_buckets_parquet_layout_reads_as_dbn_does() {
    let dir = scratch("bucket");
    let starts: Vec<i64> = (0..3).map(|m| t("2024-03-11T14:30:00") + m * MIN).collect();
    let n = starts.len();
    let mut ids = Vec::new();
    let mut ev = Vec::new();
    let mut px = Vec::new();
    for (k, s) in starts.iter().enumerate() {
        for id in [1u32, 2] {
            ids.push(id);
            ev.push(*s);
            px.push(5000.0 + id as f64 * 50.0 + k as f64);
        }
    }
    write_parquet(
        &dir.join("GLBX.MDP3/ohlcv-1m/ES.FUT/2024-03-11.parquet"),
        vec![
            ("ts_event", Arc::new(TimestampNanosecondArray::from(ev).with_timezone("UTC")) as ArrayRef),
            ("instrument_id", Arc::new(UInt32Array::from(ids.clone()))),
            ("symbol", Arc::new(StringArray::from(ids.iter().map(|i| if *i == 1 { "ESH4" } else { "ESM4" }).collect::<Vec<_>>()))),
            ("open", Arc::new(Float64Array::from(px.clone()))),
            ("high", Arc::new(Float64Array::from(px.clone()))),
            ("low", Arc::new(Float64Array::from(px.clone()))),
            ("close", Arc::new(Float64Array::from(px.clone()))),
            ("volume", Arc::new(UInt64Array::from(vec![10u64; 2 * n]))),
        ],
    );
    write_parquet(
        &dir.join("GLBX.MDP3/definition/ES.parquet"),
        vec![
            ("instrument_id", Arc::new(UInt32Array::from(vec![1u32, 2])) as ArrayRef),
            ("raw_symbol", Arc::new(StringArray::from(vec!["ESH4", "ESM4"]))),
            ("asset", Arc::new(StringArray::from(vec!["ES", "ES"]))),
            ("expiration", Arc::new(TimestampNanosecondArray::from(vec![t("2024-03-15"), t("2024-06-21")]))),
            ("activation", Arc::new(TimestampNanosecondArray::from(vec![t("2023-06-16"), t("2023-09-15")]))),
            ("min_price_increment", Arc::new(Float64Array::from(vec![0.25, 0.25]))),
            ("unit_of_measure_qty", Arc::new(Float64Array::from(vec![50.0, 50.0]))),
            ("currency", Arc::new(StringArray::from(vec!["USD", "USD"]))),
            ("instrument_class", Arc::new(StringArray::from(vec!["F", "F"]))),
            ("volume_hint", Arc::new(Int64Array::from(vec![0, 0]))),
        ],
    );
    let settings: BTreeMap<String, String> = [("files", dir.to_string_lossy().as_ref()), ("point_values", "ES=50"), ("settlement", "ES=cash")]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let d = Databento::from_settings(&settings).unwrap();
    let (f, report) = d.read(d.options()).unwrap();
    assert_eq!(report.files, 2);
    assert_eq!(report.roots["ES"].contracts, 2);
    // One session: the nearest expiry, H4.
    let close = relation(&f, "future.close");
    assert_eq!(column(close, "P"), vec![5050.0, 5051.0, 5052.0]);
    assert_eq!(strings(relation(&f, "future_spec"), "settlement"), vec!["cash", "cash"]);
    // A purchase of the bars carries the registry's relations with it.
    let req = FetchRequest {
        source: "databento".into(),
        class: "future".into(),
        relations: vec!["future.close".into()],
        calendar: "1m".into(),
        from: t("2024-03-11"),
        to: t("2024-03-12"),
        scope: "all".into(),
    };
    let got = d.fetch(&req).unwrap();
    let names: Vec<&str> = got.relations.iter().map(|(r, _)| r.as_str()).collect();
    assert_eq!(names, vec!["future.close", "continuous", "future_spec"]);
    assert!(Databento::from_settings(&[("files".to_string(), "x".to_string()), ("api".to_string(), "http://y".to_string())].into_iter().collect()).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

/// A server answering one request per connection with `answer(request
/// line, headers, body)`.
fn http_server(answers: usize, answer: impl Fn(&str, &str, &str) -> Vec<u8> + Send + 'static) -> (String, std::thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let h = std::thread::spawn(move || {
        let mut seen = Vec::new();
        for _ in 0..answers {
            let (mut s, _) = listener.accept().unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            let mut headers = String::new();
            let mut len = 0;
            loop {
                let mut l = String::new();
                r.read_line(&mut l).unwrap();
                if l == "\r\n" {
                    break;
                }
                if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                headers.push_str(&l);
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            let body = String::from_utf8(body).unwrap();
            let out = answer(&first, &headers, &body);
            seen.push(format!("{}{}", first, body));
            write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", out.len()).unwrap();
            s.write_all(&out).unwrap();
        }
        seen
    });
    (format!("http://{}", addr), h)
}

#[test]
fn the_historical_api_is_asked_with_the_key_and_answers_dbn() {
    let key = "db-test-key-ABCDE";
    let env = format!("ABT_TEST_DATABENTO_KEY_{}", std::process::id());
    std::env::set_var(&env, key);
    let expected_auth = format!("Basic {}", abt_data::adapters::http::base64(format!("{}:", key).as_bytes()));
    let stream = es_stream();
    let (base, server) = http_server(2, move |line, headers, body| {
        assert!(line.starts_with("POST /v0/timeseries.get_range "), "{}", line);
        assert!(headers.contains(&expected_auth), "{}", headers);
        assert!(body.contains("dataset=GLBX.MDP3") && body.contains("stype_in=parent") && body.contains("symbols=ES.FUT"), "{}", body);
        zstd::stream::encode_all(&stream[..], 3).unwrap()
    });
    let api = Historical {
        base,
        dataset: "GLBX.MDP3".into(),
        schema: "ohlcv-1m".into(),
        symbols: vec!["ES.FUT".into()],
        stype_in: "parent".into(),
        key_env: env.clone(),
    };
    let d = Databento::new(
        Locator::Api(api),
        Options {
            from: Some(t("2024-03-11")),
            to: Some(t("2024-03-14")),
            ..Options::default()
        },
    );
    let (f, report) = d.read(d.options()).unwrap();
    assert_eq!(report.roots["ES"].sessions, 3);
    assert_eq!(relation(&f, "future.close").num_rows(), 15);
    let seen = server.join().unwrap();
    // The definitions first, then the bars.
    assert!(seen[0].contains("schema=definition") && seen[1].contains("schema=ohlcv-1m"), "{:?}", seen);
    assert!(seen[0].contains(&format!("start={}", t("2024-03-11"))), "{:?}", seen);
    std::env::remove_var(&env);
    // Without the key, the request is not made.
    let d = Databento::new(
        Locator::Api(Historical {
            base: "http://127.0.0.1:9".into(),
            key_env: "ABT_TEST_NO_SUCH_KEY".into(),
            ..Historical::default()
        }),
        Options::default(),
    );
    assert!(d.read(d.options()).err().unwrap().to_string().contains("$ABT_TEST_NO_SUCH_KEY"));
}

#[test]
fn the_challenge_answer_is_the_hash_of_challenge_and_key_with_the_bucket() {
    // Computed independently: sha256("t7kNhwj4xqR0QYjzFKtBEG2ec2pXJ4FK|32-character-with-lots-of-filler").
    assert_eq!(
        cram("t7kNhwj4xqR0QYjzFKtBEG2ec2pXJ4FK", "32-character-with-lots-of-filler"),
        "42e2c6c6a874b2f4498bcaf0541be406901a23adef1fb2843d5426f6d2387d14-iller"
    );
}

/// A gateway: greeting, challenge, the answer checked, the subscription
/// read, then a DBN stream of a symbol mapping and two bars.
fn gateway(accept: bool) -> (String, std::thread::JoinHandle<(String, String)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let h = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        s.write_all(b"lsg_version=0.7.2\ncram=t7kNhwj4xqR0QYjzFKtBEG2ec2pXJ4FK\n").unwrap();
        let mut auth = String::new();
        r.read_line(&mut auth).unwrap();
        if !accept {
            s.write_all(b"success=0|error=Authentication failed.\n").unwrap();
            return (auth, String::new());
        }
        s.write_all(b"success=1|session_id=5\n").unwrap();
        let mut sub = String::new();
        r.read_line(&mut sub).unwrap();
        let mut start = String::new();
        r.read_line(&mut start).unwrap();
        assert_eq!(start, "start_session\n");
        let mut md = meta(None, vec![]);
        md.stype_in = None;
        let mapping = rec(Record::SymbolMapping {
            hd: Header {
                rtype: rtype::SYMBOL_MAPPING,
                publisher_id: 1,
                instrument_id: 7,
                ts_event: t("2024-03-11T14:30:00") as u64,
            },
            stype_in: Some(3),
            stype_in_symbol: "ES.v.0".into(),
            stype_out: Some(0),
            stype_out_symbol: "ESM4".into(),
            start_ts: t("2024-03-11") as u64,
            end_ts: t("2024-03-12") as u64,
        });
        let bytes = dbn::encode(&md, &[mapping, bar(7, t("2024-03-11T14:30:00"), 5100.0, 10), bar(7, t("2024-03-11T14:31:00"), 5101.0, 12)]);
        // In pieces, as a socket delivers them.
        for c in bytes.chunks(17) {
            s.write_all(c).unwrap();
            s.flush().unwrap();
        }
        (auth, sub)
    });
    (addr, h)
}

#[test]
fn a_live_session_is_authenticated_subscribed_and_stamped_at_acceptance() {
    let key = "32-character-with-lots-of-filler";
    let (addr, h) = gateway(true);
    let g = Gateway {
        addr,
        dataset: "GLBX.MDP3".into(),
        schema: "ohlcv-1m".into(),
        stype_in: "continuous".into(),
        symbols: vec!["ES.v.0".into()],
        ..Gateway::default()
    };
    let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64;
    let mut s = g.connect_with(key).unwrap();
    assert_eq!(s.session_id, "5");
    let mut got = Vec::new();
    while let Some(a) = s.next().unwrap() {
        got.push(a);
    }
    let (auth, sub) = h.join().unwrap();
    assert!(
        auth.starts_with("auth=42e2c6c6a874b2f4498bcaf0541be406901a23adef1fb2843d5426f6d2387d14-iller|dataset=GLBX.MDP3|encoding=dbn|compression=none|ts_out=0|client=abt"),
        "{}",
        auth
    );
    assert_eq!(sub, "schema=ohlcv-1m|stype_in=continuous|symbols=ES.v.0|snapshot=0|is_last=1\n");
    assert_eq!(got.len(), 3);
    assert!(got.iter().all(|a| a.at >= before));
    assert_eq!(s.symbol(7), Some("ES.v.0"));
    let f = s.rows("future", &got, 0).unwrap();
    let close = relation(&f, "future.close");
    assert_eq!(strings(close, "A"), vec!["ES.v.0", "ES.v.0"]);
    assert_eq!(column(close, "P"), vec![5100.0, 5101.0]);
    // Received at acceptance, never before the bar's close.
    let (tt, rr) = (times(close, "T"), times(close, "r"));
    assert!(tt.iter().zip(&rr).all(|(t, r)| r >= t));
    assert_eq!(strings(relation(&f, "continuous"), "contract_id"), vec!["7", "7"]);
    // The session as a feed: one bar's rows at a time, then the end.
    let (addr, h) = gateway(true);
    let g = Gateway {
        addr,
        dataset: "GLBX.MDP3".into(),
        stype_in: "continuous".into(),
        symbols: vec!["ES.v.0".into()],
        ..Gateway::default()
    };
    let mut feed = abt_data::adapters::databento_live::LiveFeed::new(g.connect_with(key).unwrap(), "future", 0);
    let first = feed.next().unwrap().unwrap();
    assert_eq!(column(relation(&first, "future.close"), "P"), vec![5100.0]);
    assert_eq!(column(relation(&feed.next().unwrap().unwrap(), "future.close"), "P"), vec![5101.0]);
    assert!(feed.next().unwrap().is_none());
    h.join().unwrap();
    // A refused session names the gateway's reason.
    let (addr, h) = gateway(false);
    let g = Gateway {
        addr,
        dataset: "GLBX.MDP3".into(),
        ..Gateway::default()
    };
    let err = g.connect_with(key).err().unwrap().to_string();
    assert!(err.contains("Authentication failed."), "{}", err);
    h.join().unwrap();
    let _ = DAY;
}

/// A gateway that accepts any key and, once subscribed, sends `records`
/// after a symbol mapping of instrument 7 as `ES.v.0`.
fn gateway_sending(records: Vec<Decoded>) -> (String, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let h = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        s.write_all(b"lsg_version=0.7.2\ncram=t7kNhwj4xqR0QYjzFKtBEG2ec2pXJ4FK\n").unwrap();
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        s.write_all(b"success=1|session_id=9\n").unwrap();
        for _ in 0..2 {
            line.clear();
            r.read_line(&mut line).unwrap();
        }
        let mut md = meta(None, vec![]);
        md.stype_in = None;
        let mapping = rec(Record::SymbolMapping {
            hd: Header {
                rtype: rtype::SYMBOL_MAPPING,
                publisher_id: 1,
                instrument_id: 7,
                ts_event: t("2024-03-11T14:00:00") as u64,
            },
            stype_in: Some(3),
            stype_in_symbol: "ES.v.0".into(),
            stype_out: Some(0),
            stype_out_symbol: "ESM4".into(),
            start_ts: t("2024-03-11") as u64,
            end_ts: t("2024-03-12") as u64,
        });
        let mut all = vec![mapping];
        all.extend(records);
        // A gateway that has sent its last record may close or wait: a
        // reader that stops at its end must not need either.
        let _ = s.write_all(&dbn::encode(&md, &all));
        let _ = s.flush();
        std::thread::sleep(std::time::Duration::from_millis(200));
    });
    (addr, h)
}

fn heartbeat(at: &str) -> Decoded {
    rec(Record::System {
        hd: Header {
            rtype: rtype::SYSTEM,
            publisher_id: 1,
            instrument_id: 0,
            ts_event: t(at) as u64,
        },
        msg: "Heartbeat".into(),
        code: Some(0),
    })
}

#[test]
fn a_recorded_live_session_keeps_a_roots_window_and_ends_at_its_end() {
    use abt_data::adapters::databento_live::LiveFeed;
    let key = "32-character-with-lots-of-filler";
    let g = |addr: String| Gateway {
        addr,
        dataset: "GLBX.MDP3".into(),
        stype_in: "continuous".into(),
        symbols: vec!["ES.v.0".into()],
        ..Gateway::default()
    };
    // 2024-03-11 is in New York's daylight time: 10:31 there is 14:31 UTC.
    let windows = Databento::session_windows("ES=10:31-16:00").unwrap();
    assert_eq!(windows["ES"].len(), 1);
    let until = t("2024-03-11T14:33:00");
    let mut stated = BTreeMap::new();
    stated.insert("calendar".to_string(), "1m".to_string());
    // A bar before the window's open is dropped and counted; the bars inside
    // it are kept, each one batch; the first bar closing after the end ends
    // the feed, and what follows it is not read.
    let (addr, h) = gateway_sending(vec![
        bar(7, t("2024-03-11T14:30:00"), 5100.0, 10),
        bar(7, t("2024-03-11T14:31:00"), 5101.0, 12),
        bar(7, t("2024-03-11T14:32:00"), 5102.0, 9),
        bar(7, t("2024-03-11T14:33:00"), 5103.0, 8),
        bar(7, t("2024-03-11T14:34:00"), 5104.0, 7),
    ]);
    let mut feed = LiveFeed::new(g(addr).connect_with(key).unwrap(), "future", 0)
        .until(until)
        .windows(windows.clone())
        .stated(stated.clone());
    let first = feed.next().unwrap().unwrap();
    assert_eq!(column(relation(&first, "future.close"), "P"), vec![5101.0]);
    assert_eq!(times(relation(&first, "future.close"), "T"), vec![t("2024-03-11T14:32:00")]);
    assert_eq!(first.attributes.get("calendar").map(String::as_str), Some("1m"));
    assert_eq!(first.attributes.get("receipt").map(String::as_str), Some("recorded"));
    assert_eq!(column(relation(&feed.next().unwrap().unwrap(), "future.close"), "P"), vec![5102.0]);
    assert!(feed.next().unwrap().is_none(), "the bar closing at 14:34 is after the end");
    assert_eq!(feed.outside_window, 1);
    h.join().unwrap();
    // A quiet session ends at the first heartbeat read after its end: the
    // wall clock is past 2024, so the first heartbeat ends it, and the bar
    // sent after it is never read.
    let (addr, h) = gateway_sending(vec![heartbeat("2024-03-11T14:31:30"), bar(7, t("2024-03-11T14:31:00"), 5101.0, 12)]);
    let mut feed = LiveFeed::new(g(addr).connect_with(key).unwrap(), "future", 0).until(until).windows(windows);
    assert!(feed.next().unwrap().is_none());
    h.join().unwrap();
    // The gateway's acknowledgement is no heartbeat: a replay whose end has
    // passed (the wall clock is past 2024) keeps the bars it replays after
    // it. Found by the first replay of the real gateway (2026-11-30), which
    // ended at the acknowledgement and recorded nothing.
    let ack = rec(Record::System {
        hd: Header {
            rtype: rtype::SYSTEM,
            publisher_id: 1,
            instrument_id: 0,
            ts_event: t("2024-03-11T14:30:30") as u64,
        },
        msg: "Subscription request 0 for ohlcv-1m data succeeded".into(),
        code: Some(1),
    });
    let (addr, h) = gateway_sending(vec![ack, bar(7, t("2024-03-11T14:31:00"), 5101.0, 12)]);
    let mut feed = LiveFeed::new(g(addr).connect_with(key).unwrap(), "future", 0).until(until);
    assert_eq!(column(relation(&feed.next().unwrap().unwrap(), "future.close"), "P"), vec![5101.0]);
    h.join().unwrap();
    assert!(abt_data::adapters::databento_live::is_heartbeat("Heartbeat", None));
    assert!(!abt_data::adapters::databento_live::is_heartbeat("Subscription request 0 for ohlcv-1m data succeeded", None));
    // A heartbeat before the end is passed over: the bar after it is read.
    let (addr, h) = gateway_sending(vec![heartbeat("2024-03-11T14:31:30"), bar(7, t("2024-03-11T14:31:00"), 5101.0, 12)]);
    let far = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos() as i64 + 3_600 * 1_000_000_000;
    let mut feed = LiveFeed::new(g(addr).connect_with(key).unwrap(), "future", 0).until(far);
    assert_eq!(column(relation(&feed.next().unwrap().unwrap(), "future.close"), "P"), vec![5101.0]);
    h.join().unwrap();
    // A window that is not one is refused as the adapter refuses it.
    assert!(Databento::session_windows("ES=20:00-21:00").is_err());
}

fn stat(id: u32, day: &str, kind: u16, price: f64, quantity: i64) -> Decoded {
    rec(Record::Statistics {
        hd: Header {
            rtype: rtype::STATISTICS,
            publisher_id: 1,
            instrument_id: id,
            ts_event: (t(day) + 21 * 60 * MIN) as u64,
        },
        ts_recv: (t(day) + 21 * 60 * MIN + 2 * MIN) as u64,
        ts_ref: t(day) as u64,
        price: if kind == 3 { fixed(price) } else { dbn::UNDEF_PRICE },
        quantity: if kind == 9 { quantity } else { dbn::UNDEF_STAT_QUANTITY },
        sequence: 1,
        ts_in_delta: 0,
        stat_type: kind,
        channel_id: 0,
        update_action: 1,
        stat_flags: 0,
    })
}

#[test]
fn the_venues_settlement_prices_and_open_interest_are_the_series_back_adjusted() {
    // ES's three sessions, with H4's settlements on the first two days and
    // M4's on the third (the session after the roll), and their open
    // interest; one of H4's prices published twice, the later kept.
    let mut raw = Raw::default();
    raw.add_dbn(&es_stream(), "es").unwrap();
    let stats = vec![
        stat(1, "2024-03-11", 3, 5003.50, 0),
        stat(1, "2024-03-12", 3, 5013.00, 0),
        stat(1, "2024-03-12", 3, 5013.25, 0),
        stat(2, "2024-03-13", 3, 5074.75, 0),
        stat(1, "2024-03-11", 9, 0.0, 2_000_000),
        stat(2, "2024-03-13", 9, 0.0, 1_500_000),
        // M4's settlement of a session the series holds H4 at: not the series'.
        stat(2, "2024-03-11", 3, 5053.00, 0),
    ];
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &stats), "stats").unwrap();
    let (f, _) = futures(&raw, &Options::default()).unwrap();
    let s = relation(&f, "future.settlement");
    // H4 + the gap of 50 before the roll, M4's own after it.
    assert_eq!(column(s, "P"), vec![5053.50, 5063.25, 5074.75]);
    assert!(strings(s, "A").iter().all(|k| k == "ES.v.0"));
    // Keyed at the session's last close, received when published.
    assert_eq!(times(s, "T")[0], t("2024-03-11") + 14 * 60 * MIN + 35 * MIN);
    assert_eq!(times(s, "r")[0], t("2024-03-11") + 21 * 60 * MIN + 2 * MIN);
    let oi = relation(&f, "future.open_interest");
    assert_eq!(column(oi, "N"), vec![2_000_000.0, 1_500_000.0]);
}

/// A future's definition listed from `activation` (E-210).
fn listed(id: u32, symbol: &str, asset: &str, activation: &str, expiration: &str) -> Decoded {
    let mut d = def_of(id, symbol, asset, b'F', expiration, 0.25);
    if let Record::InstrumentDef(def) = &mut d.record {
        def.activation = t(activation) as u64;
    }
    d
}

/// The vendor gave the id 7 to two contracts: a QG month that expired in
/// May 2015, and a 6B month listed in December 2016. Id 8 is 6B's next.
fn reused_id() -> Vec<Decoded> {
    vec![
        listed(7, "QGM5", "QG", "2013-06-03", "2015-05-26T18:30:00"),
        listed(7, "6BZ7", "6B", "2016-12-13", "2017-12-18T15:16:00"),
        listed(8, "6BH8", "6B", "2017-03-14", "2018-03-19T14:16:00"),
    ]
}

/// Two sessions of each of the two contracts of id 7.
fn reused_days() -> Vec<RollDay> {
    vec![
        ("2015-05-11", vec![(7, 2, 10, 2.5)]),
        ("2015-05-12", vec![(7, 2, 10, 2.75)]),
        ("2017-12-04", vec![(7, 2, 10, 1.25), (8, 1, 1, 1.5)]),
        ("2017-12-05", vec![(7, 2, 10, 1.5), (8, 1, 1, 1.75)]),
    ]
}

/// E-210: the vendor gives an expired contract's `instrument_id` to a new
/// one, and a read holds a definition for each. A bar is of the listing
/// whose span holds its day: id 7's bars of May 2015 are QGM5's and those
/// of December 2017 are 6BZ7's. With one definition an id (the last read),
/// the bars of 2015 were 6B's: a root's series held another root's prices
/// under a contract that expires two and a half years later, and by volume
/// it stayed there. A bar of the id between the two listings is of
/// neither: refused, naming it and the listings, or left out and counted.
#[test]
fn a_bar_is_of_the_listing_of_its_id_that_holds_its_day() {
    let raw = roll_read(reused_id(), &reused_days());
    let (f, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(report.definitions, 3);
    assert_eq!(report.roots.keys().map(String::as_str).collect::<Vec<_>>(), vec!["6B", "QG"]);
    let (b6, qg) = (&report.roots["6B"], &report.roots["QG"]);
    assert_eq!((b6.contracts, b6.sessions, b6.rolls.len()), (2, 2, 0), "{:?}", b6.rolls);
    assert_eq!((qg.contracts, qg.sessions, qg.rolls.len()), (1, 2, 0), "{:?}", qg.rolls);
    let close = relation(&f, "future.close");
    assert_eq!(strings(close, "A"), [vec!["6B.v.0"; 4], vec!["QG.v.0"; 4]].concat());
    assert_eq!(column(close, "P"), vec![1.25, 1.25, 1.5, 1.5, 2.5, 2.5, 2.75, 2.75]);
    // Each contract has its own terms, under the vendor's id.
    let spec = relation(&f, "future_spec");
    assert_eq!(strings(spec, "id"), vec!["7", "8", "7"]);
    assert_eq!(strings(spec, "root"), vec!["6B", "6B", "QG"]);
    assert_eq!(times(spec, "expiry"), vec![t("2017-12-18T15:16:00"), t("2018-03-19T14:16:00"), t("2015-05-26T18:30:00")]);
    // A bar of the evening before the activation's day is the listing's (a
    // trade date's session opens the evening before); one a day earlier is
    // of no listing.
    let with = |day: &'static str| {
        let mut days = reused_days();
        days.push((day, vec![(7, 1, 5, 9.0)]));
        roll_read(reused_id(), &days)
    };
    let (_, eve) = futures(&with("2016-12-12"), &Options::default()).unwrap();
    assert_eq!((eve.roots["6B"].sessions, eve.roots["QG"].sessions), (3, 2));
    for day in ["2016-12-11", "2016-03-01", "2015-05-27", "2017-12-19"] {
        let err = futures(&with(day), &Options::default()).unwrap_err().to_string();
        assert!(err.contains("instrument 7") && err.contains(day) && err.contains("is of no definition"), "{}: {}", day, err);
        assert!(err.contains("QGM5 2013-06-03 to 2015-05-26") && err.contains("6BZ7 2016-12-13 to 2017-12-18"), "{}", err);
        let drop = Options {
            undefined: Undefined::Drop,
            ..Options::default()
        };
        let (left_out, counted) = futures(&with(day), &drop).unwrap();
        assert_eq!(counted.dropped["outside_definition"], 1, "{}: {:?}", day, counted.dropped);
        assert_eq!(counted.roots, report.roots);
        assert_eq!((&left_out.securities, &left_out.relations), (&f.securities, &f.relations), "{}", day);
    }
}

/// Writes a day's bars of a root in the bucket's layout, each `(id,
/// symbol, minute of the session from 14:30 UTC, close, volume)`.
fn write_day(dir: &Path, root: &str, day: &str, rows: &[(u32, &str, i64, f64, u64)]) {
    let px = || Arc::new(Float64Array::from(rows.iter().map(|r| r.3).collect::<Vec<_>>())) as ArrayRef;
    write_parquet(
        &dir.join(format!("GLBX.MDP3/ohlcv-1m/{}.FUT/{}.parquet", root, day)),
        vec![
            (
                "ts_event",
                Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| t(day) + (14 * 60 + 30 + r.2) * MIN).collect::<Vec<_>>()).with_timezone("UTC")) as ArrayRef,
            ),
            ("instrument_id", Arc::new(UInt32Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>()))),
            ("symbol", Arc::new(StringArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>()))),
            ("open", px()),
            ("high", px()),
            ("low", px()),
            ("close", px()),
            ("volume", Arc::new(UInt64Array::from(rows.iter().map(|r| r.4).collect::<Vec<_>>()))),
        ],
    );
}

/// Writes a root's definitions in the bucket's layout, each `(id, symbol,
/// activation, expiration)`.
fn write_definitions(dir: &Path, root: &str, rows: &[(u32, &str, &str, &str)]) {
    let n = rows.len();
    write_parquet(
        &dir.join(format!("GLBX.MDP3/definition/{}.parquet", root)),
        vec![
            ("instrument_id", Arc::new(UInt32Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>())) as ArrayRef),
            ("raw_symbol", Arc::new(StringArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>()))),
            ("asset", Arc::new(StringArray::from(vec![root; n]))),
            ("expiration", Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| t(r.3)).collect::<Vec<_>>()))),
            ("activation", Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| t(r.2)).collect::<Vec<_>>()))),
            ("min_price_increment", Arc::new(Float64Array::from(vec![0.25; n]))),
            ("unit_of_measure_qty", Arc::new(Float64Array::from(vec![50.0; n]))),
            ("currency", Arc::new(StringArray::from(vec!["USD"; n]))),
            ("instrument_class", Arc::new(StringArray::from(vec!["F"; n]))),
        ],
    );
}

fn read_bucket(dir: &Path, undefined: &str) -> Result<(Fetched, abt_data::adapters::databento::Report), abt_data::DataError> {
    let settings: BTreeMap<String, String> = [("files", dir.to_string_lossy().as_ref()), ("undefined", undefined)]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let d = Databento::from_settings(&settings)?;
    d.read(d.options())
}

/// E-210: a bar that states its symbol is of the listing that symbol names
/// on its day, and the definition's dates are not the bounds of its bars.
/// The vendor's activation of RTYH2 is five weeks after its first bars,
/// and the expiration it filled in for a dairy month is the month's last
/// day, before the contract's last sessions: by the dates alone those bars
/// had no definition. A symbol returns ten years on, and the vendor may
/// give it the same id: of two listings of one symbol a bar is of the one
/// that expires next, within ten years. A bar after the last listing of
/// its symbol, by more than the month a filled-in expiration may be short
/// by, or more than ten years before the first, is of none. A symbol that
/// is no listing's of the id (the parent's, which a request by parent
/// states on every bar) says nothing: the dates decide.
#[test]
fn a_bar_that_states_its_symbol_is_of_the_listing_the_symbol_names_on_its_day() {
    let dir = scratch("listings");
    write_definitions(
        &dir,
        "RTY",
        &[
            (11, "RTYH2", "2021-07-07", "2022-03-18T13:30:00"),
            (13, "RTYM5", "2014-06-10", "2015-06-19T13:30:00"),
            (13, "RTYM5", "2024-06-11", "2025-06-20T13:30:00"),
        ],
    );
    write_definitions(&dir, "DC", &[(12, "DCK4", "2023-05-01", "2024-05-31")]);
    // RTYH2 five weeks before its activation; the two RTYM5 of id 13.
    write_day(&dir, "RTY", "2021-06-03", &[(11, "RTYH2", 0, 2290.0, 3)]);
    write_day(&dir, "RTY", "2015-06-01", &[(13, "RTYM5", 0, 1250.0, 3)]);
    write_day(&dir, "RTY", "2025-06-02", &[(13, "RTYM5", 0, 2070.0, 3)]);
    // DCK4 three days after the expiration its definition states.
    write_day(&dir, "DC", "2024-06-03", &[(12, "DCK4", 0, 18.5, 3)]);
    let (f, report) = read_bucket(&dir, "refuse").unwrap();
    assert!(report.dropped.values().all(|n| *n == 0), "{:?}", report.dropped);
    assert_eq!((report.definitions, report.roots["RTY"].contracts, report.roots["DC"].contracts), (4, 3, 1));
    let spec = relation(&f, "future_spec");
    // DC's contract, then RTY's in the order of the ids and, for id 13, of
    // its listings: each bar's contract is the one that expires after it.
    assert_eq!(strings(spec, "id"), vec!["12", "11", "13", "13"]);
    assert_eq!(times(spec, "expiry")[2..], [t("2015-06-19T13:30:00"), t("2025-06-20T13:30:00")]);
    assert_eq!(
        report.roots["RTY"].rolls.iter().map(|r| r.split(", gap").next().unwrap()).collect::<Vec<_>>(),
        vec!["2021-06-03 RTYM5 -> RTYH2", "2025-06-02 RTYH2 -> RTYM5"]
    );
    let spans: Vec<(&str, i64, Option<i64>)> = f.securities.iter().map(|s| (s.ticker.as_str(), s.from, s.to)).collect();
    // A contract's span opens with its first bar where that is before the
    // activation, and closes with its last where that is after the
    // expiration (E-211).
    assert!(spans.contains(&("RTYH2", t("2021-06-03T14:31:00"), Some(t("2022-03-18T13:30:00")))), "{:?}", spans);
    assert!(spans.contains(&("DCK4", t("2023-05-01"), Some(t("2024-06-03T14:31:00")))), "{:?}", spans);
    assert!(spans.contains(&("RTYM5", t("2014-06-10"), Some(t("2015-06-19T13:30:00")))), "{:?}", spans);
    assert!(spans.contains(&("RTYM5", t("2024-06-11"), Some(t("2025-06-20T13:30:00")))), "{:?}", spans);
    // Four years before the first listing's activation the symbol names
    // it: one more session of it.
    write_day(&dir, "RTY", "2010-07-06", &[(13, "RTYM5", 0, 600.0, 3)]);
    let (_, earlier) = read_bucket(&dir, "refuse").unwrap();
    assert_eq!((earlier.roots["RTY"].contracts, earlier.roots["RTY"].sessions), (3, report.roots["RTY"].sessions + 1));
    // Six weeks after the last listing expired, and eleven years before
    // the first did: of neither.
    write_day(&dir, "RTY", "2025-08-04", &[(13, "RTYM5", 0, 2200.0, 3)]);
    let err = read_bucket(&dir, "refuse").unwrap_err().to_string();
    assert!(err.contains("instrument 13 (RTYM5) at 2025-08-04") && err.contains("is of no definition"), "{}", err);
    assert!(err.contains("RTYM5 2014-06-10 to 2015-06-19, RTYM5 2024-06-11 to 2025-06-20"), "{}", err);
    write_day(&dir, "RTY", "2004-01-05", &[(13, "RTYM5", 0, 500.0, 3)]);
    let (g, counted) = read_bucket(&dir, "drop").unwrap();
    assert_eq!(counted.dropped["outside_definition"], 2, "{:?}", counted.dropped);
    assert_eq!(counted.roots, earlier.roots);
    assert_eq!(column(relation(&g, "future.close"), "P").len(), 5);
    // A symbol that names no listing of the id: by the dates. Id 12's bar
    // under the parent's symbol on a day of DCK4's span is DCK4's; three
    // days after the span it is of no definition.
    let parent = scratch("listings-parent");
    write_definitions(&parent, "DC", &[(12, "DCK4", "2023-05-01", "2024-05-31")]);
    write_day(&parent, "DC", "2024-05-30", &[(12, "DC.FUT", 0, 18.25, 3)]);
    let (_, by_date) = read_bucket(&parent, "refuse").unwrap();
    assert_eq!((by_date.roots["DC"].contracts, by_date.roots["DC"].sessions), (1, 1));
    write_day(&parent, "DC", "2024-06-03", &[(12, "DC.FUT", 0, 18.5, 3)]);
    let err = read_bucket(&parent, "refuse").unwrap_err().to_string();
    assert!(err.contains("instrument 12 (DC.FUT) at 2024-06-03") && err.contains("DCK4 2023-05-01 to 2024-05-31"), "{}", err);
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&parent);
}

/// The `continuous` rows a store holds: each bar's time with the registry
/// ids of its root and of its contract.
fn stored_contracts(store: &Store, version: &str) -> Vec<(i64, u64, u64)> {
    let mut out = Vec::new();
    for b in store.read(version, &RowFilter::default()).unwrap() {
        let ids = |name: &str| b.column_by_name(name).unwrap().as_primitive::<UInt64Type>().values().to_vec();
        let (roots, contracts) = (ids("root_id"), ids("contract_id"));
        out.extend(times(&b, "t").into_iter().zip(roots).zip(contracts).map(|((t, r), c)| (t, r, c)));
    }
    out.sort();
    out
}

/// A live session's `continuous` row (`databento_live`): the root by its
/// continuous symbol, the contract by the vendor's id alone.
fn live_row(root: &str, at: i64, contract: &str) -> Fetched {
    let ts = arrow::datatypes::DataType::Timestamp(arrow::datatypes::TimeUnit::Nanosecond, None);
    let schema = Schema::new(vec![
        Field::new("root_id", arrow::datatypes::DataType::Utf8, false),
        Field::new("t", ts.clone(), false),
        Field::new("contract_id", arrow::datatypes::DataType::Utf8, true),
        Field::new("adjustment", arrow::datatypes::DataType::Float64, true),
        Field::new("r", ts, false),
    ]);
    let batch = RecordBatch::try_new(
        Arc::new(schema),
        vec![
            Arc::new(StringArray::from(vec![root])) as ArrayRef,
            Arc::new(TimestampNanosecondArray::from(vec![at])),
            Arc::new(StringArray::from(vec![contract])),
            Arc::new(Float64Array::from(vec![0.0])),
            Arc::new(TimestampNanosecondArray::from(vec![at])),
        ],
    )
    .unwrap();
    Fetched {
        relations: vec![("continuous".to_string(), batch)],
        keys: Keys::Listed,
        ..Fetched::default()
    }
}

/// E-211: a vendor id is an instrument over a span (D-2.4), and Databento
/// gives an expired contract's id to a new one. The two contracts of id 7,
/// a root each and a read each as a staging makes them, are two instruments
/// of the registry, each over its own listing, and a root's bars name its
/// own contract. With a key one instrument for good, 6B's contract was
/// QG's: one registry id, its span and its terms the first read's, under
/// two roots. Rows that name a contract by the id alone (a live session's)
/// are the instrument whose span holds them, and a new one, listed from
/// the row, where none does.
#[test]
fn a_reused_instrument_id_is_one_instrument_for_each_contract_it_names() {
    let days = reused_days();
    let read = |defs: Vec<Decoded>, days: &[RollDay]| futures(&roll_read(defs, days), &Options::default()).unwrap().0;
    let (qg, b6) = (read(reused_id()[..1].to_vec(), &days[..2]), read(reused_id()[1..].to_vec(), &days[2..]));
    let mut store = Store::temporary("databento-reused-id").unwrap();
    let mut version = String::new();
    for f in [&qg, &b6] {
        version = f.ingest(&mut store, "databento", "databento", &BTreeMap::new()).unwrap().versions["continuous"].clone();
    }
    let of = |store: &Store, key: &str| -> Vec<(u64, i64, Option<i64>)> {
        let mut v: Vec<_> = abt_data::adapter::instruments(store)
            .unwrap()
            .into_iter()
            .filter(|i| i.key == key)
            .map(|i| (i.id, i.from, i.to))
            .collect();
        v.sort_by_key(|x| x.1);
        v
    };
    let sevens = of(&store, "7");
    assert_eq!(sevens.len(), 2, "{:?}", sevens);
    assert_eq!((sevens[0].1, sevens[0].2), (t("2013-06-03"), Some(t("2015-05-26T18:30:00"))));
    assert_eq!((sevens[1].1, sevens[1].2), (t("2016-12-13"), Some(t("2017-12-18T15:16:00"))));
    let (qgm5, bz7) = (sevens[0].0, sevens[1].0);
    let (qg_root, b6_root) = (of(&store, "QG.v.0")[0].0, of(&store, "6B.v.0")[0].0);
    let rows = stored_contracts(&store, &version);
    assert_eq!(rows.len(), 8);
    assert!(rows[..4].iter().all(|r| (r.1, r.2) == (qg_root, qgm5)), "{:?}", rows);
    assert!(rows[4..].iter().all(|r| (r.1, r.2) == (b6_root, bz7)), "{:?}", rows);
    // A live session's rows. In the second listing's span, that listing's
    // instrument and no new one; after both, a third instrument of the id,
    // listed from the row, which its later rows name too.
    let live = |store: &mut Store, when: &str| live_row("6B.v.0", t(when), "7").ingest(store, "databento", "databento", &BTreeMap::new()).unwrap().versions["continuous"].clone();
    let version = live(&mut store, "2017-12-06T15:00:00");
    let rows = stored_contracts(&store, &version);
    assert_eq!(rows.last().map(|r| (r.0, r.1, r.2)), Some((t("2017-12-06T15:00:00"), b6_root, bz7)));
    assert_eq!(of(&store, "7").len(), 2);
    live(&mut store, "2026-03-02T15:00:00");
    let version = live(&mut store, "2026-03-03T15:00:00");
    let sevens = of(&store, "7");
    assert_eq!(sevens.len(), 3, "{:?}", sevens);
    assert_eq!((sevens[2].1, sevens[2].2), (t("2026-03-02T15:00:00"), None));
    let rows = stored_contracts(&store, &version);
    assert_eq!(rows.iter().filter(|r| r.0 >= t("2026-03-02")).map(|r| r.2).collect::<Vec<_>>(), vec![sevens[2].0; 2]);
    // A row outside the spans a read states for its key is refused: the
    // adapter of keyed rows attributes a row through the span that holds
    // its time.
    let mut f = b6.clone();
    for s in f.securities.iter_mut().filter(|s| s.key == "7") {
        s.to = Some(t("2017-12-04T15:00:00"));
    }
    let mut other = Store::temporary("databento-reused-id-refused").unwrap();
    let err = f.ingest(&mut other, "databento", "databento", &BTreeMap::new()).unwrap_err().to_string();
    assert!(err.contains("the key `7` of databento names no instrument at 2017-12-05"), "{}", err);
}

/// A root's stream for the gap tests: one-minute bars `(day, id, minute of
/// the session from 14:30 UTC, close, volume)`.
fn minute_read(defs: Vec<Decoded>, bars: &[(&str, u32, i64, f64, u64)]) -> Raw {
    let mut records = defs;
    for &(day, id, minute, close, volume) in bars {
        records.push(bar(id, t(day) + (14 * 60 + 30 + minute) * MIN, close, volume));
    }
    let mut raw = Raw::default();
    raw.add_dbn(&dbn::encode(&meta(Some(6), vec![]), &records), "gaps").unwrap();
    raw
}

/// E-213: a roll's gap is the two contracts' prices of one minute. BTC's
/// front month prints through the session and its last bar is five hours
/// after the next month's last; the market rose 1,000 in between. The next
/// month trades 500 above the front one. Measured between the two last
/// closes of the session the gap is 40,555 - 41,000 = -445: the series
/// before the roll is shifted the wrong way by 950. At the last minute both
/// printed (the sixth: 40,555 and 40,050) it is 505.
///
/// Without such a minute the new contract's price is its last close at or
/// before the old one's last bar, never a later one: 40,520 - 40,040 = 480,
/// where the last close of the session (41,500, five hours on) gave 1,460.
/// With no bar of the new contract by then, its last close of the session
/// stands, as before, and the report says how far apart the two prices are.
#[test]
fn a_rolls_gap_is_the_two_contracts_prices_of_one_minute() {
    let btc = || {
        vec![
            def_of(1, "BTCF4", "BTC", b'F', "2024-01-26T16:00:00", 0.25),
            def_of(2, "BTCG4", "BTC", b'F', "2024-02-23T16:00:00", 0.25),
        ]
    };
    let day = "2024-01-22";
    // The front month's first minutes, 10 higher each; the day after, both
    // months once.
    let front = |minutes: &[i64]| -> Vec<(&str, u32, i64, f64, u64)> { minutes.iter().map(|&m| (day, 1u32, m, 40_000.0 + 10.0 * m as f64, 1u64)).collect() };
    let next_day = [("2024-01-23", 1u32, 0i64, 41_050.0, 1u64), ("2024-01-23", 2, 0, 41_600.0, 50)];
    let read = |first: Vec<(&'static str, u32, i64, f64, u64)>| {
        let bars: Vec<_> = first.into_iter().chain(next_day).collect();
        let (f, report) = futures(&minute_read(btc(), &bars), &Options::default()).unwrap();
        (f, report.roots["BTC"].clone())
    };
    // Both print in the sixth minute; the front month prints again five
    // hours later.
    let mut bars = front(&[0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
    bars.extend([(day, 1, 300, 41_000.0, 1), (day, 2, 2, 40_520.0, 50), (day, 2, 5, 40_555.0, 50)]);
    let (f, root) = read(bars);
    assert_eq!(root.rolls, vec!["2024-01-23 BTCF4 -> BTCG4, gap 505".to_string()]);
    assert_eq!((root.gaps_same_minute, root.gaps_at_or_before, root.gaps_apart.len()), (1, 0, 0), "{:?}", root.gaps_apart);
    let p = column(relation(&f, "future.close"), "P");
    assert_eq!((p[0], p[10], p[11]), (40_505.0, 41_505.0, 41_600.0));
    assert_eq!(column(relation(&f, "continuous"), "adjustment")[..11], [505.0; 11]);
    // No minute of both: the next month's close before the front one's
    // last bar, not its close five hours after it.
    let mut bars = front(&[0, 1, 3, 4]);
    bars.extend([(day, 2, 2, 40_520.0, 50), (day, 2, 300, 41_500.0, 50)]);
    let (_, root) = read(bars);
    assert_eq!(root.rolls, vec!["2024-01-23 BTCF4 -> BTCG4, gap 480".to_string()]);
    assert_eq!((root.gaps_same_minute, root.gaps_at_or_before), (0, 1));
    assert_eq!(root.gaps_apart, vec!["2024-01-23 BTCF4 -> BTCG4, -2 min".to_string()]);
    // The next month's only bar of the session is after the front one's
    // last: the two last closes, 296 minutes apart.
    let mut bars = front(&[0, 1, 3, 4]);
    bars.push((day, 2, 300, 41_500.0, 50));
    let (_, root) = read(bars);
    assert_eq!(root.rolls, vec!["2024-01-23 BTCF4 -> BTCG4, gap 1460".to_string()]);
    assert_eq!((root.gaps_same_minute, root.gaps_at_or_before), (0, 0));
    assert_eq!(root.gaps_apart, vec!["2024-01-23 BTCF4 -> BTCG4, 296 min".to_string()]);
}

/// NIY's stream for the point-value tests: one contract, a bar a day on
/// five days.
fn niy_stream() -> Vec<u8> {
    let days: Vec<RollDay> = ["2024-03-11", "2024-03-12", "2024-03-13", "2024-03-14", "2024-03-15"]
        .into_iter()
        .enumerate()
        .map(|(d, day)| (day, vec![(1u32, 1i64, 10u64, 38_000.0 + 5.0 * d as f64)]))
        .collect();
    roll_stream(vec![def_of(1, "NIYM4", "NIY", b'F', "2024-06-13T21:00:00", 5.0)], &days)
}

/// E-214: a root quoted in another currency has a point worth that day's
/// exchange rate, and one constant for the whole history is wrong by the
/// rate's drift (the yen: 80 to the dollar in 2011, 150 in 2024). A dated
/// series states the root's point value by day: a session's day takes the
/// value in force on it. The contract's terms and the instrument's
/// multiplier are one number each: the value in force when the contract's
/// terms were first known (the series' first where that is earlier), and
/// the root's last session's.
#[test]
fn a_root_quoted_in_another_currency_takes_its_point_value_by_day() {
    let mut raw = Raw::default();
    raw.add_dbn(&niy_stream(), "niy").unwrap();
    let dated = |series: &[(&str, f64)], constant: Option<f64>| Options {
        point_series: BTreeMap::from([("NIY".to_string(), series.iter().map(|(d, v)| (t(d), *v)).collect::<Vec<_>>())]),
        point_values: constant.map(|v| ("NIY".to_string(), v)).into_iter().collect(),
        ..Options::default()
    };
    // 500 yen a point at 0.0068, 0.00675 and 0.0067 dollars the yen.
    let series = [("2024-03-08", 3.4), ("2024-03-12", 3.375), ("2024-03-15", 3.35)];
    let (f, report) = futures(&raw, &dated(&series, None)).unwrap();
    let pv = relation(&f, "future.point_value");
    assert_eq!(column(pv, "V"), vec![3.4, 3.375, 3.375, 3.375, 3.35]);
    assert_eq!(times(pv, "T"), ["2024-03-11", "2024-03-12", "2024-03-13", "2024-03-14", "2024-03-15"].map(t).to_vec());
    assert_eq!(report.roots["NIY"].point_values_dated, 5);
    // The contract was listed before the series starts: its terms state the
    // series' first value. The root's multiplier is the last session's.
    assert_eq!(column(relation(&f, "future_spec"), "point_value"), vec![3.4]);
    let multiplier = |f: &Fetched, key: &str| f.terms.iter().find(|x| x.key == key).unwrap().multiplier;
    assert_eq!((multiplier(&f, "NIY.v.0"), multiplier(&f, "1")), (Some(3.35), Some(3.4)));
    // Without the series, the definition's size on every day, as before.
    let (bare, report) = futures(&raw, &Options::default()).unwrap();
    assert_eq!(column(relation(&bare, "future.point_value"), "V"), vec![50.0; 5]);
    assert_eq!((report.roots["NIY"].point_values_dated, multiplier(&bare, "NIY.v.0")), (0, Some(50.0)));
    // The prices are the same either way.
    assert_eq!(relation(&f, "future.close"), relation(&bare, "future.close"));
    // A series that starts after the root's first session: the days before
    // take the root's stated value, and without one the read is refused.
    let late = [("2024-03-13", 3.375)];
    let (f, report) = futures(&raw, &dated(&late, Some(3.3333))).unwrap();
    assert_eq!(column(relation(&f, "future.point_value"), "V"), vec![3.3333, 3.3333, 3.375, 3.375, 3.375]);
    assert_eq!(report.roots["NIY"].point_values_dated, 3);
    let err = futures(&raw, &dated(&late, None)).unwrap_err().to_string();
    assert!(err.contains("the point values of NIY by day start on 2024-03-13") && err.contains("session of 2024-03-11"), "{}", err);
}

/// E-214: `--point-value-series FILE` of an ingest, lines of
/// `ROOT,YYYY-MM-DD,VALUE`: the store answers each day's value, the note
/// and the report count the sessions that took one, and a file that is not
/// such lines is refused before anything is written.
#[test]
fn the_point_value_series_option_of_an_ingest_is_read_noted_and_stored() {
    let dir = scratch("point-series-cli");
    let path = |name: &str| dir.join(name).to_string_lossy().into_owned();
    std::fs::write(dir.join("niy.dbn"), niy_stream()).unwrap();
    std::fs::write(
        dir.join("pv.csv"),
        "# root,day,dollars a point\nNIY,2024-03-08,3.4\nNIY,2024-03-12,3.375\n\nNIY,2024-03-15,3.35\nRY,2024-03-08,850\n",
    )
    .unwrap();
    let run = |args: &[&str]| -> (Option<i32>, String, String) {
        let o = std::process::Command::new(env!("CARGO_BIN_EXE_abt-data")).args(args).output().expect("abt-data runs");
        (o.status.code(), String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
    };
    let ingest = |store: &str, series: &str| {
        run(&[
            "ingest",
            "--store",
            &path(store),
            "--adapter",
            "databento",
            "--from",
            &path("niy.dbn"),
            "--point-value-series",
            &path(series),
            "--report",
            &path("report.json"),
        ])
    };
    let (code, out, err) = ingest("store", "pv.csv");
    assert_eq!(code, Some(0), "{}\n{}", out, err);
    assert!(err.contains("note: NIY: 5 of 5 sessions take their day's point value from --point-value-series"), "{}", err);
    assert!(!err.contains("note: RY"), "a root the read does not hold is passed over: {}", err);
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path("report.json")).unwrap()).unwrap();
    assert_eq!(v["roots"]["NIY"]["point_values_dated"].as_u64(), Some(5), "{}", v);
    let (code, rows, err) = run(&["query", "--store", &path("store"), "future.point_value over 2024-03-10..2024-03-16"]);
    assert_eq!(code, Some(0), "{}\n{}", rows, err);
    let with = |value: &str| rows.lines().filter(|l| l.contains(value)).count();
    assert_eq!((rows.lines().count(), with("| 3.4 |"), with("| 3.375 |"), with("| 3.35 |")), (2 + 5, 1, 3, 1), "{}", rows);
    // Lines that are no series: a day out of order, a value that is no
    // positive number, a line of two fields, a date with a time.
    for (bad, why) in [
        ("NIY,2024-03-12,3.4\nNIY,2024-03-08,3.3\n", "a day not after the root's day before"),
        ("NIY,2024-03-12,0\n", "no positive finite value"),
        ("NIY,3.4\n", "not three fields"),
        ("NIY,2024-03-12T10:00:00,3.4\n", "no root or no date"),
    ] {
        std::fs::write(dir.join("bad.csv"), bad).unwrap();
        let (code, _, err) = ingest("refused", "bad.csv");
        assert_eq!(code, Some(2), "{}: {}", why, err);
        assert!(err.contains(why) && err.contains("bad.csv line"), "{}: {}", why, err);
        assert!(!dir.join("refused").exists(), "{}", why);
    }
    let _ = std::fs::remove_dir_all(&dir);
}
