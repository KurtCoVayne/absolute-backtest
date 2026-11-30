//! Stable security identifiers (data-bundle doc, section 3 "Identity" and
//! section 4 "Identity is the survivorship fix"): an `Equity` is an id the
//! bundle assigns, surviving ticker changes and the reuse of a ticker by a
//! later company; `ticker(A, @T, S)` is a relation; a ticker literal names
//! the security carrying it at the bundle date.

use abt_tests as common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::sync::Arc;

use abt_data::adapter::{ingest_keyed, Security, Terms};
use abt_data::service::DataService;
use abt_data::Store;
use abt_kernel::check::Program;
use abt_kernel::data::{business_days, check_identities, load_parquet_dir, write_parquet_dir};
use abt_kernel::kernel::time::format_timestamp;
use abt_kernel::kernel::{DataClient, Dataset, ExecConfig, Replay, RunError, Value};
use abt_kernel::table::{to_text, write_text_table};
use abt_tests::run;
use arrow::array::{ArrayRef, Float64Array, RecordBatch, StringArray, TimestampNanosecondArray};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

/// Buy the security carrying `ticker` once, when flat, and hold it.
fn hold_named(ticker: &str) -> Program {
    let src = common::strategy(
        "hold_named",
        &format!(
            "    target : Equity = \"{}\"
    qty : Quantity<Shares> = 10 shares",
            ticker
        ),
        "",
        "    decide(T, trade(target, qty)) :- universe(target, T), flat(target, T).",
    );
    common::program(&src, "hold_named")
}

/// Six weekdays from 2024-01-08. E1 is AAA throughout; E2 is BBB for the
/// first three days and BBX from the fourth; E3 lists on the fifth day and
/// takes the ticker BBB.
fn market() -> Dataset {
    let days = business_days((2024, 1, 8), 6);
    let mut ds = Dataset::new();
    let e1 = ds.add_security("E1", "AAA", days[0], None);
    let e2 = ds.add_security("E2", "BBB", days[0], Some(days[3]));
    assert_eq!(ds.add_security("E2", "BBX", days[3], None), e2, "one id, two tickers");
    let e3 = ds.add_security("E3", "BBB", days[4], None);
    for (i, &t) in days.iter().enumerate() {
        for (sym, p, listed) in [(e1, 10.0, true), (e2, 20.0, true), (e3, 5.0, i >= 4)] {
            if !listed {
                continue;
            }
            common::add_bar(&mut ds, sym, t, p, 1_000_000.0);
        }
    }
    ds.derive_tickers();
    ds
}

fn day(ds: &Dataset, i: usize) -> i64 {
    let mut keys: Vec<i64> = ds.facts["listed"].iter().map(|tu| tu[1].as_time().unwrap()).collect();
    keys.sort();
    keys.dedup();
    keys[i]
}

#[test]
fn the_ticker_relation_is_derived_from_the_security_table() {
    let ds = market();
    let rows: Vec<(String, String, String)> = ds.facts["ticker"]
        .iter()
        .map(|tu| {
            (
                ds.symbols.name(tu[0].as_equity().unwrap()).to_string(),
                format_timestamp(tu[1].as_time().unwrap()),
                ds.label_name(&tu[2]).unwrap().to_string(),
            )
        })
        .collect();
    assert!(rows.contains(&("E2".into(), "2024-01-10".into(), "BBB".into())), "{:?}", rows);
    assert!(rows.contains(&("E2".into(), "2024-01-11".into(), "BBX".into())), "{:?}", rows);
    assert!(rows.contains(&("E3".into(), "2024-01-12".into(), "BBB".into())), "{:?}", rows);
    assert!(!rows.iter().any(|(id, t, _)| id == "E3" && t.as_str() < "2024-01-12"), "E3 has no ticker before it lists: {:?}", rows);
    assert_eq!(rows.len(), 6 + 6 + 2);
    assert!(check_identities(&ds).is_empty());
    // The bundle date defaults to the last bar.
    assert_eq!(ds.bundle_date(), Some(day(&ds, 5)));
}

#[test]
fn a_ticker_change_keeps_the_position_on_the_same_id() {
    let ds = market();
    let p = hold_named("BBB");
    // As of the bundle date (the last bar) BBB is E3; ask for E2 by its old name as of day 2.
    let cfg = ExecConfig {
        initial_cash: 10_000.0,
        as_of: Some(day(&ds, 1)),
        ..ExecConfig::frictionless()
    };
    let r = run(&p, &ds, cfg).unwrap();
    assert_eq!(r.fills.len(), 1, "{:?}", r.fills);
    assert_eq!(r.symbols[r.fills[0].equity as usize], "E2");
    // The rename on day 4 changes nothing about the position.
    assert_eq!(
        r.final_positions.iter().map(|(s, q)| (r.symbols[*s as usize].clone(), *q)).collect::<Vec<_>>(),
        vec![("E2".to_string(), 10.0)]
    );
    assert_eq!(r.decisions.len(), 1, "flat(E2) is false after the buy whatever its ticker: {:?}", r.decisions.len());
}

#[test]
fn a_reused_ticker_resolves_by_the_bundle_date() {
    let ds = market();
    let p = hold_named("BBB");
    // Default bundle date: the last bar, when BBB is the new listing E3.
    let r = run(
        &p,
        &ds,
        ExecConfig {
            initial_cash: 10_000.0,
            ..ExecConfig::frictionless()
        },
    )
    .unwrap();
    assert_eq!(r.fills.len(), 1, "{:?}", r.fills);
    assert_eq!(r.symbols[r.fills[0].equity as usize], "E3");
    assert_eq!(format_timestamp(r.fills[0].t), "2024-01-15", "E3 is in the universe from day 5; the decision fills on day 6");
    // A bundle date before the listing resolves to E2.
    let r = run(
        &p,
        &ds,
        ExecConfig {
            initial_cash: 10_000.0,
            as_of: Some(day(&ds, 2)),
            ..ExecConfig::frictionless()
        },
    )
    .unwrap();
    assert_eq!(r.symbols[r.fills[0].equity as usize], "E2", "BBB as of day 3 is still E2");
}

#[test]
fn a_ticker_no_security_ever_carries_is_a_configuration_error() {
    let ds = market();
    let p = hold_named("ZZZ");
    let err = run(&p, &ds, ExecConfig::frictionless()).err().unwrap();
    match &err {
        RunError::Config(m) => assert!(m.contains("ZZZ") && m.contains("2024-01-15"), "{}", m),
        e => panic!("expected a configuration error, got {}", e),
    }
    // BBX is carried from day 4, by E2: as of day 2 it names the security
    // that first carries it after (E-117: a root that lists after the
    // bundle date enters the universe when it lists).
    let p = hold_named("BBX");
    let r = run(
        &p,
        &ds,
        ExecConfig {
            initial_cash: 10_000.0,
            as_of: Some(day(&ds, 1)),
            ..ExecConfig::frictionless()
        },
    )
    .unwrap();
    assert_eq!(r.symbols[r.fills[0].equity as usize], "E2", "BBX's first carrier");
    // A dataset without a security table is the old world: the ticker is the id.
    let mut legacy = Dataset::new();
    let (aaa, bbb) = (legacy.intern("AAA"), legacy.intern("BBB"));
    for t in business_days((2024, 1, 8), 6) {
        common::add_bar(&mut legacy, aaa, t, 10.0, 1_000_000.0);
        common::add_bar(&mut legacy, bbb, t, 20.0, 1_000_000.0);
    }
    legacy.derive_tickers();
    let r = run(&hold_named("BBB"), &legacy, ExecConfig::frictionless()).unwrap();
    assert_eq!(r.symbols[r.fills[0].equity as usize], "BBB");
}

#[test]
fn the_identity_bundle_tests_catch_overlaps() {
    let days = business_days((2024, 1, 8), 6);
    let mut ds = Dataset::new();
    ds.add_security("E1", "AAA", days[0], None);
    ds.add_security("E2", "AAA", days[2], None);
    let errs = check_identities(&ds);
    assert_eq!(errs.len(), 1, "{:?}", errs);
    assert!(errs[0].contains("AAA") && errs[0].contains("E1") && errs[0].contains("E2"), "{}", errs[0]);
    let mut ds = Dataset::new();
    ds.add_security("E1", "AAA", days[0], Some(days[3]));
    ds.add_security("E1", "AAB", days[2], None);
    let errs = check_identities(&ds);
    assert!(errs.iter().any(|e| e.contains("E1") && e.contains("overlap")), "{:?}", errs);
    let mut ds = Dataset::new();
    ds.add_security("E1", "AAA", days[3], Some(days[1]));
    assert!(check_identities(&ds).iter().any(|e| e.contains("before")), "{:?}", check_identities(&ds));
}

#[test]
fn the_security_table_loads_and_round_trips_through_parquet() {
    let p = hold_named("BBB");
    let dir = std::env::temp_dir().join(format!("abt-identity-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    write_parquet_dir(&p, &market(), &dir).unwrap();
    let securities = to_text(&dir.join("securities.parquet")).unwrap();
    assert!(securities.starts_with("id,ticker,from,to\n"), "{}", securities);
    assert!(securities.contains("E2,BBB,2024-01-08,2024-01-11\n") && securities.contains("E2,BBX,2024-01-11,\n"), "{}", securities);
    // The derived ticker relation is not written: it is rebuilt from the table.
    assert!(!dir.join("ticker.parquet").exists());
    let (ds, notes) = abt_tests::load_fixture(&p, &dir).unwrap();
    assert!(notes.is_empty(), "{:?}", notes);
    assert_eq!(ds.securities.len(), 4);
    assert_eq!(ds.facts["ticker"].len(), 14);
    let r = run(
        &p,
        &ds,
        ExecConfig {
            initial_cash: 10_000.0,
            ..ExecConfig::frictionless()
        },
    )
    .unwrap();
    assert_eq!(r.symbols[r.fills[0].equity as usize], "E3");
    // An equity field that is not a security id is an error naming the row.
    write_text_table(&dir.join("close.parquet"), "A,T,P\nE9,2024-01-08,1.0\n").unwrap();
    let err = load_parquet_dir(&p, &dir).expect_err("E9 is not in the table");
    assert!(err.contains("close.parquet row 1") && err.contains("E9") && err.contains("securities.parquet"), "{}", err);
    // A malformed table is an error too.
    write_text_table(&dir.join("securities.parquet"), "id,ticker,from,to\nE1,AAA,2024-01-08,\nE2,AAA,2024-01-09,\n").unwrap();
    let err = load_parquet_dir(&p, &dir).expect_err("overlapping tickers");
    assert!(err.contains("AAA"), "{}", err);
    let _ = fs::remove_dir_all(&dir);
}

/// A futures contract's rows keyed by its vendor key: `close` over the
/// days given and its `future_spec` (last trade and expiry on `last`), as
/// the Databento adapter writes them.
fn contract_rows(key: &str, root: &str, days: &[i64], last: i64) -> Vec<(String, RecordBatch)> {
    let ns = || DataType::Timestamp(TimeUnit::Nanosecond, None);
    let keys = || -> ArrayRef { Arc::new(StringArray::from(vec![key; days.len()])) };
    let close = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("A", DataType::Utf8, false),
            Field::new("T", ns(), false),
            Field::new("P", DataType::Float64, true),
            Field::new("r", ns(), false),
        ])),
        vec![
            keys(),
            Arc::new(TimestampNanosecondArray::from(days.to_vec())),
            Arc::new(Float64Array::from(vec![7.1; days.len()])),
            Arc::new(TimestampNanosecondArray::from(days.to_vec())),
        ],
    )
    .unwrap();
    let one = |t: i64| -> ArrayRef { Arc::new(TimestampNanosecondArray::from(vec![t])) };
    let spec = RecordBatch::try_new(
        Arc::new(Schema::new(vec![
            Field::new("id", DataType::Utf8, false),
            Field::new("first_trade", ns(), false),
            Field::new("root", DataType::Utf8, true),
            Field::new("expiry", ns(), true),
            Field::new("last_trade", ns(), true),
            Field::new("point_value", DataType::Float64, true),
            Field::new("tick", DataType::Float64, true),
            Field::new("settlement", DataType::Utf8, true),
            Field::new("r", ns(), false),
        ])),
        vec![
            Arc::new(StringArray::from(vec![key])),
            one(days[0]),
            Arc::new(StringArray::from(vec![root])),
            one(last),
            one(last),
            // The vendor gives the contract no point value (CNHZ8's NaN).
            Arc::new(Float64Array::from(vec![f64::NAN])),
            Arc::new(Float64Array::from(vec![0.0001])),
            Arc::new(StringArray::from(vec!["physical"])),
            one(days[0]),
        ],
    )
    .unwrap();
    vec![("future.close".to_string(), close), ("future_spec".to_string(), spec)]
}

/// A store of the equity source's EXC (its key 127575) and AAA (E1), a bar
/// of each on every day of `days`.
fn exc_store(tag: &str, days: &[i64]) -> Store {
    let mut store = Store::temporary(&format!("identity-{}-{}", tag, std::process::id())).unwrap();
    let mut ds = Dataset::new();
    let exc = ds.add_security("127575", "EXC", days[0], None);
    let aaa = ds.add_security("E1", "AAA", days[0], None);
    for &t in days {
        common::add_bar(&mut ds, exc, t, 40.0, 1_000_000.0);
        common::add_bar(&mut ds, aaa, t, 10.0, 1_000_000.0);
    }
    ds.derive_tickers();
    abt::ingest_dataset(&mut store, &ds, "equity", &abt::dataset_attributes(&ds, "@1d", &BTreeMap::new())).unwrap();
    store
}

/// What a source states of daily rows it vouches for.
fn reviewed_daily() -> BTreeMap<String, String> {
    BTreeMap::from([("reviewed".to_string(), "complete".to_string()), ("calendar".to_string(), "1d".to_string())])
}

/// A futures contract of no declared multiplier, as CNHZ8 is.
fn future_terms(key: &str) -> Terms {
    Terms {
        key: key.into(),
        class: "future".into(),
        multiplier: None,
        commission_per_contract: None,
    }
}

/// Buy 10 of every name when flat, and hold.
fn hold_all() -> Program {
    common::program(
        &common::strategy("hold_all", "    qty : Quantity<Shares> = 10 shares", "", "    decide(T, trade(A, qty)) :- universe(A, T), flat(A, T)."),
        "hold_all",
    )
}

/// ERRATA E-188: an instrument is its registry id (D-2.3), so an equity
/// and a futures contract that two sources name by one key are two. The
/// pipeline's equity store holds Norgate's EXC (asset 127575) and, added
/// later, Databento's CNHZ8 (instrument 127575, last trade 2018-12-31);
/// interned by the key alone they were one symbol, which took the
/// contract's terms, and every EXC position from the contract's last trade
/// on was closed as its expiry.
#[test]
fn an_equity_and_a_futures_contract_of_two_sources_sharing_a_key_are_two_instruments() {
    common::init();
    let days = business_days((2024, 1, 8), 6);
    let mut store = exc_store("two", &days);
    // Databento's contract 127575, CNHZ8, listed before the equities' first
    // day (so the registry lists it first) and trading to its last trade on
    // day 2.
    let contract = Security {
        key: "127575".into(),
        ticker: "CNHZ8".into(),
        from: days[0] - 3 * 86_400_000_000_000,
        to: None,
    };
    ingest_keyed(
        &mut store,
        "databento",
        &[contract],
        &[future_terms("127575")],
        &contract_rows("127575", "CNH", &days[..3], days[2]),
        "databento",
        &reviewed_daily(),
    )
    .unwrap();
    let svc = DataService::new(store);
    let client = DataClient::connect(abt::connect_data(&svc).unwrap()).unwrap();
    // Every name bought when flat and held: the equity held through the
    // contract's last trade keeps its position.
    let p = hold_all();
    let cfg = ExecConfig {
        initial_cash: 100_000.0,
        ..ExecConfig::frictionless()
    };
    let r = abt_kernel::kernel::run_on(&p, None, &client, cfg, &Replay::default()).unwrap();
    assert!(r.events.iter().all(|ev| ev.kind.name() != "contract_expiry"), "{:#?}", r.events);
    assert_eq!(r.fills.len(), 2, "one buy of each name: {:?}", r.fills);
    let held: BTreeMap<String, f64> = r.final_positions.iter().map(|(s, q)| (r.symbols[*s as usize].clone(), *q)).collect();
    assert_eq!(held, BTreeMap::from([("127575".to_string(), 10.0), ("E1".to_string(), 10.0)]));
    // Two symbols with two ids: the equity, registered first, named by its
    // key as before and without terms, the contract by its key and vendor
    // with its own; a key no other source has is the name it was.
    let bound = abt_kernel::kernel::bind(&p, &client).unwrap();
    let mut names = bound.symbols.names().to_vec();
    names.sort();
    assert_eq!(names, ["127575", "127575@databento", "E1"]);
    let (e, f) = (bound.symbols.get("127575").unwrap(), bound.symbols.get("127575@databento").unwrap());
    assert!(bound.ids[e as usize] < bound.ids[f as usize], "two registry ids, EXC's first: {:?}", bound.ids);
    assert!(!bound.contracts.contains_key(&e), "EXC is a share: {:?}", bound.contracts.get(&e));
    let spec = bound.contracts[&f].future_spec.clone().expect("CNHZ8's terms");
    assert_eq!((spec.root.as_str(), spec.last_trade, bound.contracts[&f].future), ("CNH", Some(days[2]), true));
    assert_eq!(bound.resolve_ticker("EXC", None), Ok(e));
    assert_eq!(bound.resolve_ticker("CNHZ8", None), Ok(f));
}

/// ERRATA E-188: the name made for an instrument whose key another has is
/// no other instrument's key or name. One source keys an instrument
/// `127575@databento`, so Databento's CNHZ8 (127575, after EXC) is
/// `127575#ID`, and another keys one `127575#ID` as well: CNHZ8 is then
/// `127575#ID#`, and five instruments are five symbols of five ids.
#[test]
fn a_name_made_for_an_instrument_whose_key_another_has_is_no_other_instruments_key() {
    common::init();
    let days = business_days((2024, 1, 8), 6);
    let mut store = exc_store("names", &days);
    let named = |key: &str, ticker: &str| Security {
        key: key.into(),
        ticker: ticker.into(),
        from: days[0],
        to: None,
    };
    ingest_keyed(&mut store, "v2", &[named("127575@databento", "AT")], &[], &[], "v2", &reviewed_daily()).unwrap();
    let cnh = ingest_keyed(
        &mut store,
        "databento",
        &[named("127575", "CNHZ8")],
        &[future_terms("127575")],
        &contract_rows("127575", "CNH", &days[..3], days[2]),
        "databento",
        &reviewed_daily(),
    )
    .unwrap()
    .ids["127575"];
    let hash = format!("127575#{}", cnh);
    ingest_keyed(&mut store, "v4", &[named(&hash, "HASH")], &[], &[], "v4", &reviewed_daily()).unwrap();
    let svc = DataService::new(store);
    let client = DataClient::connect(abt::connect_data(&svc).unwrap()).unwrap();
    let bound = abt_kernel::kernel::bind(&hold_all(), &client).unwrap();
    let made = format!("{}#", hash);
    let mut names = bound.symbols.names().to_vec();
    names.sort();
    assert_eq!(names, ["127575", hash.as_str(), made.as_str(), "127575@databento", "E1"], "ids by symbol {:?}", bound.ids);
    let ids: BTreeSet<u64> = bound.ids.iter().copied().collect();
    assert_eq!(ids.len(), 5, "five registry ids: {:?}", bound.ids);
    let f = bound.symbols.get(&made).unwrap();
    assert_eq!(bound.ids[f as usize], cnh);
    assert_eq!(bound.contracts[&f].future_spec.as_ref().map(|s| s.root.as_str()), Some("CNH"));
    assert_eq!(bound.resolve_ticker("CNHZ8", None), Ok(f));
    assert_eq!(bound.resolve_ticker("HASH", None), Ok(bound.symbols.get(&hash).unwrap()));
}

#[test]
fn an_input_or_binding_names_a_security_by_id_or_by_ticker() {
    let ds = market();
    let p = hold_named("BBB");
    let k = abt_tests::loaded_kernel(&p, &ds, ExecConfig::frictionless());
    assert_eq!(k.parse_binding("E2").unwrap(), Value::Equity(ds.symbols.get("E2").unwrap()));
    assert_eq!(k.parse_binding("BBX").unwrap(), Value::Equity(ds.symbols.get("E2").unwrap()), "a ticker resolves as of the bundle date");
    assert_eq!(k.parse_binding("BBB").unwrap(), Value::Equity(ds.symbols.get("E3").unwrap()));
    assert!(k.parse_binding("ZZZ").is_err());
}
