//! The data layer's commands (D-10): `abt-data` is the layer's binary and
//! `abt data` the front's door to the same functions, over a store
//! directory (`--store DIR`, else `$ABT_STORE`, else `./abt-store`).
//!
//! ```text
//! abt-data serve   [--store DIR] [--socket PATH] [--config FILE] [--clock-rate R [--clock-origin T]] [--grace 'CAL=SECONDS;...']
//!                  [--record synthetic --session S --start T --end T [--symbols A,B] [--bar 1m] [--delay MS] [--seed N]]
//!                  [--record databento_live --session S --symbols ES.v.0,NQ.v.0 --end T [--start T] [--session-windows 'ROOT=HH:MM-HH:MM;...']
//!                   [--dataset D] [--schema ohlcv-1m] [--stype-in S] [--processing-delay S] [--addr HOST:PORT] [--key-env VAR]]
//! abt-data ingest  [--store DIR] --adapter norgate --from LAKE [--lists 'NAME=LABEL;...'] [--series 'TICKER=NAME;...'] [--tickers 'QQQ=ETF;...']
//!                  [--start DATE] [--end DATE] [--universe-start DATE] [--universe-end DATE] [--member-to first_out|last_day] [--values rounded|lake]
//!                  [--limit N] [--scheme S] [--exceptions FILE] [--source NAME] [--report FILE] [--attributes K=V,...]
//! abt-data ingest  [--store DIR] --adapter databento --from PATH|URL [--class future|equity] [--processing-delay S] [--roll volume|expiry|volume_return]
//!                  [--session-gap MIN] [--session-break HH:MM] [--session-windows 'ROOT=HH:MM-HH:MM[,HH:MM-HH:MM@DATE];...'] [--point-values 'ROOT=V;...'] [--point-value-series FILE] [--tick-sizes 'ROOT=V;...'] [--settlement 'ROOT=cash;...'] [--commission C] [--start DATE] [--end DATE]
//!                  [--dataset D --schema ohlcv-1m --symbols A,B --stype-in parent --key-env VAR] [--source NAME] [--report FILE] [--attributes K=V,...] [--dry-run]
//! abt-data ingest  [--store DIR] --adapter orats --from PATH|URL [--tickers SPY,SPX] [--terms 'SPX=european:cash:am;...'] [--multiplier 100]
//!                  [--snapshots true] [--start DATE] [--end DATE] [--token-env VAR] [--source NAME] [--report FILE] [--attributes K=V,...]
//! abt-data ingest  [--store DIR] --adapter bundle_v2 --from DIR --class C [--base CAL] [--attributes K=V,...]
//! abt-data ingest  [--store DIR] --adapter synthetic --class C [--base CAL] [--days N] [--start DATE] [--symbols A,B] [--seed N]
//! abt-data catalog [--store DIR] [--class C | --sources [--config FILE]]
//! abt-data resolve [--store DIR] --demand FILE|- [--config FILE] [--explain] [--dry-run] [--json]
//! abt-data query   [--store DIR] 'TEXT' [--view BINDING|VERSION] [--as-of-seq N] [--explain] [--parquet FILE]
//! abt-data stats   [--store DIR] [--relation R] [--json]
//! abt-data pin|unpin [--store DIR] VERSION | --binding B
//! abt-data gc      [--store DIR] [--disk-budget BYTES]
//! ```
//!
//! `norgate` reads the NDLake lake (D-7.7, `adapters::norgate`), ingested
//! under the source `norgate` with Norgate's `asset_id` as the key.
//! `databento` reads DBN or Parquet files, or the historical API at a URL
//! (`adapters::databento`): futures keyed by `instrument_id` and rolled into
//! continuous series, equities joined to the store's tickers.
//! `--point-values` gives a root's currency per point in place of its
//! definitions' size, and `--point-value-series` a root's by day, for one
//! quoted in another currency (ERRATA E-214); `--roll` names how a root's
//! series moves between its contracts (E-212); `--tick-sizes` gives a root's minimum price increment only
//! where a definition states none, and a definition's own tick is kept
//! (ERRATA E-182).
//! `orats` reads ORATS's strikes files, or its Data API at a URL
//! (`adapters::orats`): option contracts keyed by their OCC symbols, their
//! underlyings joined to the store's tickers.
//! `bundle_v2` reads a bundle of the first formulation (a directory with its
//! manifest, `adapters::bundle`) under the registry's schemas of `--class`
//! and ingests it through the adapter of keyed rows. `synthetic` is the
//! deterministic markets of `adapters::synthetic`, ingested the same way;
//! `--base` names the bars' calendar (the class's finest by default: `1d`
//! for equities, `1m` for futures). The versions carry the calendar of the
//! bars, `reviewed = complete` for a bundle whose tests passed and for the
//! generators' markets, the bundle's `version`, and what `--attributes`
//! states (a reviewer vouching for a directory, D-2.1).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::sync::Arc;

use crate::adapters::{bundle, market, synthetic};
use crate::catalog::{classes, render_class};
use crate::hot::residency;
use crate::query::{execute, explain, ResolvedView};
use crate::service::{listen, DataService};
use crate::Store;
use abt_wire::generated::abt::wire::{Atom, Constant, ConstantKind, Disjunction, Identity, Latest, Op, Point, Predicate, QueryForm, Scan, Section, Series, View};
use abt_wire::scalar::Time;
use arrow::array::RecordBatch;

struct Args {
    cmd: String,
    positional: Vec<String>,
    opts: BTreeMap<String, String>,
    flags: Vec<String>,
}

const FLAGS: [&str; 7] = ["json", "explain", "dry-run", "sources", "measure", "tails", "ticks"];

fn parse(args: &[String]) -> Args {
    let mut out = Args {
        cmd: args.first().cloned().unwrap_or_default(),
        positional: Vec::new(),
        opts: BTreeMap::new(),
        flags: Vec::new(),
    };
    let mut i = 1;
    while i < args.len() {
        let a = &args[i];
        if let Some(name) = a.strip_prefix("--") {
            if FLAGS.contains(&name) {
                out.flags.push(name.to_string());
            } else {
                let Some(v) = args.get(i + 1) else { fail(&format!("--{} takes a value", name)) };
                out.opts.insert(name.to_string(), v.clone());
                i += 1;
            }
        } else {
            out.positional.push(a.clone());
        }
        i += 1;
    }
    out
}

fn fail(m: &str) -> ! {
    eprintln!("{}", m);
    exit(2)
}

fn usage() -> ! {
    eprintln!(
        "usage:\n  abt data serve   [--store DIR] [--socket PATH] [--config FILE] [--profile workstation|dedicated] [--clock-rate R [--clock-origin T]] [--grace 'CAL=SECONDS;...'] [--record synthetic --session S --start T --end T [--symbols A,B] [--bar 1m] [--delay MS] [--seed N] | --record databento_live --session S --symbols ES.v.0,NQ.v.0 --end T [--start T] [--session-windows 'ROOT=HH:MM-HH:MM;...'] [--dataset D] [--schema ohlcv-1m] [--processing-delay S] [--addr HOST:PORT] [--key-env VAR]]   (a live session recorded while the service serves; abt run --mode live-sim --session S reads it)\n  abt data ingest  [--store DIR] --adapter norgate --from LAKE [--lists 'NAME=LABEL;...'] [--series 'TICKER=NAME;...'] [--tickers 'QQQ=ETF;...'] [--start DATE] [--end DATE] [--universe-start DATE] [--universe-end DATE] [--member-to first_out|last_day] [--values rounded|lake] [--limit N] [--scheme S] [--exceptions FILE] [--source NAME] [--report FILE] [--attributes K=V,...] [--measure]\n  abt data ingest  [--store DIR] --adapter databento --from PATH|URL [--class future|equity] [--processing-delay S] [--roll volume|expiry|volume_return] [--session-gap MIN] [--session-break HH:MM] [--session-windows 'ROOT=HH:MM-HH:MM[,HH:MM-HH:MM@DATE];...'] [--level bars|session] [--undefined refuse|drop] [--point-values 'ROOT=V;...'] [--point-value-series FILE] [--tick-sizes 'ROOT=V;...'] [--settlement 'ROOT=cash;...'] [--commission C] [--start DATE] [--end DATE] [--dataset D --schema ohlcv-1m --symbols A,B --stype-in parent --key-env VAR] [--source NAME] [--report FILE] [--attributes K=V,...] [--dry-run]   (--dry-run: the read, its notes and --report, and no store written)\n  abt data ingest  [--store DIR] --adapter orats --from PATH|URL [--tickers SPY,SPX] [--terms 'SPX=european:cash:am;...'] [--multiplier 100] [--snapshots true] [--start DATE] [--end DATE] [--token-env VAR] [--source NAME] [--report FILE] [--attributes K=V,...]   (the option class from ORATS strikes; the underlyings must be in the store)\n  abt data ingest  [--store DIR] --adapter bundle_v2 --from DIR --class CLASS [--base CAL] [--attributes K=V,...]\n  abt data ingest  [--store DIR] --adapter synthetic --class CLASS [--base CAL] [--days N] [--start DATE] [--symbols A,B,C] [--seed N] [--measure]   (--measure: every hot version's staging report as a JSON line: S2 counts, S3 bytes per structure, S4 checks, the milliseconds of S1 to S5)\n  abt data catalog [--store DIR] [--class CLASS | --sources [--config FILE]]\n  abt data resolve [--store DIR] --demand FILE|- [--config FILE] [--explain] [--dry-run] [--json]\n  abt data query   [--store DIR] 'REL [latest] [at T | over T0..T1] [for KEY,...] [where COL OP VALUE [and ...]] [r <= T]' [--view BINDING|VERSION] [--as-of-seq N] [--explain] [--ticks] [--parquet FILE]\n  abt data stats   [--store DIR] [--relation R] [--json] [--measure]   (--json: each version's record, its attributes included; a hot version's line carries its segment and append bytes, tail rows and journal records; --measure: ST-9's lines of each hot version from its files, bytes per row)
  abt data consolidate [--store DIR] RELATION [--tails]   (ST-8.7: the journaled appends folded into base segments under the same version id; --tails: the tails too, for a store staged and then served, E-173)\n  abt data pin|unpin [--store DIR] VERSION | --binding B\n  abt data gc      [--store DIR] [--disk-budget BYTES]\n\n  --store DIR   the store (default $ABT_STORE, else ./abt-store)\n  --config FILE the source catalog (D-7.1): the sources beside the store, their offers, prices and quotas, as JSON; without it the store is the only source\n  --demand FILE a demand (D-7.2) as JSON, `-` for standard input; --dry-run plans it and buys nothing, --explain prints the plan's steps, costs and notes\n  --parquet F   write a query's answer to F as Parquet (labels and text as strings) instead of printing it; a run's outputs are kernel.<run>.<relation>\n  --ticks       (query) a hot relation's price and quantity columns as exact decimals (Decimal128 at the finest scale, ST-10.4) instead of their f64 views\n  --roll R      (ingest --adapter databento) how a root's continuous series moves between its contracts: volume (the default: the contract that traded the most in the latest session the held one traded in, never one expiring before it), expiry (the nearest expiry that trades), or volume_return (E-212: the volume roll, but a held contract that printed fewer than 100 bars in that session hands over only to one that out-traded it in each of the three sessions before, and the series returns to a contract expiring before the one held once that one out-traded it in each of those three); both volume rolls key a root ROOT.v.0 and the versions' `roll` states which\n  --point-value-series FILE   (ingest --adapter databento) a root's currency per point by day, for a root quoted in another currency (E-214): lines ROOT,YYYY-MM-DD,VALUE, each value in force from its day until the root's next; a session's day takes the value in force on it and future.point_value states it; a day before a root's first line takes the root's of --point-values and is refused without one; the instrument's multiplier, which the simulator values a position by, is one number, the value of the root's last session\n  --tick-sizes 'ROOT=V;...'   (ingest --adapter databento) a root's minimum price increment where a contract's definition states none (E-182): the tick of its sessions' days and the contract's in future_spec; a definition's own tick is kept, where --point-values replaces the definitions' size; --report FILE counts each root's sessions by where their day's tick came from

  --profile P   the memory profile (ST-9.2): workstation (the default: two kernels at a time) or dedicated (four); the served store is prefaulted and locked best effort, the shortfall reported by stats"
    );
    exit(1)
}

fn store_dir(a: &Args) -> PathBuf {
    a.opts
        .get("store")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("ABT_STORE").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from("abt-store"))
}

fn open(a: &Args) -> Store {
    Store::open(&store_dir(a)).unwrap_or_else(|e| fail(&format!("{}: {}", store_dir(a).display(), e)))
}

/// The class and the bars' calendar an ingest of a market is asked for:
/// `--class C` (one the registry knows) and `--base CAL` (the class's
/// finest by default).
fn class_of(a: &Args) -> (String, String) {
    let class = a.opts.get("class").cloned().unwrap_or_else(|| fail("--class names the class (equity, future, option)"));
    let def = classes().into_iter().find(|k| k.name == class).unwrap_or_else(|| fail(&format!("no class `{}`", class)));
    let base = a
        .opts
        .get("base")
        .map(|b| b.trim_start_matches('@').to_string())
        .or_else(|| def.base.map(|(b, _)| b.to_string()))
        .unwrap_or_else(|| "1d".to_string());
    (class, base)
}

pub fn main(args: &[String]) {
    let a = parse(args);
    match a.cmd.as_str() {
        "serve" => {
            let started = std::time::Instant::now();
            let path = a.opts.get("socket").map(PathBuf::from).unwrap_or_else(|| abt_wire::transport::default_socket("data"));
            let (clock, grace) = live_clock(&a);
            let profile = a
                .opts
                .get("profile")
                .map(|p| residency::Profile::parse(p).unwrap_or_else(|| fail("--profile is workstation or dedicated (ST-9.2)")))
                .unwrap_or(residency::Profile::Workstation);
            let mut store = open(&a);
            // ST-8.8: the current hot versions opened (their journals
            // replayed, their tails rebuilt), prefaulted and locked best
            // effort (ST-9.1), before the socket is bound.
            store.set_residency(residency::Residency::with_profile(profile));
            let opened = store.prefault_current().unwrap_or_else(|e| fail(&format!("{}: {}", store_dir(&a).display(), e)));
            let (locked, shortfall, prefaulted) = store.residency().figures();
            let svc = DataService::with_clock(store, sources(&a), clock.clone(), grace);
            let recording = a.opts.get("record").map(|source| record(&a, &svc, source, clock));
            let handle = listen(&path, svc.clone()).unwrap_or_else(|e| fail(&format!("{}: {}", path.display(), e)));
            let millis = started.elapsed().as_millis() as u64;
            svc.set_restart_millis(millis);
            eprintln!(
                "serving {} on {} ({} profile, {} hot versions, {} bytes prefaulted, {} locked, {} refused, {} ms to serving)",
                store_dir(&a).display(),
                path.display(),
                profile.name(),
                opened,
                prefaulted,
                locked,
                shortfall,
                millis
            );
            if let Some(r) = recording {
                match r.join() {
                    Ok(Ok(state)) => eprintln!("the session recorded {} batches, {} rows", state.batches, state.rows),
                    Ok(Err(e)) => eprintln!("the session's feed failed: {}", e),
                    Err(_) => eprintln!("the session's recorder stopped"),
                }
            }
            let _ = handle.join();
        }
        "ingest" => {
            if let Some(v @ ("norgate" | "databento" | "orats")) = a.opts.get("adapter").map(String::as_str) {
                vendor_ingest(&a, v);
                return;
            }
            let (class, base) = class_of(&a);
            let sub_daily = synthetic::is_sub_daily(&base);
            let mut store = open(&a);
            let m = match a.opts.get("adapter").map(String::as_str) {
                Some("bundle_v2") => {
                    let from = a.opts.get("from").cloned().unwrap_or_else(|| fail("--from DIR names the bundle"));
                    let schemas = store.registry.schemas(None);
                    let (m, manifest) = bundle::load(Path::new(&from), &class, &schemas).unwrap_or_else(|e| fail(&e.to_string()));
                    eprintln!("bundle {}@{}{}", manifest.name, manifest.version, if m.unreviewed { ", its tests not passed: unreviewed" } else { "" });
                    m
                }
                Some("synthetic") => {
                    let (names, days, mut start, seed) = synthetic::defaults(sub_daily);
                    if let Some(d) = a.opts.get("start") {
                        start = civil_of(d);
                    }
                    let syms: Vec<String> = a
                        .opts
                        .get("symbols")
                        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
                        .unwrap_or_else(|| names.iter().map(|s| s.to_string()).collect());
                    let syms: Vec<&str> = syms.iter().map(String::as_str).collect();
                    let days: usize = a.opts.get("days").map(|d| d.parse().unwrap_or_else(|_| fail("--days takes a number"))).unwrap_or(days);
                    let seed: u64 = a.opts.get("seed").map(|d| d.parse().unwrap_or_else(|_| fail("--seed takes a number"))).unwrap_or(seed);
                    synthetic::market(&class, sub_daily, &syms, start, days, seed)
                }
                _ => fail("--adapter is norgate, databento, orats, bundle_v2 or synthetic"),
            };
            let extra = statements(&a);
            let attributes = market::attributes(&m, &base, &extra);
            market::ingest(&mut store, &m, &class, &attributes).unwrap_or_else(|e| fail(&e.to_string()));
            for (r, s, v) in store.registry.currents() {
                println!("{} {} {}", r, s, v);
            }
            print_staging_reports(&a);
        }
        "catalog" => {
            if a.flags.iter().any(|f| f == "sources") {
                print!("{}", sources(&a).catalog.render());
                return;
            }
            let store = open(&a);
            match a.opts.get("class") {
                Some(c) => match classes().into_iter().find(|k| k.name == c) {
                    Some(k) => print!("{}", render_class(&k)),
                    None => fail(&format!("no class `{}`", c)),
                },
                None => {
                    for s in store.registry.schemas(None) {
                        println!("{} ({})", s.name, s.class);
                    }
                }
            }
        }
        "resolve" => {
            let path = a.opts.get("demand").cloned().unwrap_or_else(|| usage());
            let text = if path == "-" {
                let mut t = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin(), &mut t).unwrap_or_else(|e| fail(&format!("standard input: {}", e)));
                t
            } else {
                std::fs::read_to_string(&path).unwrap_or_else(|e| fail(&format!("{}: {}", path, e)))
            };
            // A need without `optional` is required, as a FlatBuffers reader
            // takes the field's absence (E-72).
            let mut value: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| fail(&format!("{}: not a demand: {}", path, e)));
            if let Some(needs) = value.get_mut("needs").and_then(|n| n.as_array_mut()) {
                for need in needs.iter_mut().filter_map(|n| n.as_object_mut()) {
                    need.entry("optional").or_insert(serde_json::Value::Bool(false));
                }
            }
            let demand: abt_wire::generated::abt::wire::Demand = serde_json::from_value(value).unwrap_or_else(|e| fail(&format!("{}: not a demand: {}", path, e)));
            let dry_run = a.flags.iter().any(|f| f == "dry-run");
            let svc = DataService::with_sources(open(&a), sources(&a));
            let r = svc.resolve(&demand, dry_run).unwrap_or_else(|e| {
                eprintln!("{}", e);
                exit(1)
            });
            if a.flags.iter().any(|f| f == "json") {
                let out = serde_json::json!({ "binding": r.binding, "plan": r.plan, "over_budget": r.over_budget, "notes": r.notes });
                println!("{}", out);
                return;
            }
            if a.flags.iter().any(|f| f == "explain") || dry_run {
                for step in r.plan.steps.iter().flatten() {
                    let c = step.cost.as_deref();
                    println!(
                        "need {}: {} from {} {} over {}..{}: money {:.2}, {:.1} s, {} bytes, {} requests",
                        step.need,
                        step.relation,
                        step.source,
                        step.version.as_deref().map(|v| format!("at {}", &v[..12.min(v.len())])).unwrap_or_else(|| "to buy".into()),
                        step.from.map(|t| Time(t).iso()).unwrap_or_else(|| "-".into()),
                        step.to.map(|t| Time(t).iso()).unwrap_or_else(|| "-".into()),
                        c.map_or(0.0, |c| c.money),
                        c.map_or(0.0, |c| c.seconds),
                        c.map_or(0, |c| c.bytes),
                        c.map_or(0, |c| c.requests)
                    );
                }
                if let Some(c) = r.plan.cost.as_deref() {
                    println!("cost: money {:.2}, {:.1} s, {} bytes, {} requests", c.money, c.seconds, c.bytes, c.requests);
                }
                if let Some(o) = &r.over_budget {
                    let c = o.cost.as_deref();
                    println!(
                        "over budget: the cheapest plan covering every span costs money {:.2}, {} bytes, {} requests",
                        c.map_or(0.0, |c| c.money),
                        c.map_or(0, |c| c.bytes),
                        c.map_or(0, |c| c.requests)
                    );
                }
                for n in &r.notes {
                    println!("note: {}", n);
                }
            }
            match &r.binding.id {
                Some(id) => println!("binding {}", id),
                None => println!("binding not recorded (a dry run)"),
            }
            for p in r.binding.pairs.iter().flatten() {
                println!("  {} {}", p.relation, p.version);
            }
        }
        "stats" => {
            let store = open(&a);
            let measure = a.flags.iter().any(|f| f == "measure");
            let current: std::collections::BTreeSet<String> = store.registry.currents().into_iter().map(|(_, _, v)| v).collect();
            for v in store.registry.versions().filter(|v| a.opts.get("relation").is_none_or(|r| *r == v.relation)) {
                let hot = store.hot_figures(&v.version);
                if a.flags.iter().any(|f| f == "json") {
                    let mut j = serde_json::json!({ "version": v, "current": current.contains(&v.version) });
                    if let Some(h) = hot {
                        j["hot"] = serde_json::json!({ "segment_bytes": h.segment_bytes, "append_bytes": h.append_bytes, "tail_rows": h.tail_rows, "journal_records": h.journal_records, "generation": h.generation });
                    }
                    if measure {
                        if let Some(m) = store.measure(&v.version).unwrap_or_else(|e| fail(&e.to_string())) {
                            j["measure"] = serde_json::json!(m);
                        }
                    }
                    println!("{}", j);
                    continue;
                }
                println!(
                    "{} {} {} rows {} {}..{}{}{}",
                    v.relation,
                    v.source,
                    &v.version[..16],
                    v.rows,
                    v.from.map(|t| Time(t).iso()).unwrap_or_default(),
                    v.to.map(|t| Time(t).iso()).unwrap_or_default(),
                    if current.contains(&v.version) { " current" } else { "" },
                    hot.map(|h| format!(
                        " hot {} B segments, {} B appends, {} tail rows, {} journal records",
                        h.segment_bytes, h.append_bytes, h.tail_rows, h.journal_records
                    ))
                    .unwrap_or_default()
                );
                // --measure: ST-9's lines of a hot version from its files
                // (ST-7.4, G-ST2's harness), bytes per row of each.
                if measure {
                    if let Some(m) = store.measure(&v.version).unwrap_or_else(|e| fail(&e.to_string())) {
                        let total: u64 = m.iter().map(|x| x.bytes).sum();
                        for x in &m {
                            let per_row = if x.rows > 0 { x.bytes as f64 / x.rows as f64 } else { 0.0 };
                            println!("  {:<52} {:>14} B {:>12} rows {:>9} blocks {:>9.3} B/row", x.structure, x.bytes, x.rows, x.blocks, per_row);
                        }
                        println!(
                            "  {:<52} {:>14} B {:>12} rows {:>22.3} B/row",
                            "total",
                            total,
                            v.rows,
                            if v.rows > 0 { total as f64 / v.rows as f64 } else { 0.0 }
                        );
                    }
                }
            }
        }
        "consolidate" => {
            let mut store = open(&a);
            let relation = a.positional.first().cloned().unwrap_or_else(|| fail("consolidate takes the relation"));
            // `--tails` (E-173): the tails folded too, for a store that is
            // staged and then served.
            let tails = a.flags.iter().any(|f| f == "tails");
            let done = if tails { store.consolidate_with_tails(&relation) } else { store.consolidate(&relation) };
            match done.unwrap_or_else(|e| fail(&e.to_string())) {
                Some((version, done)) => println!(
                    "{} {} folded {} blocks, {} rows into {} segments (generation {}){}",
                    relation,
                    version,
                    done.folded_blocks,
                    done.folded_rows,
                    done.segments_written,
                    done.manifest.generation,
                    if tails { ", the tails with them" } else { "" }
                ),
                None => println!("{}: nothing {}to fold", relation, if tails { "" } else { "sealed " }),
            }
        }
        "query" => {
            let store = open(&a);
            let text = a.positional.first().cloned().unwrap_or_else(|| usage());
            let (form, r_max) = parse_query(&store, &text).unwrap_or_else(|e| fail(&e));
            let mut view = View {
                versions: None,
                binding: None,
                as_of_seq: a.opts.get("as-of-seq").map(|s| s.parse().unwrap_or_else(|_| fail("--as-of-seq takes a number"))),
            };
            if let Some(v) = a.opts.get("view") {
                if store.registry.binding(v).is_some() {
                    view.binding = Some(v.clone());
                } else {
                    let rel = store
                        .registry
                        .version(v)
                        .map(|r| r.relation.clone())
                        .unwrap_or_else(|| fail(&format!("{} is neither a binding nor a version", v)));
                    view.versions = Some(vec![abt_wire::generated::abt::wire::VersionRef { relation: rel, version: v.clone() }]);
                }
            }
            // The typed request first (D-4.5).
            println!(
                "{}",
                serde_json::to_string(&serde_json::json!({"view": view, "form": form, "receipt_filter": {"r_max": r_max}})).unwrap_or_default()
            );
            let resolved = ResolvedView::of(&store, Some(&view)).unwrap_or_else(|e| fail(&e.to_string()));
            if a.flags.iter().any(|f| f == "explain") {
                let e = explain(&store, &resolved, &form).unwrap_or_else(|e| fail(&e.to_string()));
                println!("rows {} bytes {} partitions {} unresolved {}", e.rows, e.bytes, e.partitions, e.unresolved);
                return;
            }
            let (schema, batches) = execute(&store, &resolved, &form, r_max, false, a.flags.iter().any(|f| f == "ticks")).unwrap_or_else(|e| fail(&e.to_string()));
            match a.opts.get("parquet") {
                Some(path) => {
                    let rows = write_parquet(Path::new(path), schema, &batches).unwrap_or_else(|e| fail(&format!("--parquet {}: {}", path, e)));
                    println!("{} rows to {}", rows, path);
                }
                None => print!("{}", render(&batches)),
            }
        }
        "pin" | "unpin" => {
            let mut store = open(&a);
            let (versions, by): (Vec<String>, String) = match (a.positional.first(), a.opts.get("binding")) {
                (Some(v), _) => (vec![v.clone()], "manual".into()),
                (None, Some(b)) => (
                    store
                        .registry
                        .binding(b)
                        .unwrap_or_else(|| fail(&format!("no binding {}", b)))
                        .pairs
                        .unwrap_or_default()
                        .into_iter()
                        .map(|p| p.version)
                        .collect(),
                    format!("binding:{}", b),
                ),
                _ => usage(),
            };
            for v in versions {
                let r = if a.cmd == "pin" { store.pin(&v, &by) } else { store.unpin(&v, &by) };
                r.unwrap_or_else(|e| fail(&e.to_string()));
            }
        }
        "gc" => {
            let mut store = open(&a);
            let budget: u64 = a
                .opts
                .get("disk-budget")
                .map(|s| s.parse().unwrap_or_else(|_| fail("--disk-budget takes a number of bytes")))
                .unwrap_or(200 << 30);
            for v in store.gc(budget).unwrap_or_else(|e| fail(&e.to_string())) {
                println!("evicted {}", v);
            }
        }
        _ => usage(),
    }
}

/// An answer as a Parquet file, for the tools that read one (the parity
/// scripts, pandas): a label column as its text, a bytes column whose
/// values are all text as text. Returns the rows written.
fn write_parquet(path: &Path, schema: arrow::datatypes::SchemaRef, batches: &[RecordBatch]) -> Result<usize, String> {
    use arrow::array::{Array, AsArray};
    use arrow::datatypes::{DataType, Field, Schema};
    let is_text = |i: usize| batches.iter().all(|b| b.column(i).as_binary::<i32>().iter().all(|v| v.is_none_or(|v| std::str::from_utf8(v).is_ok())));
    let fields: Vec<Field> = schema
        .fields()
        .iter()
        .enumerate()
        .map(|(i, f)| match f.data_type() {
            DataType::Dictionary(_, v) if **v == DataType::Utf8 => Field::new(f.name(), DataType::Utf8, true),
            DataType::Binary if is_text(i) => Field::new(f.name(), DataType::Utf8, true),
            _ => f.as_ref().clone(),
        })
        .collect();
    let schema = Arc::new(Schema::new(fields));
    let file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    let mut w = parquet::arrow::ArrowWriter::try_new(file, schema.clone(), None).map_err(|e| e.to_string())?;
    let mut rows = 0;
    for b in batches {
        let cols: Vec<arrow::array::ArrayRef> = b
            .columns()
            .iter()
            .zip(schema.fields())
            .map(|(c, f)| match (c.data_type(), f.data_type()) {
                (DataType::Binary, DataType::Utf8) => {
                    let b = c.as_binary::<i32>();
                    let s: Vec<Option<&str>> = (0..b.len()).map(|i| (!b.is_null(i)).then(|| std::str::from_utf8(b.value(i)).unwrap_or_default())).collect();
                    Ok(Arc::new(arrow::array::StringArray::from(s)) as arrow::array::ArrayRef)
                }
                (from, to) if from != to => arrow::compute::cast(c, to).map_err(|e| e.to_string()),
                _ => Ok(c.clone()),
            })
            .collect::<Result<_, String>>()?;
        let b = RecordBatch::try_new(schema.clone(), cols).map_err(|e| e.to_string())?;
        rows += b.num_rows();
        w.write(&b).map_err(|e| e.to_string())?;
    }
    w.close().map_err(|e| e.to_string())?;
    Ok(rows)
}

/// A table as text: its columns, then a line per row.
fn render(batches: &[RecordBatch]) -> String {
    let mut out = String::new();
    let opts = arrow::util::display::FormatOptions::default().with_null("");
    for (i, b) in batches.iter().enumerate() {
        if i == 0 {
            out.push_str(&b.schema().fields().iter().map(|f| f.name().clone()).collect::<Vec<_>>().join(" | "));
            out.push('\n');
        }
        let cols: Vec<arrow::array::ArrayRef> = b
            .columns()
            .iter()
            .map(|c| match c.data_type() {
                arrow::datatypes::DataType::Timestamp(_, _) => {
                    let t = c.as_any().downcast_ref::<arrow::array::TimestampNanosecondArray>();
                    let s: Vec<Option<String>> = (0..c.len()).map(|k| t.filter(|t| !arrow::array::Array::is_null(*t, k)).map(|t| Time(t.value(k)).iso())).collect();
                    Arc::new(arrow::array::StringArray::from(s)) as arrow::array::ArrayRef
                }
                // Bytes that are text (a run's JSON, a decision) print as text.
                arrow::datatypes::DataType::Binary => {
                    let b = c.as_any().downcast_ref::<arrow::array::BinaryArray>().expect("a binary column");
                    let s: Vec<Option<String>> = (0..c.len())
                        .map(|k| {
                            (!arrow::array::Array::is_null(b, k)).then(|| match std::str::from_utf8(b.value(k)) {
                                Ok(text) => text.to_string(),
                                Err(_) => b.value(k).iter().map(|x| format!("{:02x}", x)).collect(),
                            })
                        })
                        .collect();
                    Arc::new(arrow::array::StringArray::from(s)) as arrow::array::ArrayRef
                }
                _ => c.clone(),
            })
            .collect();
        let fmts: Vec<_> = cols
            .iter()
            .map(|c| arrow::util::display::ArrayFormatter::try_new(c.as_ref(), &opts))
            .collect::<Result<_, _>>()
            .unwrap_or_default();
        for r in 0..b.num_rows() {
            out.push_str(&fmts.iter().map(|f| f.value(r).to_string()).collect::<Vec<_>>().join(" | "));
            out.push('\n');
        }
    }
    out
}

fn time(s: &str) -> Result<i64, String> {
    Time::parse_iso(s.trim()).map(|t| t.0).ok_or_else(|| format!("`{}` is not a time (YYYY-MM-DD[THH:MM[:SS]])", s))
}

/// An instrument key (a vendor key the registry holds) as its id. A key
/// several instruments share is the lowest id's, as a run names it; the
/// others are addressed by the names a run gives them (ERRATA E-188):
/// `KEY@VENDOR`, that vendor's key, and `KEY#ID` (with any `#` after it).
fn key_id(store: &Store, key: &str) -> Result<u64, String> {
    let ins = crate::adapter::instruments(store).map_err(|e| e.to_string())?;
    if let Some(i) = ins.iter().find(|i| i.key == key) {
        return Ok(i.id);
    }
    if let Some((k, vendor)) = key.rsplit_once('@') {
        if let Some(&id) = crate::adapter::known_ids(store, vendor).map_err(|e| e.to_string())?.get(k) {
            return Ok(id);
        }
    }
    if let Some((k, id)) = key.trim_end_matches('#').rsplit_once('#') {
        if let Some(i) = id.parse::<u64>().ok().and_then(|id| ins.iter().find(|i| i.id == id && i.key == k)) {
            return Ok(i.id);
        }
    }
    Err(format!("`{}` is no instrument key of the store", key))
}

/// The text form of a query (D-4.5): a relation, then clauses.
fn parse_query(store: &Store, text: &str) -> Result<(QueryForm, Option<i64>), String> {
    let mut words = text.split_whitespace().peekable();
    let rel_word = words.next().ok_or("an empty query")?;
    let relation = rel_word.split('(').next().unwrap_or(rel_word).to_string();
    let schema = store.schema(&relation).map_err(|e| e.to_string())?;
    let (mut latest, mut at, mut over, mut keys, mut atoms, mut r_max) = (false, None, None, Vec::new(), Vec::new(), None);
    while let Some(w) = words.next() {
        match w {
            "latest" => latest = true,
            "at" => at = Some(time(words.next().ok_or("`at` takes a time")?)?),
            "over" => {
                let span = words.next().ok_or("`over` takes T0..T1")?;
                let (a, b) = span.split_once("..").ok_or("`over` takes T0..T1")?;
                over = Some((time(a)?, time(b)?));
            }
            "for" => {
                let list = words.next().ok_or("`for` takes keys")?;
                for k in list.trim_matches(|c| c == '(' || c == ')').split(',').filter(|k| !k.is_empty()) {
                    keys.push(key_id(store, k.trim())?);
                }
            }
            "where" | "and" => {
                let col = words.next().ok_or("`where` takes COL OP VALUE")?;
                let op = words.next().ok_or("`where` takes COL OP VALUE")?;
                let val = words.next().ok_or("`where` takes COL OP VALUE")?;
                let spec = schema.columns.iter().find(|c| c.name == col).ok_or(format!("`{}` has no column `{}`", relation, col))?;
                let op = match op {
                    "=" => Op::Eq,
                    "!=" => Op::Ne,
                    "<" => Op::Lt,
                    "<=" => Op::Le,
                    ">" => Op::Gt,
                    ">=" => Op::Ge,
                    o => return Err(format!("`{}` is not an operator (= != < <= > >=)", o)),
                };
                let c = match spec.ty {
                    abt_wire::generated::abt::wire::ColumnType::Label => Constant {
                        kind: ConstantKind::Label,
                        num: 0.0,
                        int: 0,
                        text: Some(val.trim_matches('"').to_string()),
                    },
                    abt_wire::generated::abt::wire::ColumnType::Time => Constant {
                        kind: ConstantKind::Time,
                        num: 0.0,
                        int: time(val)?,
                        text: None,
                    },
                    abt_wire::generated::abt::wire::ColumnType::Entity => Constant {
                        kind: ConstantKind::Entity,
                        num: 0.0,
                        int: key_id(store, val)? as i64,
                        text: None,
                    },
                    _ => Constant {
                        kind: ConstantKind::Num,
                        num: val.parse().map_err(|_| format!("`{}` is not a number", val))?,
                        int: 0,
                        text: None,
                    },
                };
                atoms.push(Atom {
                    column: col.to_string(),
                    op,
                    values: Some(vec![c]),
                });
            }
            "r" => {
                if words.next() != Some("<=") {
                    return Err("the receipt filter is `r <= T`".into());
                }
                r_max = Some(time(words.next().ok_or("`r <=` takes a time")?)?);
            }
            other => return Err(format!("`{}` is not a clause (latest, at, over, for, where, and, r <=)", other)),
        }
    }
    let ident = |k: u64| {
        Box::new(Identity {
            values: vec![Constant {
                kind: ConstantKind::Entity,
                num: 0.0,
                int: k as i64,
                text: None,
            }],
        })
    };
    // A `where` beside a key is a scan of that key's rows: the keyed forms
    // carry no predicate, and dropped it without a word (E-209).
    if !atoms.is_empty() {
        if latest {
            return Err("`latest` takes no `where`: it answers the last row of a key, whatever its values".into());
        }
        if let [k] = keys.as_slice() {
            let entity = schema
                .columns
                .iter()
                .find(|c| matches!(c.ty, abt_wire::generated::abt::wire::ColumnType::Entity))
                .ok_or(format!("`{}` has no instrument column: `for` takes no `where` on it", relation))?;
            atoms.insert(
                0,
                Atom {
                    column: entity.name.clone(),
                    op: Op::Eq,
                    values: Some(vec![Constant {
                        kind: ConstantKind::Entity,
                        num: 0.0,
                        int: *k as i64,
                        text: None,
                    }]),
                },
            );
            keys.clear();
        }
    }
    let predicate = (!atoms.is_empty()).then(|| {
        Box::new(Predicate {
            all: Some(atoms.into_iter().map(|a| Disjunction { atoms: vec![a] }).collect()),
        })
    });
    let form = match (latest, at, over, keys.as_slice()) {
        (true, Some(t), None, [k]) => QueryForm::Latest(Box::new(Latest {
            relation,
            identity: Some(ident(*k)),
            t_max: t,
        })),
        (true, Some(t), None, []) => QueryForm::Latest(Box::new(Latest { relation, identity: None, t_max: t })),
        (false, Some(t), None, [k]) => QueryForm::Point(Box::new(Point {
            relation,
            identity: Some(ident(*k)),
            t,
        })),
        (false, Some(t), None, []) if predicate.is_none() => QueryForm::Section(Box::new(Section { relation, t })),
        (false, Some(t), None, []) => QueryForm::Scan(Box::new(Scan {
            relation,
            t0: t,
            t1: t,
            predicate,
            columns: None,
        })),
        (false, None, Some((t0, t1)), [k]) => QueryForm::Series(Box::new(Series {
            relation,
            identity: Some(ident(*k)),
            t0,
            t1,
        })),
        (false, None, Some((t0, t1)), []) => QueryForm::Scan(Box::new(Scan {
            relation,
            t0,
            t1,
            predicate,
            columns: None,
        })),
        (false, None, None, []) => QueryForm::Scan(Box::new(Scan {
            relation,
            t0: i64::MIN,
            t1: i64::MAX,
            predicate,
            columns: None,
        })),
        _ => return Err("one of: `at T` with at most one key, `latest at T`, `over T0..T1` with at most one key, or none".into()),
    };
    Ok((form, r_max))
}

/// The clock of the service's live streams: the wall clock, or with
/// `--clock-rate R` one running R times as fast from `--clock-origin T`
/// (default: one bar before the recorded session's start), a rehearsal's;
/// and the calendars' graces, `--grace 'base=0.25;days=0'` in seconds.
fn live_clock(a: &Args) -> (Arc<dyn crate::live::Clock>, BTreeMap<String, i64>) {
    let mut grace = BTreeMap::new();
    for kv in a.opts.get("grace").map(|s| s.split(';').map(str::to_string).collect::<Vec<_>>()).unwrap_or_default() {
        if kv.trim().is_empty() {
            continue;
        }
        let (k, v) = kv.split_once('=').unwrap_or_else(|| fail("--grace takes CALENDAR=SECONDS[;CALENDAR=SECONDS...]"));
        let secs: f64 = v.trim().parse().unwrap_or_else(|_| fail(&format!("--grace: `{}` is not a number of seconds", v)));
        grace.insert(k.trim().to_string(), (secs * 1e9).round() as i64);
    }
    let Some(rate) = a.opts.get("clock-rate") else {
        return (Arc::new(crate::live::WallClock), grace);
    };
    let rate: f64 = rate.parse().ok().filter(|r: &f64| *r > 0.0).unwrap_or_else(|| fail("--clock-rate takes a positive number"));
    let origin = match a.opts.get("clock-origin").or(a.opts.get("start")) {
        Some(t) => parse_time(t) - bar_of(a) * 2,
        None => fail("--clock-rate starts the clock at --clock-origin T (or two bars before --start)"),
    };
    (Arc::new(crate::live::ScaledClock::new(origin, rate)), grace)
}

fn parse_time(t: &str) -> i64 {
    abt_wire::scalar::parse_timestamp(t).unwrap_or_else(|| fail(&format!("`{}` is not a date or a time", t)))
}

/// `YYYY-MM-DD` as a civil date.
fn civil_of(d: &str) -> (i64, u32, u32) {
    let days = parse_time(d).div_euclid(abt_wire::scalar::NANOS_PER_DAY);
    abt_wire::scalar::civil_from_days(days)
}

/// The bar a recorded session plans (`--bar 1m`).
fn bar_of(a: &Args) -> i64 {
    let bar = a.opts.get("bar").map(String::as_str).unwrap_or("1m");
    crate::resolver::calendar_nanos(bar).unwrap_or_else(|| fail(&format!("--bar: `{}` is not a bar (1m, 5m, 1h)", bar)))
}

/// `abt data serve --record synthetic --session S --symbols A,B --start T
/// --end T [--bar 1m] [--delay MS] [--seed N]`: a rehearsal session (D-5.4)
/// of the synthetic feed's bars of `--symbols` at every bar from `--start`
/// to `--end`, each arriving `--delay` milliseconds after its close (50 by
/// default), recorded while the service serves. A vendor's live feed is
/// recorded through the data layer's `DataService::record` with its
/// adapter's subscription (ERRATA E-69).
fn record(a: &Args, svc: &Arc<DataService>, source: &str, clock: Arc<dyn crate::live::Clock>) -> crate::live::Recording {
    match source {
        "synthetic" => {}
        "databento_live" => return record_databento(a, svc),
        _ => fail(&format!("--record {}: the sources recorded are `synthetic` and `databento_live`", source)),
    }
    let session = a.opts.get("session").cloned().unwrap_or_else(|| fail("--record names its session with --session S"));
    let (start, end) = (
        parse_time(a.opts.get("start").map(String::as_str).unwrap_or_else(|| fail("--record needs --start T"))),
        parse_time(a.opts.get("end").map(String::as_str).unwrap_or_else(|| fail("--record needs --end T"))),
    );
    let bar = bar_of(a);
    let labels: Vec<i64> = (0..).map(|k| start + k * bar).take_while(|t| *t <= end).collect();
    let symbols: Vec<String> = a
        .opts
        .get("symbols")
        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect())
        .unwrap_or_else(|| vec!["AAA".into(), "BBB".into()]);
    let syms: Vec<&str> = symbols.iter().map(String::as_str).collect();
    let delay = a.opts.get("delay").map(|d| d.parse::<f64>().unwrap_or_else(|_| fail("--delay takes milliseconds"))).unwrap_or(50.0);
    let seed = a.opts.get("seed").map(|d| d.parse().unwrap_or_else(|_| fail("--seed takes a number"))).unwrap_or(7);
    let feed = crate::live::SyntheticFeed::new(clock, &syms, labels.clone(), (delay * 1e6).round() as i64, seed);
    let prelude = feed.prelude().unwrap_or_else(|e| fail(&e.to_string()));
    svc.open_session(&session, "synthetic", &prelude, &labels).unwrap_or_else(|e| fail(&e.to_string()));
    eprintln!("recording session `{}`: {} bars of {} from {}", session, labels.len(), symbols.join(", "), Time(start).iso());
    svc.record(&session, "synthetic", Box::new(feed))
}

/// `abt data serve --record databento_live --session S --symbols ES.v.0,NQ.v.0
/// --end T [--start T] [--dataset GLBX.MDP3] [--schema ohlcv-1m] [--stype-in
/// continuous] [--session-windows 'ES=09:30-16:00;...'] [--processing-delay S]
/// [--addr HOST:PORT] [--key-env VAR]`: Databento's live gateway recorded into
/// the store while the service serves (ERRATA E-69, E-187). The key is read
/// from `$DATABENTO_API_KEY` (or `--key-env`) and never printed. `--start`
/// asks the gateway to replay from that instant (its intraday replay, the
/// last 24 hours); without it the session is live from its subscription.
/// The session plans the base bars closing after the start and by `--end`,
/// and of those, where roots are named in `--session-windows`, the bars that
/// lie in some named root's window; the feed ends at `--end`. A root named
/// in `--session-windows` keeps its bars inside its day's window, as its
/// ingest does (E-176); its symbols are continuous (`ES.v.0`) and their
/// rows are keyed so, with `continuous` naming each bar's contract.
fn record_databento(a: &Args, svc: &Arc<DataService>) -> crate::live::Recording {
    use crate::adapters::databento::{window_at, Databento, DAY};
    use crate::adapters::databento_live::{root_of, Gateway, LiveFeed};
    let opt = |k: &str| a.opts.get(k).map(String::as_str);
    let session = opt("session").unwrap_or_else(|| fail("--record names its session with --session S")).to_string();
    let symbols: Vec<String> = opt("symbols")
        .unwrap_or_else(|| fail("--record databento_live names its --symbols (ES.v.0,NQ.v.0)"))
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let end = parse_time(opt("end").unwrap_or_else(|| fail("--record needs --end T")));
    let start = opt("start").map(parse_time);
    let continuous = symbols.iter().all(|s| s.split('.').count() == 3);
    let gateway = Gateway {
        addr: opt("addr").unwrap_or("").to_string(),
        dataset: opt("dataset").unwrap_or("GLBX.MDP3").to_string(),
        schema: opt("schema").unwrap_or("ohlcv-1m").to_string(),
        stype_in: opt("stype-in").unwrap_or(if continuous { "continuous" } else { "raw_symbol" }).to_string(),
        symbols: symbols.clone(),
        start,
        key_env: opt("key-env").unwrap_or("").to_string(),
        ..Gateway::default()
    };
    let windows = opt("session-windows")
        .map(|v| Databento::session_windows(v).unwrap_or_else(|e| fail(&e.to_string())))
        .unwrap_or_default();
    let delay = opt("processing-delay")
        .map(|d| (d.parse::<f64>().unwrap_or_else(|_| fail("--processing-delay takes seconds")) * 1e9).round() as i64)
        .unwrap_or(0);
    let bar = crate::resolver::calendar_nanos(gateway.schema.trim_start_matches("ohlcv-")).unwrap_or_else(|| fail(&format!("--schema {}: not a bar schema", gateway.schema)));
    let now = crate::live::Clock::now(&crate::live::WallClock);
    let from = start.unwrap_or(now).div_euclid(bar) * bar;
    if end <= from {
        fail(&format!("--end {} is not after the session's start {}", Time(end).iso(), Time(from).iso()));
    }
    let labels: Vec<i64> = (1..)
        .map(|k| from + k * bar)
        .take_while(|t| *t <= end)
        .filter(|&t| windows.is_empty() || windows.values().any(|w| window_at(w, t - bar).is_some_and(|(o, c)| o <= t - bar && t <= c)))
        .collect();
    let live = gateway.connect().unwrap_or_else(|e| fail(&e.to_string()));
    let mut prelude = live.rows("future", &[], delay).unwrap_or_else(|e| fail(&e.to_string()));
    prelude.securities = symbols
        .iter()
        .map(|s| crate::adapter::Security {
            key: s.clone(),
            ticker: root_of(s).to_string(),
            from: from - DAY,
            to: None,
        })
        .collect();
    prelude.terms = symbols
        .iter()
        .map(|s| crate::adapter::Terms {
            key: s.clone(),
            class: "future".into(),
            multiplier: None,
            commission_per_contract: None,
        })
        .collect();
    // What a demand binds the session's versions by, as an ingest of the same
    // bars states it: the calendar, and the roll a continuous symbol names.
    let mut stated: BTreeMap<String, String> = BTreeMap::new();
    stated.insert("calendar".into(), gateway.schema.trim_start_matches("ohlcv-").to_string());
    let rolls: std::collections::BTreeSet<&str> = symbols.iter().filter_map(|s| s.split('.').nth(1)).collect();
    if continuous && rolls.len() == 1 {
        match rolls.iter().next().copied() {
            Some("v") => stated.insert("roll".into(), "volume".into()),
            Some("c") => stated.insert("roll".into(), "expiry".into()),
            _ => None,
        };
    }
    prelude.attributes.extend(stated.clone());
    svc.open_session(&session, "databento", &prelude, &labels).unwrap_or_else(|e| fail(&e.to_string()));
    eprintln!(
        "recording session `{}` (gateway session {}): {} planned bars of {} from {} to {}{}",
        session,
        live.session_id,
        labels.len(),
        symbols.join(", "),
        Time(from).iso(),
        Time(end).iso(),
        if windows.is_empty() {
            String::new()
        } else {
            format!(", {} roots in their windows", windows.len())
        }
    );
    let feed = LiveFeed::new(live, "future", delay).until(end).windows(windows).stated(stated);
    svc.record(&session, "databento", Box::new(feed))
}

/// `--measure` (ST-7.4, G-ST2's harness): what staging counted, wrote,
/// verified and timed for every hot version this ingest built, one JSON
/// line each (`staging::Report`: the counts of S2, the bytes of S3 per
/// structure, the checks of S4, the milliseconds of S1 to S5).
fn print_staging_reports(a: &Args) {
    if !a.flags.iter().any(|f| f == "measure") {
        return;
    }
    for r in crate::staging::reports() {
        println!("{}", serde_json::to_string(&r).unwrap_or_default());
    }
}

/// A reviewer's statements of the versions an ingest writes: `--attributes
/// reviewed=complete,receipt=recorded`.
fn statements(a: &Args) -> BTreeMap<String, String> {
    let mut extra = BTreeMap::new();
    for kv in a.opts.get("attributes").map(|s| s.split(',').map(str::to_string).collect::<Vec<_>>()).unwrap_or_default() {
        let (k, v) = kv.split_once('=').unwrap_or_else(|| fail("--attributes takes KEY=VALUE[,KEY=VALUE...]"));
        extra.insert(k.trim().to_string(), v.trim().to_string());
    }
    extra
}

/// `abt data ingest --adapter norgate|databento|orats --from LOCATOR`: what a
/// vendor's adapter reads (D-7.7), ingested under its source (`--source`,
/// the adapter's name by default) with the vendor's keys; `--report FILE`
/// writes what the read did as JSON.
fn vendor_ingest(a: &Args, adapter: &str) {
    let from = a.opts.get("from").cloned().unwrap_or_else(|| fail("--from LOCATOR names what the adapter reads"));
    let source = a.opts.get("source").cloned().unwrap_or_else(|| adapter.to_string());
    let (got, vendor, report) = match adapter {
        "norgate" => {
            let mut settings = BTreeMap::new();
            settings.insert("lake".to_string(), from);
            for (opt, key) in [
                ("lists", "lists"),
                ("series", "series"),
                ("tickers", "tickers"),
                ("start", "from"),
                ("end", "to"),
                ("universe-start", "universe_from"),
                ("universe-end", "universe_to"),
                ("member-to", "member_to"),
                ("values", "values"),
                ("limit", "limit"),
                ("scheme", "scheme"),
                ("exceptions", "exceptions"),
            ] {
                if let Some(v) = a.opts.get(opt) {
                    settings.insert(key.to_string(), v.clone());
                }
            }
            let n = crate::adapters::norgate::Norgate::from_settings(&settings).unwrap_or_else(|e| fail(&e.to_string()));
            let (got, r) = n.read().unwrap_or_else(|e| fail(&e.to_string()));
            eprintln!(
                "norgate: {} assets, {} bars from {} to {}; {} splits, {} dividends, {} delistings, {} membership intervals, {} reviewed exceptions",
                r.universe_assets,
                r.rows_out,
                r.first_day.as_deref().unwrap_or("-"),
                r.last_day.as_deref().unwrap_or("-"),
                r.splits,
                r.dividends,
                r.delisting_reasons.values().sum::<usize>(),
                r.membership_intervals,
                r.exceptions
            );
            (got, "norgate", serde_json::to_value(&r).unwrap_or_default())
        }
        "databento" => {
            // `--ticks` is `query`'s flag (E-88); given here it would be
            // taken and read by nothing (E-182).
            if a.flags.iter().any(|f| f == "ticks") {
                fail("--ticks is a flag of `query`; an ingest states a root's tick size with --tick-sizes 'ROOT=V;...'");
            }
            let mut settings = BTreeMap::new();
            let key = if from.starts_with("http://") || from.starts_with("https://") { "api" } else { "files" };
            settings.insert(key.to_string(), from);
            for (opt, key) in [
                ("class", "class"),
                ("processing-delay", "processing_delay"),
                ("roll", "roll"),
                ("session-gap", "session_gap"),
                ("session-break", "session_break"),
                ("session-windows", "session_windows"),
                ("level", "level"),
                ("undefined", "undefined"),
                ("point-values", "point_values"),
                ("point-value-series", "point_value_series"),
                ("tick-sizes", "tick_sizes"),
                ("settlement", "settlement"),
                ("commission", "commission"),
                ("start", "from"),
                ("end", "to"),
                ("dataset", "dataset"),
                ("schema", "schema"),
                ("symbols", "symbols"),
                ("stype-in", "stype_in"),
                ("key-env", "key_env"),
            ] {
                if let Some(v) = a.opts.get(opt) {
                    settings.insert(key.to_string(), v.clone());
                }
            }
            let d = crate::adapters::databento::Databento::from_settings(&settings).unwrap_or_else(|e| fail(&e.to_string()));
            let (got, r) = d.read(d.options()).unwrap_or_else(|e| fail(&e.to_string()));
            let rolls: usize = r.roots.values().map(|x| x.rolls.len()).sum();
            eprintln!(
                "databento: {} files, {} bars kept of {} from {} to {}; {}",
                r.files,
                r.bars_out,
                r.bars_in,
                r.first.as_deref().unwrap_or("-"),
                r.last.as_deref().unwrap_or("-"),
                if d.options().class == "equity" {
                    format!("{} symbols", r.symbols)
                } else {
                    format!("{} roots, {} contracts, {} rolls", r.roots.len(), r.roots.values().map(|x| x.contracts).sum::<usize>(), rolls)
                }
            );
            for (why, n) in r.dropped.iter().filter(|(_, n)| **n > 0) {
                eprintln!("note: {} rows left out: {}", n, why.replace('_', " "));
            }
            // What `--tick-sizes` did to each root it names and the read holds
            // (E-182); the report carries the two counts for every root.
            for (root, tick) in &d.options().tick_sizes {
                if let Some(x) = r.roots.get(root) {
                    eprintln!(
                        "note: {}: {} sessions take the tick --tick-sizes states ({}), {} the definition's",
                        root, x.ticks_stated, tick, x.ticks_from_definition
                    );
                }
            }
            // What `--point-value-series` did to each root it names (E-214).
            for root in d.options().point_series.keys() {
                if let Some(x) = r.roots.get(root) {
                    eprintln!(
                        "note: {}: {} of {} sessions take their day's point value from --point-value-series",
                        root, x.point_values_dated, x.sessions
                    );
                }
            }
            (got, "databento", serde_json::to_value(&r).unwrap_or_default())
        }
        "orats" => {
            let mut settings = BTreeMap::new();
            let key = if from.starts_with("http://") || from.starts_with("https://") { "api" } else { "files" };
            settings.insert(key.to_string(), from);
            for (opt, key) in [
                ("tickers", "tickers"),
                ("terms", "terms"),
                ("multiplier", "multiplier"),
                ("snapshots", "snapshots"),
                ("start", "from"),
                ("end", "to"),
                ("token-env", "token_env"),
            ] {
                if let Some(v) = a.opts.get(opt) {
                    settings.insert(key.to_string(), v.clone());
                }
            }
            let o = crate::adapters::orats::Orats::from_settings(&settings).unwrap_or_else(|e| fail(&e.to_string()));
            let (got, r) = o.read(o.options()).unwrap_or_else(|e| fail(&e.to_string()));
            eprintln!(
                "orats: {} files, {} rows kept of {}; {} contracts in {} snapshots of {}",
                r.files,
                r.rows_kept,
                r.rows_in,
                r.contracts,
                r.snapshots,
                r.tickers.iter().cloned().collect::<Vec<_>>().join(", ")
            );
            let report = serde_json::json!({ "files": r.files, "rows_in": r.rows_in, "rows_kept": r.rows_kept, "contracts": r.contracts, "snapshots": r.snapshots, "tickers": r.tickers });
            (got, "orats", report)
        }
        _ => fail(&format!("no adapter `{}`", adapter)),
    };
    if let Some(path) = a.opts.get("report") {
        let text = serde_json::to_string_pretty(&report).unwrap_or_default();
        std::fs::write(path, text + "\n").unwrap_or_else(|e| fail(&format!("{}: {}", path, e)));
    }
    // `--dry-run`: the read and its report, and no store opened (a roll
    // rule measured on the vendor's files, E-212).
    if a.flags.iter().any(|f| f == "dry-run") {
        eprintln!("dry run: nothing written");
        return;
    }
    let mut store = open(a);
    got.ingest(&mut store, vendor, &source, &statements(a)).unwrap_or_else(|e| fail(&e.to_string()));
    print_staging_reports(a);
    for (r, s, v) in store.registry.currents() {
        println!("{} {} {}", r, s, v);
    }
}

/// The sources beside the store: the catalog `--config FILE` names, with
/// the adapters its sources are fetched by.
fn sources(a: &Args) -> crate::resolver::Sources {
    let Some(path) = a.opts.get("config") else { return crate::resolver::Sources::store_only() };
    let catalog = crate::resolver::Catalog::load(Path::new(path)).unwrap_or_else(|e| fail(&e.to_string()));
    let (adapters, missing) = crate::adapters::of_catalog(&catalog);
    for m in missing {
        eprintln!("note: {}: no adapter {}; it is planned, not bought from", path, m);
    }
    crate::resolver::Sources { catalog, adapters }
}

#[cfg(test)]
mod tests {
    use super::key_id;
    use crate::adapter::{ingest_keyed, Security};
    use crate::Store;
    use std::collections::BTreeMap;

    /// ERRATA E-188: a key two sources share addresses the instrument
    /// registered first, as a run names it, and the names a run gives the
    /// other (`KEY@VENDOR`, `KEY#ID`) address that one.
    #[test]
    fn a_shared_key_is_the_first_instruments_and_a_runs_names_of_the_other_address_it() {
        let mut store = Store::temporary(&format!("cli-keys-{}", std::process::id())).unwrap();
        let attributes = BTreeMap::from([("reviewed".to_string(), "complete".to_string()), ("calendar".to_string(), "1d".to_string())]);
        let security = |ticker: &str| Security {
            key: "127575".into(),
            ticker: ticker.into(),
            from: 0,
            to: None,
        };
        let exc = ingest_keyed(&mut store, "norgate", &[security("EXC")], &[], &[], "norgate", &attributes).unwrap().ids["127575"];
        let cnh = ingest_keyed(&mut store, "databento", &[security("CNHZ8")], &[], &[], "databento", &attributes).unwrap().ids["127575"];
        assert!(exc < cnh, "two instruments, EXC's id first: {} {}", exc, cnh);
        assert_eq!(key_id(&store, "127575"), Ok(exc));
        assert_eq!(key_id(&store, "127575@databento"), Ok(cnh));
        assert_eq!(key_id(&store, "127575@norgate"), Ok(exc));
        assert_eq!(key_id(&store, &format!("127575#{}", cnh)), Ok(cnh));
        assert_eq!(key_id(&store, &format!("127575#{}##", cnh)), Ok(cnh));
        assert!(key_id(&store, "127575@orats").is_err());
        assert!(key_id(&store, &format!("555#{}", cnh)).is_err());
    }

    /// ERRATA E-209: a `where` beside `for KEY` filters that key's rows.
    /// The keyed forms carry no predicate and dropped it without a word, so
    /// `over T0..T1 for KEY where P > x` answered every row of the key.
    #[test]
    fn a_where_beside_a_key_filters_the_keys_rows() {
        use super::parse_query;
        use crate::query::{execute, ResolvedView};
        use arrow::array::{Float64Array, RecordBatch, TimestampNanosecondArray, UInt64Array};
        use arrow::datatypes::{DataType, Field, Schema, TimeUnit};
        use std::sync::Arc;
        let mut store = Store::temporary(&format!("cli-where-{}", std::process::id())).unwrap();
        let attributes = BTreeMap::from([("reviewed".to_string(), "complete".to_string()), ("calendar".to_string(), "1d".to_string())]);
        let security = |key: &str, ticker: &str| Security {
            key: key.into(),
            ticker: ticker.into(),
            from: 0,
            to: None,
        };
        let ids = ingest_keyed(&mut store, "norgate", &[security("K1", "AAA"), security("K2", "BBB")], &[], &[], "norgate", &attributes)
            .unwrap()
            .ids;
        // Five days from 2022-01-08: K1 closes 98 to 102, K2 200 to 204.
        let day = |d: i64| (19_000 + d) * 86_400_000_000_000i64;
        let rows: Vec<(u64, i64, f64)> = (0..5).flat_map(|d| [(ids["K1"], day(d), 98.0 + d as f64), (ids["K2"], day(d), 200.0 + d as f64)]).collect();
        let stamp = || DataType::Timestamp(TimeUnit::Nanosecond, None);
        let schema = Arc::new(Schema::new(vec![
            Field::new("A", DataType::UInt64, false),
            Field::new("T", stamp(), false),
            Field::new("P", DataType::Float64, false),
            Field::new("r", stamp(), false),
        ]));
        let batch = RecordBatch::try_new(
            schema,
            vec![
                Arc::new(UInt64Array::from(rows.iter().map(|r| r.0).collect::<Vec<_>>())),
                Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>())),
                Arc::new(Float64Array::from(rows.iter().map(|r| r.2).collect::<Vec<_>>())),
                Arc::new(TimestampNanosecondArray::from(rows.iter().map(|r| r.1).collect::<Vec<_>>())),
            ],
        )
        .unwrap();
        store.ingest("equity.close", &[batch], "norgate", attributes).unwrap();
        let rows_of = |text: &str| {
            let (form, r_max) = parse_query(&store, text).unwrap_or_else(|e| panic!("{}: {}", text, e));
            let view = ResolvedView::of(&store, None).unwrap();
            let (_, batches) = execute(&store, &view, &form, r_max, false, false).unwrap_or_else(|e| panic!("{}: {}", text, e));
            batches.iter().map(|b| b.num_rows()).sum::<usize>()
        };
        assert_eq!(rows_of("equity.close over 2022-01-08..2022-01-12 for K1"), 5);
        assert_eq!(rows_of("equity.close over 2022-01-08..2022-01-12 for K1 where P > 100"), 2, "101 and 102");
        assert_eq!(rows_of("equity.close over 2022-01-08..2022-01-12 for K2 where P > 100"), 5);
        assert_eq!(rows_of("equity.close at 2022-01-08 for K1 where P > 100"), 0, "98 that day");
        assert_eq!(rows_of("equity.close at 2022-01-12 for K1 where P > 100"), 1);
        assert_eq!(rows_of("equity.close at 2022-01-12 for K1 where P > 100 r <= 2022-01-12"), 1);
        let refused = parse_query(&store, "equity.close latest at 2022-01-12 for K1 where P > 100");
        assert!(refused.as_ref().is_err_and(|e| e.contains("`latest` takes no `where`")), "{:?}", refused.err());
    }

    /// ERRATA E-236 (d1 audit): `--ticks` is a flag of `query`, so it takes
    /// no value: before or after the query's text, the text stays the query
    /// and the flag is set. It was missing from `FLAGS`, so given last it
    /// was refused as an option without a value and given first it took the
    /// text as its value.
    #[test]
    fn ticks_is_a_flag_wherever_it_is_given() {
        use super::parse;
        let text = "equity.close over 2022-01-03..2022-01-07 for E1";
        for args in [["query", "--ticks", text], ["query", text, "--ticks"]] {
            let a = parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>());
            assert_eq!(a.positional, vec![text.to_string()], "{:?}", args);
            assert!(a.flags.iter().any(|f| f == "ticks") && !a.opts.contains_key("ticks"), "{:?}", args);
        }
    }
}
