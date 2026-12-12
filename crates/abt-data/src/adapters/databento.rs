//! The Databento adapter (D-7.7): historical data as DBN (Databento's
//! binary encoding, `adapters::dbn`; a `.dbn.zst` file decompressed first),
//! as the Parquet files of the company's bucket (`docs/handoff-data.md`,
//! section 3: `GLBX.MDP3/ohlcv-1m/<ROOT>.FUT/<date>.parquet` and
//! `definition/<ROOT>.parquet`), or fetched from the historical API
//! (`timeseries.get_range`, `adapters::http`). The live gateway is
//! `adapters::databento_live`.
//!
//! Bars become the class's `open`, `high`, `low`, `close` and `volume`,
//! keyed at the bar's close: an OHLCV record's `ts_event` is the start of
//! its interval, so `t = ts_event + interval`. A bar is received at
//! `ts_recv` when its rows carry one (the bar's close when that is later),
//! else at its close, plus the configured processing delay (B-10). A bar is
//! not complete before it closes, so `ts_event + delay` alone would be read
//! before the bar ended (ERRATA E-68).
//!
//! The identity rules (D-2.4):
//!
//! - **Futures** (`class = future`) are contracts by `instrument_id`, the
//!   root (`asset`) from the instrument's definition: a bar of an instrument
//!   without a definition is refused, naming it. The vendor gives an expired
//!   contract's `instrument_id` to a new one, so an id has a definition for
//!   each of its listings and a bar is of one of them: the listing the
//!   bar's symbol names on its day, or for a bar whose symbol names none of
//!   them the one whose span, activation to expiration, holds its day; a
//!   bar of none of its id's listings has no definition (E-210). Spreads and options of a
//!   parent symbol are left out (counted in the report). Each root's
//!   contracts are rolled into one back-adjusted continuous series, the
//!   entity of the class's bars, keyed by Databento's continuous symbol
//!   (`ES.v.0` rolled by volume, under either volume rule; `ES.c.0` by
//!   expiry):
//!   - the root's sessions are its bars' runs, a gap longer than
//!     `session_gap` (20 minutes from close to close) ending one when it
//!     holds the middle of the venue's daily break (`session_break`, 17:45
//!     in New York, US daylight saving applied: CME Globex's break is
//!     17:00 to 18:00 there, and was 17:30 to 18:00 for the equity indexes
//!     until 2012-11 and 17:15 to 18:00 after, E-108), as every gap between
//!     two trade dates does, so a thin night's gaps stay inside the trade
//!     date (E-104); a session is
//!     labelled at its last bar's close and opens at its first bar's start
//!     (`session(A, S, Open)`);
//!   - by volume, a session holds the contract that traded the most in the
//!     session before, never one expiring before the contract held; by
//!     expiry, the contract nearest its expiry that trades in the session;
//!   - by `volume_return` (E-212), a session holds what the volume rule
//!     gives it, but for two cases. A contract held that printed fewer
//!     than 100 bars in the session compared (the latest it traded in)
//!     does not hand over on that session: the series moves only to a
//!     live contract, not expiring before it, that out-traded it in each
//!     of the three sessions before, the most traded of them in the last;
//!     with none it stays. And a series that stays returns to a live
//!     contract expiring before the one held, once that one out-traded it
//!     in each of those three sessions. The volume rule alone keeps a thin
//!     root in a far month for years: one session's volume takes the
//!     series there and "never an earlier expiry" holds it;
//!   - at a roll from O to N, the gap is N's close minus O's close in the
//!     last minute both printed, in the last session O traded in (E-213).
//!     Without such a minute it is N's last close at or before O's last
//!     bar of that session minus O's last close; without that, N's last
//!     close of that session (N's first open in the roll's session when N
//!     did not trade before it, and its last close before that session
//!     when it did not trade in it either) minus O's last close. The
//!     series before the roll is shifted by the later gaps, so its last
//!     contract is unadjusted and a roll bar's change is the new
//!     contract's (K-5.4);
//!   - `continuous(root, t, contract, adjustment)` names the contract each
//!     bar of the series is of and the amount added to its prices;
//!   - `future_spec` holds each contract's terms: `first_trade` its
//!     activation, `expiry` and `last_trade` its expiration, `tick` its
//!     minimum increment (the configuration's for the root where the
//!     definition states none, E-182), `point_value` its
//!     `unit_of_measure_qty` unless the configuration gives the root's (a
//!     bond's points are a percent of its size), `settlement` as configured
//!     per root, else `unstated`;
//!   - `point_value` is stated per root at each session's day (the day's
//!     own value where the configuration gives the root a dated series,
//!     E-214), `tick` beside it (the held contract's, E-102, E-182), and
//!     `commission` when the configuration gives one.
//! - **Equities** (`class = equity`) are named by `raw_symbol` (the
//!   metadata's symbol mappings, or the Parquet's `symbol`) and joined to
//!   the instruments whose tickers carry the symbol at the bar's date (a
//!   Norgate asset, D-2.4): a symbol no ticker span carries is refused,
//!   naming the row (A-D24).
//!
//! Statistics (settlement prices, open interest) are decoded and not yet
//! stored: the future class gains `settlement` and `open_interest` with the
//! futures model (M-7, ERRATA E-68).

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use arrow::array::{Array, ArrayRef, AsArray, Float64Array, RecordBatch, StringArray, TimestampNanosecondArray};
use arrow::datatypes::{DataType, Field, Float64Type, Int64Type, Schema, TimeUnit};
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;

use super::dbn::{self, Decoded, Record};
use super::{Adapter, FetchRequest, Fetched, Keys};
use crate::adapter::{Security, Terms};
use crate::error::DataError;
use crate::resolver::catalog::Offer;

pub const DAY: i64 = 86_400_000_000_000;
const SECOND: i64 = 1_000_000_000;
const MINUTE: i64 = 60 * SECOND;

/// How a root's continuous series moves from contract to contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Roll {
    /// The contract that traded the most in the session before (`.v.0`).
    Volume,
    /// The contract nearest its expiry (`.c.0`).
    Expiry,
    /// The volume roll that a thin contract does not leave on one
    /// session's volume and that returns to a nearer contract (`.v.0`,
    /// ERRATA E-212).
    VolumeReturn,
}

impl Roll {
    /// The names `--roll` and a source's `roll` setting take.
    pub const NAMES: &'static str = "volume, expiry or volume_return";

    /// The letter of Databento's continuous symbol (`ES.v.0`). Both volume
    /// rules key a root as the vendor's volume roll does: the key does not
    /// say which of the two made the series, the version's `roll` does.
    pub fn code(self) -> &'static str {
        match self {
            Roll::Volume | Roll::VolumeReturn => "v",
            Roll::Expiry => "c",
        }
    }

    /// The rule's name: what `--roll` takes and a version's `roll` states.
    pub fn name(self) -> &'static str {
        match self {
            Roll::Volume => "volume",
            Roll::Expiry => "expiry",
            Roll::VolumeReturn => "volume_return",
        }
    }

    /// The rule of a name.
    pub fn named(name: &str) -> Option<Roll> {
        [Roll::Volume, Roll::Expiry, Roll::VolumeReturn].into_iter().find(|r| r.name() == name)
    }
}

/// `Roll::VolumeReturn` (E-212): the sessions before a session in each of
/// which a contract has out-traded the one held before the series moves to
/// it, and the bars under which a held contract's session is thin.
const RETURN_SESSIONS: usize = 3;
const THIN_BARS: usize = 100;

/// What the adapter makes of the data.
#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// `future` or `equity`.
    pub class: String,
    /// Added to every row's receipt time (B-10), in nanoseconds.
    pub processing_delay: i64,
    pub roll: Roll,
    /// The longest gap within a session, from a bar's close to the next
    /// one's, in nanoseconds: below the shortest daily break (CME's equity
    /// indexes' 30 minutes until 2012-11, 31 from close to close, E-108).
    pub session_gap: i64,
    /// The middle of the venue's daily break, in New York local time, in
    /// nanoseconds after midnight: a gap ends a session only when it holds
    /// that instant of some day (E-104); 17:45, inside every break CME
    /// Globex has had since 2010 (E-108).
    pub session_break: i64,
    /// A root's currency per point, where its contracts' size is not it.
    pub point_values: BTreeMap<String, f64>,
    /// A root's currency per point by day, where it is no constant (ERRATA
    /// E-214: a root quoted in another currency, whose point is worth that
    /// day's exchange rate): `(day, value)` in the order of the days, each
    /// value in force from its day until the next. A session's day takes
    /// the value in force on it; a day before the root's first takes the
    /// root's of `point_values`, and is refused where that states none.
    pub point_series: BTreeMap<String, Vec<(i64, f64)>>,
    /// A root's settlement (`cash`, `physical`).
    pub settlement: BTreeMap<String, String>,
    /// The commission per contract per side, for every root.
    pub commission: Option<f64>,
    /// The bars kept: those closing in `[from, to]`, in nanoseconds.
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// A bar whose instrument has no definition: refused (D-2.4, the
    /// default) or dropped and counted (`dropped.no_definition`), for
    /// files whose definitions do not cover every instrument they hold.
    pub undefined: Undefined,
    /// The bars written: the vendor's or one per session (E-105).
    pub level: Level,
    /// A root's primary session, for a book that trades that and not the
    /// electronic day (ERRATA E-176): its windows in New York local time,
    /// each from a civil day on. A root named here keeps the bars that lie
    /// inside its day's window and no other; its session of a day opens
    /// when the window does, whenever its first bar prints, and closes at
    /// its last bar. A root not named has its sessions from the gaps.
    pub session_windows: BTreeMap<String, Vec<Window>>,
    /// A root's minimum price increment where a contract's definition
    /// states none (ERRATA E-182). A fallback: the definition's own value
    /// is kept where it has one, since a root's tick has changed over the
    /// years and the definitions carry that history. `point_values`
    /// replaces the definitions' size; this does not replace their tick.
    pub tick_sizes: BTreeMap<String, f64>,
}

/// A session window of a root (ERRATA E-176): in force from the civil day
/// `from` in New York (days since the epoch; `i64::MIN` for a root's first
/// window), from `open` to `close`, nanoseconds after New York's midnight.
/// A window lies between 03:00 and 19:00, so that a bar inside one starts
/// on the same day in UTC and after the 02:00 at which New York's offset
/// changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub from: i64,
    pub open: i64,
    pub close: i64,
}

/// The earliest a window opens and the latest it closes, in New York.
const WINDOW_SPAN: (i64, i64) = (3 * 60 * MINUTE, 19 * 60 * MINUTE);

/// The window a bar starting at `start` falls under, as the instants it
/// opens and closes: the last of `windows` in force on the bar's day. A bar
/// that starts outside 03:00 to 19:00 New York is given the window of its
/// UTC day, which it cannot lie inside.
pub fn window_at(windows: &[Window], start: i64) -> Option<(i64, i64)> {
    let day = start.div_euclid(DAY);
    let w = windows.iter().rev().find(|w| w.from <= day)?;
    let midnight = day * DAY + new_york_offset(day);
    Some((midnight + w.open, midnight + w.close))
}

/// The bars a futures read writes (E-105): the vendor's (each minute), or one
/// per root and session from the held contract's bars, which a daily
/// program reads as it would read the minutes' `@session` view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Level {
    #[default]
    Bars,
    Session,
}

/// What a bar without a definition does to an ingest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Undefined {
    #[default]
    Refuse,
    Drop,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            class: "future".into(),
            processing_delay: 0,
            roll: Roll::Volume,
            session_gap: 20 * MINUTE,
            session_break: abt_wire::scalar::TRADE_DATE_BREAK,
            point_values: BTreeMap::new(),
            point_series: BTreeMap::new(),
            settlement: BTreeMap::new(),
            commission: None,
            from: None,
            to: None,
            undefined: Undefined::Refuse,
            level: Level::Bars,
            session_windows: BTreeMap::new(),
            tick_sizes: BTreeMap::new(),
        }
    }
}

/// What a read did.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct Report {
    pub files: usize,
    pub bars_in: usize,
    pub bars_out: usize,
    pub definitions: usize,
    pub first: Option<String>,
    pub last: Option<String>,
    /// Rows left out, by why.
    pub dropped: BTreeMap<String, usize>,
    /// Per root: its contracts, sessions and rolls (`2024-03-08 ESH4 -> ESM4, gap 12.25`),
    /// and how many of its sessions' days state a tick, by where it came from.
    pub roots: BTreeMap<String, RootReport>,
    /// The symbols of an equity read.
    pub symbols: usize,
}

#[derive(Clone, Debug, Default, PartialEq, serde::Serialize)]
pub struct RootReport {
    pub contracts: usize,
    pub sessions: usize,
    pub rolls: Vec<String>,
    /// The sessions whose day states a definition's tick, and those whose
    /// day states the root's of `tick_sizes` (E-182). A session in neither
    /// count states no tick. A day two sessions close on states one tick,
    /// the definition's where either session's contract has one.
    pub ticks_from_definition: usize,
    pub ticks_stated: usize,
    /// The sessions in which the contract held has a bar, and those of them
    /// in which no contract of the root traded more: what a roll rule is
    /// measured by (E-212).
    pub sessions_with_bars: usize,
    pub sessions_on_most_traded: usize,
    /// The rolls to a contract expiring before the one left (E-212).
    pub rolls_back: usize,
    /// How the rolls' gaps were measured (E-213): at a minute both
    /// contracts printed; else at the new contract's last close at or
    /// before the old one's last bar; the others by the rule before. And
    /// the rolls of the last two kinds, each with the minutes from the old
    /// contract's bar to the new one's (`2021-01-29 BTCF1 -> BTCG1, 360
    /// min`).
    pub gaps_same_minute: usize,
    pub gaps_at_or_before: usize,
    pub gaps_apart: Vec<String>,
    /// The session days whose point value is the dated series' (E-214).
    pub point_values_dated: usize,
}

/// A statistic the venue published: a settlement price (`StatType` 3) or
/// an open interest (9), for the trading day of its reference time.
#[derive(Clone, Debug)]
struct Stat {
    id: u32,
    day: i64,
    recv: i64,
    kind: u16,
    value: f64,
}

const STAT_SETTLEMENT: u16 = 3;
const STAT_OPEN_INTEREST: u16 = 9;

/// One bar as read: its instrument, the start of its interval and its
/// close, its prices, and what names it.
#[derive(Clone, Debug, PartialEq)]
struct Bar {
    id: u32,
    start: i64,
    t: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
    recv: Option<i64>,
    symbol: Option<String>,
}

/// A definition's facts the adapter uses.
#[derive(Clone, Debug, PartialEq)]
struct Def {
    raw_symbol: String,
    root: String,
    class: u8,
    activation: Option<i64>,
    expiration: Option<i64>,
    tick: Option<f64>,
    size: Option<f64>,
    currency: String,
    recv: i64,
}

impl Def {
    /// Whether two definitions of one id are of one listing (E-210): one
    /// symbol, and spans that overlap (a span without an end runs to it).
    fn same_listing(&self, other: &Def) -> bool {
        let span = |d: &Def| (d.activation.unwrap_or(i64::MIN), d.expiration.unwrap_or(i64::MAX));
        let (a, b) = (span(self), span(other));
        self.raw_symbol == other.raw_symbol && a.0 <= b.1 && b.0 <= a.1
    }

    /// Whether the listing's span holds a day (E-210): from the day before
    /// its activation's (a trade date's session opens the evening before)
    /// to its expiration's.
    fn holds(&self, day: i64) -> bool {
        self.activation.is_none_or(|a| a.div_euclid(DAY) - 1 <= day) && self.expiration.is_none_or(|x| day <= x.div_euclid(DAY))
    }

    /// Whether the listing's symbol names it on a day (E-210). A symbol of
    /// a month and a year's digit names, on a day, the contract of that
    /// month that expires next, and names another ten years on: the listing
    /// is the one named from ten years before its expiration until it.
    /// The stated expiration is not the last day: the vendor fills in the
    /// last day of the contract's month where it has no definition of the
    /// time, and a contract may trade into the next month (the dairy
    /// roots, by up to a week), so the name holds `EXPIRATION_SLACK_DAYS`
    /// longer.
    fn named_on(&self, day: i64) -> bool {
        self.expiration.is_none_or(|x| {
            let x = x.div_euclid(DAY);
            x - SYMBOL_RETURNS_DAYS < day && day <= x + EXPIRATION_SLACK_DAYS
        })
    }
}

/// E-210: the days after which a symbol names another contract (ten
/// years), and the days past a definition's expiration a bar of its symbol
/// is still its own (a month).
const SYMBOL_RETURNS_DAYS: i64 = 3653;
const EXPIRATION_SLACK_DAYS: i64 = 31;

/// A contract of a read: its `instrument_id`, and which of the id's
/// listings it is (E-210). Ordered by the id first, as the rolls' ties are
/// broken.
type Contract = (u32, u32);

/// What files or responses held, decoded.
#[derive(Clone, Debug, Default)]
pub struct Raw {
    bars: Vec<Bar>,
    /// An instrument's definitions, one for each listing the vendor gave
    /// its id to (E-210), in the order they were first read.
    defs: BTreeMap<u32, Vec<Def>>,
    /// The venue's settlement prices and open interest (`statistics`).
    stats: Vec<Stat>,
    /// `(instrument, from, to, symbol)`: an instrument's symbol over
    /// `[from, to)`.
    mappings: Vec<(u32, i64, i64, String)>,
    dataset: Option<String>,
    files: usize,
}

/// Whether the gap from `a` to `b` (no bar in between) ends a session: it
/// holds the break's middle (`at`, New York local time) of some day, as a
/// weekend's or a holiday's gap does too (E-104).
fn ends_session(a: i64, b: i64, at: i64) -> bool {
    let first = a.div_euclid(DAY) - 1;
    (first..=b.div_euclid(DAY) + 1).any(|day| {
        let x = day * DAY + at + new_york_offset(day);
        a < x && x < b
    })
}

/// New York's offset from UTC on a civil day (days since the epoch), in
/// nanoseconds to add to local time, as it is from the day's 02:00 on: the
/// one New York clock of the workspace (`abt_wire::scalar`), which the
/// kernel's trade dates read too (ERRATA E-219).
fn new_york_offset(day: i64) -> i64 {
    abt_wire::scalar::new_york_offset_on(day)
}

fn ts(x: u64) -> Option<i64> {
    (x != dbn::UNDEF_TIMESTAMP).then_some(x as i64)
}

/// A bar's interval from its record type.
fn interval_of(rtype: u8) -> Option<i64> {
    match rtype {
        dbn::rtype::OHLCV_1S => Some(SECOND),
        dbn::rtype::OHLCV_1M => Some(MINUTE),
        dbn::rtype::OHLCV_1H => Some(60 * MINUTE),
        dbn::rtype::OHLCV_1D => Some(DAY),
        _ => None,
    }
}

/// A bar's interval from a stream's schema (DBN's `Schema`: `ohlcv-1s` is
/// 5, `ohlcv-1m` 6, `ohlcv-1h` 7, `ohlcv-1d` 8).
fn schema_interval(schema: u16) -> Option<i64> {
    match schema {
        5 => Some(SECOND),
        6 => Some(MINUTE),
        7 => Some(60 * MINUTE),
        8 => Some(DAY),
        _ => None,
    }
}

/// The calendar label of an interval.
fn calendar_of(interval: i64) -> String {
    match interval {
        SECOND => "1s".into(),
        MINUTE => "1m".into(),
        x if x == 60 * MINUTE => "1h".into(),
        DAY => "1d".into(),
        x if x % MINUTE == 0 => format!("{}m", x / MINUTE),
        x => format!("{}s", x / SECOND),
    }
}

/// The nanoseconds of a `YYYYMMDD` date.
fn yyyymmdd(d: u32) -> i64 {
    abt_wire::scalar::days_from_civil((d / 10_000) as i64, d / 100 % 100, d % 100) * DAY
}

fn iso(t: i64) -> String {
    abt_wire::scalar::Time(t).iso()
}

fn day_of(t: i64) -> String {
    let (y, m, d) = abt_wire::scalar::civil_from_days(t.div_euclid(DAY));
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// The bytes of a file or a response, a Zstandard frame decompressed.
pub fn unpack(bytes: Vec<u8>) -> Result<Vec<u8>, DataError> {
    if bytes.starts_with(&[0x28, 0xB5, 0x2F, 0xFD]) {
        let mut out = Vec::new();
        zstd::stream::read::Decoder::new(&bytes[..])?.read_to_end(&mut out)?;
        return Ok(out);
    }
    Ok(bytes)
}

impl Raw {
    /// Adds a DBN stream's records.
    pub fn add_dbn(&mut self, bytes: &[u8], what: &str) -> Result<(), DataError> {
        let (meta, records) = dbn::decode(bytes).map_err(|e| DataError::Malformed(format!("{}: {}", what, e)))?;
        self.files += 1;
        self.dataset.get_or_insert(meta.dataset.clone());
        // The metadata's mappings: a requested symbol to instrument ids by
        // date (stype_out = instrument_id), or the reverse.
        for m in &meta.mappings {
            for iv in &m.intervals {
                let (from, to) = (yyyymmdd(iv.start_date), yyyymmdd(iv.end_date));
                if let Ok(id) = iv.symbol.parse::<u32>() {
                    self.mappings.push((id, from, to, m.raw_symbol.clone()));
                } else if let Ok(id) = m.raw_symbol.parse::<u32>() {
                    self.mappings.push((id, from, to, iv.symbol.clone()));
                }
            }
        }
        let schema_step = meta.schema.and_then(schema_interval);
        self.add_records_with(&records, schema_step);
        Ok(())
    }

    /// Adds decoded records (a file's, or a live session's).
    pub fn add_records(&mut self, records: &[Decoded]) {
        self.add_records_with(records, None)
    }

    /// [`Raw::add_records`], a bar of the deprecated record type of the
    /// interval `step` (the stream's schema).
    fn add_records_with(&mut self, records: &[Decoded], step: Option<i64>) {
        for d in records {
            match &d.record {
                Record::Ohlcv { hd, open, high, low, close, volume } => {
                    let start = hd.ts_event as i64;
                    let interval = if hd.rtype == dbn::rtype::OHLCV_DEPRECATED { step } else { interval_of(hd.rtype) };
                    let (start, t) = match interval {
                        Some(i) => (start, start + i),
                        // A session bar is stamped at the session's end.
                        None => (start - DAY, start),
                    };
                    let p = |x: i64| dbn::price(x).unwrap_or(f64::NAN);
                    self.bars.push(Bar {
                        id: hd.instrument_id,
                        start,
                        t,
                        open: p(*open),
                        high: p(*high),
                        low: p(*low),
                        close: p(*close),
                        volume: *volume as f64,
                        recv: None,
                        symbol: None,
                    });
                }
                Record::InstrumentDef(def) => {
                    if def.security_update_action == b'D' {
                        continue;
                    }
                    let recv = ts(def.ts_recv).or(ts(def.hd.ts_event)).unwrap_or(i64::MIN);
                    let fresh = Def {
                        raw_symbol: def.raw_symbol.clone(),
                        root: def.asset.clone(),
                        class: def.instrument_class,
                        activation: ts(def.activation),
                        expiration: ts(def.expiration),
                        tick: dbn::price(def.min_price_increment),
                        size: dbn::price(def.unit_of_measure_qty),
                        currency: def.currency.clone(),
                        recv,
                    };
                    self.define(def.hd.instrument_id, fresh);
                }
                Record::SymbolMapping {
                    hd,
                    stype_in_symbol,
                    start_ts,
                    end_ts,
                    ..
                } => {
                    let to = ts(*end_ts).unwrap_or(i64::MAX);
                    self.mappings.push((hd.instrument_id, ts(*start_ts).unwrap_or(i64::MIN), to, stype_in_symbol.clone()));
                }
                // A statistic new or updated (2 deletes one, left out).
                Record::Statistics {
                    hd,
                    ts_recv,
                    ts_ref,
                    price,
                    quantity,
                    stat_type,
                    update_action,
                    ..
                } if *update_action != 2 && (*stat_type == STAT_SETTLEMENT || *stat_type == STAT_OPEN_INTEREST) => {
                    let value = if *stat_type == STAT_SETTLEMENT {
                        dbn::price(*price)
                    } else {
                        (*quantity != dbn::UNDEF_STAT_QUANTITY).then_some(*quantity as f64)
                    };
                    let Some(value) = value else { continue };
                    let at = ts(*ts_ref).unwrap_or(hd.ts_event as i64);
                    self.stats.push(Stat {
                        id: hd.instrument_id,
                        day: at.div_euclid(DAY) * DAY,
                        recv: ts(*ts_recv).unwrap_or(hd.ts_event as i64),
                        kind: *stat_type,
                        value,
                    });
                }
                _ => {}
            }
        }
    }

    /// Adds a Parquet file of bars (`ts_event, instrument_id, open, high,
    /// low, close, volume`, optional `symbol` and `ts_recv`; prices as
    /// floats, or fixed-point integers at 1e-9) or of definitions
    /// (`instrument_id, raw_symbol, asset` or `root`, `expiration`,
    /// `activation`, `min_price_increment`, `unit_of_measure_qty`,
    /// `currency`, optional `instrument_class` and `ts_recv`). A bar's
    /// interval is the path's schema (`ohlcv-1m`) or its `rtype`.
    pub fn add_parquet(&mut self, path: &Path) -> Result<(), DataError> {
        let file = std::fs::File::open(path).map_err(|e| DataError::NotFound(format!("{}: {}", path.display(), e)))?;
        let reader = ParquetRecordBatchReaderBuilder::try_new(file)?.build()?;
        self.files += 1;
        let interval = path.components().find_map(|c| match c.as_os_str().to_str()? {
            "ohlcv-1s" => Some(SECOND),
            "ohlcv-1m" => Some(MINUTE),
            "ohlcv-1h" => Some(60 * MINUTE),
            "ohlcv-1d" => Some(DAY),
            _ => None,
        });
        for b in reader {
            let b = b?;
            let what = path.display().to_string();
            if b.column_by_name("expiration").is_some() || b.column_by_name("raw_symbol").is_some() && b.column_by_name("close").is_none() {
                self.parquet_defs(&b, &what)?;
            } else {
                self.parquet_bars(&b, interval, &what)?;
            }
        }
        Ok(())
    }

    fn parquet_bars(&mut self, b: &RecordBatch, interval: Option<i64>, what: &str) -> Result<(), DataError> {
        let ids = ints(b, "instrument_id", what)?;
        let event = times(b, "ts_event", what)?;
        let recv = if b.column_by_name("ts_recv").is_some() { Some(times(b, "ts_recv", what)?) } else { None };
        let rtype = if b.column_by_name("rtype").is_some() { Some(ints(b, "rtype", what)?) } else { None };
        let symbols = if b.column_by_name("symbol").is_some() { Some(strings(b, "symbol", what)?) } else { None };
        let (o, h, l, c, v) = (
            prices(b, "open", what)?,
            prices(b, "high", what)?,
            prices(b, "low", what)?,
            prices(b, "close", what)?,
            nums(b, "volume", what)?,
        );
        for i in 0..b.num_rows() {
            let (Some(id), Some(start)) = (ids[i], event[i]) else {
                return Err(DataError::Schema(format!("{} row {}: no instrument_id or ts_event", what, i)));
            };
            let step = interval
                .or_else(|| rtype.as_ref().and_then(|r| r[i]).and_then(|r| interval_of(r as u8)))
                .ok_or_else(|| DataError::Schema(format!("{}: the bars' interval is neither in the path (ohlcv-1m) nor an `rtype` column", what)))?;
            self.bars.push(Bar {
                id: id as u32,
                start,
                t: start + step,
                open: o[i].unwrap_or(f64::NAN),
                high: h[i].unwrap_or(f64::NAN),
                low: l[i].unwrap_or(f64::NAN),
                close: c[i].unwrap_or(f64::NAN),
                volume: v[i].unwrap_or(0.0),
                recv: recv.as_ref().and_then(|r| r[i]),
                symbol: symbols.as_ref().and_then(|s| s[i].clone()),
            });
        }
        Ok(())
    }

    fn parquet_defs(&mut self, b: &RecordBatch, what: &str) -> Result<(), DataError> {
        let ids = ints(b, "instrument_id", what)?;
        let raw = strings(b, "raw_symbol", what)?;
        let root = if b.column_by_name("asset").is_some() {
            strings(b, "asset", what)?
        } else {
            strings(b, "root", what)?
        };
        let opt_times = |n: &str| -> Result<Vec<Option<i64>>, DataError> {
            if b.column_by_name(n).is_some() {
                times(b, n, what)
            } else {
                Ok(vec![None; b.num_rows()])
            }
        };
        let opt_prices = |n: &str| -> Result<Vec<Option<f64>>, DataError> {
            if b.column_by_name(n).is_some() {
                prices(b, n, what)
            } else {
                Ok(vec![None; b.num_rows()])
            }
        };
        let (activation, expiration, recv) = (opt_times("activation")?, opt_times("expiration")?, opt_times("ts_recv")?);
        let (tick, size) = (opt_prices("min_price_increment")?, opt_prices("unit_of_measure_qty")?);
        let currency = if b.column_by_name("currency").is_some() {
            strings(b, "currency", what)?
        } else {
            vec![None; b.num_rows()]
        };
        let class = if b.column_by_name("instrument_class").is_some() {
            strings(b, "instrument_class", what)?
        } else {
            vec![None; b.num_rows()]
        };
        for i in 0..b.num_rows() {
            let Some(id) = ids[i] else { continue };
            let symbol = raw[i].clone().unwrap_or_default();
            // A spread's symbol joins its legs (`ESH4-ESM4`).
            let class = class[i]
                .as_deref()
                .and_then(|c| c.bytes().next())
                .unwrap_or(if symbol.contains('-') || symbol.contains(':') { b'S' } else { b'F' });
            let fresh = Def {
                raw_symbol: symbol,
                root: root[i].clone().unwrap_or_default(),
                class,
                activation: activation[i],
                expiration: expiration[i],
                tick: tick[i],
                size: size[i],
                currency: currency[i].clone().unwrap_or_else(|| "USD".into()),
                recv: recv[i].unwrap_or(i64::MIN),
            };
            self.define(id as u32, fresh);
        }
        Ok(())
    }

    /// Adds every DBN and Parquet file at a path (a file, or a directory
    /// searched through).
    pub fn add_path(&mut self, path: &Path) -> Result<(), DataError> {
        let mut files = Vec::new();
        fn walk(p: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
            if p.is_dir() {
                for e in std::fs::read_dir(p)? {
                    walk(&e?.path(), out)?;
                }
            } else {
                out.push(p.to_path_buf());
            }
            Ok(())
        }
        if !path.exists() {
            return Err(DataError::NotFound(format!("{}: no such file or directory", path.display())));
        }
        walk(path, &mut files)?;
        files.sort();
        for f in files {
            let name = f.to_string_lossy().to_string();
            if name.ends_with(".dbn") || name.ends_with(".dbn.zst") {
                let bytes = unpack(std::fs::read(&f)?)?;
                self.add_dbn(&bytes, &name)?;
            } else if name.ends_with(".parquet") {
                self.add_parquet(&f)?;
            }
        }
        if self.files == 0 {
            return Err(DataError::NotFound(format!("{}: no .dbn, .dbn.zst or .parquet file", path.display())));
        }
        Ok(())
    }

    /// Adds a definition of an instrument (E-210): the listing it is of
    /// takes it unless the one held was received later, and it is a new
    /// listing of the id where it is of none.
    fn define(&mut self, id: u32, fresh: Def) {
        let listings = self.defs.entry(id).or_default();
        match listings.iter_mut().find(|old| old.same_listing(&fresh)) {
            Some(old) if old.recv > fresh.recv => {}
            Some(old) => *old = fresh,
            None => listings.push(fresh),
        }
    }

    /// A contract's definition.
    fn def(&self, c: Contract) -> &Def {
        &self.defs[&c.0][c.1 as usize]
    }

    /// The listing of its id a bar is of (E-210).
    ///
    /// A bar whose symbol (its own column's, or the one the data's
    /// symbology gives its id at its time) is a listing's of its id is of
    /// the listing that symbol names on its day (`Def::named_on`). The
    /// dates of a definition are not the bounds of the contract's bars:
    /// the vendor's activation is weeks or months after the first bars of
    /// some contracts (RTY, 6L), and an expiration it filled in is days
    /// before the last (the dairy roots). The symbol says which contract
    /// the bar is of; the dates choose between two listings of one symbol.
    ///
    /// A bar without a symbol, or with one that is no listing's of its id
    /// (the parent's or the continuous one a request was made by, which
    /// says nothing of the contract), is of the listing whose span holds
    /// its day (`Def::holds`).
    ///
    /// Among several, the one that ends first, then the one read last.
    fn listing(&self, b: &Bar, own: Option<&str>) -> Option<Contract> {
        let listings = self.defs.get(&b.id)?;
        let named = own.filter(|s| listings.iter().any(|d| d.raw_symbol == *s));
        let day = b.t.div_euclid(DAY);
        listings
            .iter()
            .enumerate()
            .filter(|(_, d)| match named {
                Some(s) => s == d.raw_symbol && d.named_on(day),
                None => d.holds(day),
            })
            .min_by_key(|(n, d)| (d.expiration.unwrap_or(i64::MAX), std::cmp::Reverse(*n)))
            .map(|(n, _)| (b.id, n as u32))
    }

    /// The symbol an instrument carries at `t`.
    fn symbol_at(&self, id: u32, t: i64) -> Option<&str> {
        self.mappings.iter().rev().find(|(i, from, to, _)| *i == id && *from <= t && t < *to).map(|m| m.3.as_str())
    }
}

fn column<'a>(b: &'a RecordBatch, name: &str, what: &str) -> Result<&'a ArrayRef, DataError> {
    b.column_by_name(name).ok_or_else(|| DataError::Schema(format!("{}: no column `{}`", what, name)))
}

fn ints(b: &RecordBatch, name: &str, what: &str) -> Result<Vec<Option<i64>>, DataError> {
    let c = arrow::compute::cast(column(b, name, what)?, &DataType::Int64)?;
    let a = c.as_primitive::<Int64Type>();
    Ok((0..a.len()).map(|i| (!a.is_null(i)).then(|| a.value(i))).collect())
}

fn nums(b: &RecordBatch, name: &str, what: &str) -> Result<Vec<Option<f64>>, DataError> {
    let c = arrow::compute::cast(column(b, name, what)?, &DataType::Float64)?;
    let a = c.as_primitive::<Float64Type>();
    Ok((0..a.len()).map(|i| (!a.is_null(i)).then(|| a.value(i))).collect())
}

/// Prices: floats as they are, integers as fixed-point at 1e-9 (the
/// undefined `i64::MAX` as none).
fn prices(b: &RecordBatch, name: &str, what: &str) -> Result<Vec<Option<f64>>, DataError> {
    let c = column(b, name, what)?;
    if matches!(c.data_type(), DataType::Int64 | DataType::UInt64) {
        return Ok(ints(b, name, what)?.into_iter().map(|x| x.and_then(dbn::price)).collect());
    }
    nums(b, name, what)
}

fn strings(b: &RecordBatch, name: &str, what: &str) -> Result<Vec<Option<String>>, DataError> {
    let c = arrow::compute::cast(column(b, name, what)?, &DataType::Utf8)?;
    let a = c.as_string::<i32>();
    Ok((0..a.len()).map(|i| (!a.is_null(i)).then(|| a.value(i).to_string())).collect())
}

/// A time column in nanoseconds (timestamps of any unit, or integers in
/// nanoseconds).
fn times(b: &RecordBatch, name: &str, what: &str) -> Result<Vec<Option<i64>>, DataError> {
    let c = column(b, name, what)?;
    let t = match c.data_type() {
        DataType::Timestamp(_, _) => arrow::compute::cast(&arrow::compute::cast(c, &DataType::Timestamp(TimeUnit::Nanosecond, None))?, &DataType::Int64)?,
        _ => arrow::compute::cast(c, &DataType::Int64)?,
    };
    let a = t.as_primitive::<Int64Type>();
    Ok((0..a.len()).map(|i| (!a.is_null(i) && a.value(i) != i64::MAX && a.value(i) != -1).then(|| a.value(i))).collect())
}

/// A relation's rows: `A`, the time column, the values, and `r`.
fn keyed(time: &str, keys: Vec<String>, t: Vec<i64>, values: Vec<(&str, ArrayRef)>, r: Vec<i64>) -> Result<RecordBatch, DataError> {
    let ts = DataType::Timestamp(TimeUnit::Nanosecond, None);
    let mut fields = vec![Field::new("A", DataType::Utf8, false), Field::new(time, ts.clone(), false)];
    let mut cols: Vec<ArrayRef> = vec![Arc::new(StringArray::from(keys)), Arc::new(TimestampNanosecondArray::from(t))];
    for (n, a) in values {
        fields.push(Field::new(n, a.data_type().clone(), true));
        cols.push(a);
    }
    fields.push(Field::new("r", ts, false));
    cols.push(Arc::new(TimestampNanosecondArray::from(r)));
    Ok(RecordBatch::try_new(Arc::new(Schema::new(fields)), cols)?)
}

fn f64s(v: Vec<f64>) -> ArrayRef {
    Arc::new(Float64Array::from(v))
}

/// The bars kept by the options' window, in (instrument, close) order; a
/// bar without a positive volume and a finite close is dropped.
fn window(raw: &Raw, opts: &Options, report: &mut Report) -> Vec<Bar> {
    let mut bars: Vec<Bar> = raw.bars.iter().filter(|b| opts.from.is_none_or(|f| b.t >= f) && opts.to.is_none_or(|x| b.t <= x)).cloned().collect();
    report.bars_in = bars.len();
    let before = bars.len();
    bars.retain(|b| b.close.is_finite() && b.open.is_finite() && b.high.is_finite() && b.low.is_finite());
    *report.dropped.entry("undefined_price".into()).or_default() += before - bars.len();
    bars.sort_by_key(|b| (b.id, b.t));
    let before = bars.len();
    bars.dedup_by(|a, b| a.id == b.id && a.t == b.t);
    *report.dropped.entry("duplicate_instrument_close".into()).or_default() += before - bars.len();
    bars
}

/// The receipt time of a bar (B-10).
fn received(b: &Bar, delay: i64) -> i64 {
    b.recv.map_or(b.t, |r| r.max(b.t)) + delay
}

/// The equity class's bars of a read, keyed by symbol (joined to the
/// store's tickers at ingest).
pub fn equities(raw: &Raw, opts: &Options) -> Result<(Fetched, Report), DataError> {
    let mut report = Report {
        files: raw.files,
        ..Report::default()
    };
    let bars = window(raw, opts, &mut report);
    let mut rows: Vec<(String, &Bar)> = Vec::with_capacity(bars.len());
    let mut intervals = BTreeSet::new();
    for b in &bars {
        let symbol = match &b.symbol {
            Some(s) => s.clone(),
            None => raw
                .symbol_at(b.id, b.start)
                .map(str::to_string)
                .ok_or_else(|| DataError::Identity(format!("the bar of instrument {} at {} has no symbol: the data's symbol mappings do not name it", b.id, iso(b.t))))?,
        };
        intervals.insert(b.t - b.start);
        rows.push((symbol, b));
    }
    if intervals.len() > 1 {
        return Err(DataError::Malformed(format!("bars of {} intervals in one read; read one schema at a time", intervals.len())));
    }
    report.bars_out = rows.len();
    report.symbols = rows.iter().map(|r| &r.0).collect::<BTreeSet<_>>().len();
    report.first = rows.iter().map(|r| r.1.t).min().map(iso);
    report.last = rows.iter().map(|r| r.1.t).max().map(iso);
    let keys: Vec<String> = rows.iter().map(|r| r.0.clone()).collect();
    let t: Vec<i64> = rows.iter().map(|r| r.1.t).collect();
    let r: Vec<i64> = rows.iter().map(|r| received(r.1, opts.processing_delay)).collect();
    let mut relations = Vec::new();
    for (rel, col, f) in [
        ("equity.open", "O", (|b: &Bar| b.open) as fn(&Bar) -> f64),
        ("equity.high", "H", |b: &Bar| b.high),
        ("equity.low", "L", |b: &Bar| b.low),
        ("equity.close", "P", |b: &Bar| b.close),
        ("equity.volume", "V", |b: &Bar| b.volume),
    ] {
        relations.push((
            rel.to_string(),
            keyed("T", keys.clone(), t.clone(), vec![(col, f64s(rows.iter().map(|x| f(x.1)).collect()))], r.clone())?,
        ));
    }
    let mut attributes = BTreeMap::new();
    if let Some(i) = intervals.iter().next() {
        attributes.insert("calendar".to_string(), calendar_of(*i));
    }
    if let Some(d) = &raw.dataset {
        attributes.insert("dataset".to_string(), d.clone());
    }
    attributes.insert("receipt".to_string(), receipt(&bars, opts));
    Ok((
        Fetched {
            relations,
            attributes,
            keys: Keys::Ticker,
            ..Fetched::default()
        },
        report,
    ))
}

/// How the rows' receipt times were set.
fn receipt(bars: &[Bar], opts: &Options) -> String {
    let recorded = bars.iter().any(|b| b.recv.is_some());
    format!(
        "{}{}",
        if recorded { "ts_recv" } else { "bar close" },
        if opts.processing_delay != 0 { format!(" + {} ns", opts.processing_delay) } else { String::new() }
    )
}

/// A session of a root: its first bar's start (its window's open, under
/// session windows), its last bar's close.
#[derive(Clone, Copy, Debug)]
struct Session {
    open: i64,
    close: i64,
}

/// The future class's relations of a read: each root's continuous series
/// with its contracts and sessions.
pub fn futures(raw: &Raw, opts: &Options) -> Result<(Fetched, Report), DataError> {
    let mut report = Report {
        files: raw.files,
        definitions: raw.defs.values().map(Vec::len).sum(),
        ..Report::default()
    };
    let bars = window(raw, opts, &mut report);
    let mut by_root: BTreeMap<&str, Vec<(Contract, &Bar)>> = BTreeMap::new();
    // The symbols the data's mappings give an id, by id.
    let mut mapped: BTreeMap<u32, Vec<(i64, i64, &str)>> = BTreeMap::new();
    for (id, from, to, symbol) in &raw.mappings {
        mapped.entry(*id).or_default().push((*from, *to, symbol.as_str()));
    }
    for b in &bars {
        // The bar's own symbol, or the one the data's mappings give its id.
        let own = b.symbol.as_deref().or_else(|| mapped.get(&b.id)?.iter().rev().find(|m| m.0 <= b.start && b.start < m.1).map(|m| m.2));
        let spread = || own.is_some_and(|s| s.contains('-') || s.contains(':'));
        let c = match (raw.defs.get(&b.id), raw.listing(b, own)) {
            (_, Some(c)) => c,
            // A spread's bar without a definition (the bucket's definition
            // files hold the outrights only, E-104): a spread, never a leg of
            // a continuous series, counted as one. So is a bar outside the
            // listings of an id that was only ever a spread's or an
            // option's.
            (None, None) if spread() => {
                *report.dropped.entry("not_an_outright_future".into()).or_default() += 1;
                continue;
            }
            (Some(listings), None) if spread() || listings.iter().all(|d| d.class != b'F') => {
                *report.dropped.entry("not_an_outright_future".into()).or_default() += 1;
                continue;
            }
            (None, None) if opts.undefined == Undefined::Drop => {
                *report.dropped.entry("no_definition".into()).or_default() += 1;
                continue;
            }
            // The id has definitions and the bar is of none of them
            // (E-210): it is of a listing the data does not define.
            (Some(_), None) if opts.undefined == Undefined::Drop => {
                *report.dropped.entry("outside_definition".into()).or_default() += 1;
                continue;
            }
            (None, None) => {
                return Err(DataError::Identity(format!(
                    "the bar of instrument {} at {} has no definition: a future's root is its definition's (D-2.4; --undefined drop leaves such bars out and counts them)",
                    b.id,
                    iso(b.t)
                )))
            }
            (Some(listings), None) => {
                return Err(DataError::Identity(format!(
                    "the bar of instrument {}{} at {} is of no definition of the instrument ({}): the vendor gives an id to one contract after another, and a bar is of the listing its symbol names on its day, or without a symbol of the one whose span holds its day (D-2.4, E-210; --undefined drop leaves such bars out and counts them)",
                    b.id,
                    own.map_or(String::new(), |s| format!(" ({})", s)),
                    iso(b.t),
                    listings
                        .iter()
                        .map(|d| format!("{} {} to {}", d.raw_symbol, d.activation.map_or("-".into(), day_of), d.expiration.map_or("-".into(), day_of)))
                        .collect::<Vec<_>>()
                        .join(", ")
                )))
            }
        };
        let d = raw.def(c);
        if d.class != b'F' {
            *report.dropped.entry("not_an_outright_future".into()).or_default() += 1;
            continue;
        }
        by_root.entry(d.root.as_str()).or_default().push((c, b));
    }
    let roll = opts.roll;
    let mut securities: Vec<Security> = Vec::new();
    let mut terms: Vec<Terms> = Vec::new();
    // The rows of each relation, by name.
    #[derive(Default)]
    struct Rows {
        keys: Vec<String>,
        t: Vec<i64>,
        r: Vec<i64>,
        nums: Vec<Vec<f64>>,
        times: Vec<i64>,
        labels: Vec<String>,
        others: Vec<String>,
    }
    let mut series = Rows::default();
    let mut cont = Rows::default();
    let mut sessions_rows = Rows::default();
    let mut point_rows = Rows::default();
    let mut tick_rows = Rows::default();
    let mut commission_rows = Rows::default();
    let mut settle_rows = Rows::default();
    let mut oi_rows = Rows::default();
    let mut spec = Rows::default();
    let mut intervals = BTreeSet::new();
    for (root, mut rbars) in by_root {
        rbars.sort_by_key(|(c, b)| (b.t, *c));
        // A root with session windows keeps the bars inside them (E-176).
        let windows = opts.session_windows.get(root);
        if let Some(w) = windows {
            let before = rbars.len();
            rbars.retain(|(_, b)| window_at(w, b.start).is_some_and(|(open, close)| open <= b.start && b.t <= close));
            *report.dropped.entry("outside_session_window".into()).or_default() += before - rbars.len();
            if rbars.is_empty() {
                continue;
            }
        }
        intervals.extend(rbars.iter().map(|(_, b)| b.t - b.start));
        // Sessions: runs of the root's bars, a gap ending one when it covers
        // the venue's daily break or is long (E-104); under windows, a
        // day's window, open from the window's first instant (E-176).
        let mut sessions: Vec<Session> = Vec::new();
        for (_, b) in &rbars {
            let opened = windows.and_then(|w| window_at(w, b.start)).map(|(open, _)| open);
            match (sessions.last_mut(), opened) {
                (Some(s), Some(open)) if s.open == open => s.close = s.close.max(b.t),
                (_, Some(open)) => sessions.push(Session { open, close: b.t }),
                (Some(s), None) if b.t - s.close <= opts.session_gap || !ends_session(s.close, b.start, opts.session_break) => {
                    s.close = s.close.max(b.t);
                    s.open = s.open.min(b.start);
                }
                (_, None) => sessions.push(Session { open: b.start, close: b.t }),
            }
        }
        let session_of = |t: i64| sessions.partition_point(|s| s.close < t);
        // Per session and contract: its bars, in order.
        let mut per: Vec<BTreeMap<Contract, Vec<&Bar>>> = vec![BTreeMap::new(); sessions.len()];
        for (c, b) in &rbars {
            per[session_of(b.t)].entry(*c).or_default().push(b);
        }
        let expiry = |c: Contract| raw.def(c).expiration.unwrap_or(i64::MAX);
        let volume = |s: usize, c: Contract| -> f64 { per[s].get(&c).map_or(0.0, |v| v.iter().map(|b| b.volume).sum()) };
        let mut held: Vec<Contract> = Vec::with_capacity(sessions.len());
        for (s, here) in per.iter().enumerate() {
            let mut cands: Vec<Contract> = here.keys().copied().collect();
            if let Some(&prev) = held.last() {
                cands.retain(|&c| expiry(c) >= expiry(prev));
            }
            let pick = match roll {
                Roll::Expiry => cands.iter().copied().min_by_key(|&c| (expiry(c), c)),
                // The first session has no session before it: the nearest
                // expiry, as the volume of the session itself is not known
                // until it ends.
                Roll::Volume | Roll::VolumeReturn if s == 0 => cands.iter().copied().min_by_key(|&c| (expiry(c), c)),
                // The volumes compared are the latest session's in which the
                // contract held traded (E-104): a session in which it did not
                // (a fragment, a thin holiday) cannot roll the series to a
                // far month printing alone there, which the rule that a roll
                // never returns to an earlier expiry would then keep.
                // `volume_return` starts from the same pick (E-212).
                Roll::Volume | Roll::VolumeReturn => {
                    let open = sessions[s].open;
                    let prev = held.last().copied();
                    let k = prev.and_then(|p| (0..s).rev().find(|&k| per[k].contains_key(&p))).unwrap_or(s - 1);
                    let live = |c: Contract| expiry(c) >= open && prev.is_none_or(|p| expiry(c) >= expiry(p));
                    let best = per[k].keys().copied().filter(|&c| live(c)).max_by(|&a, &b| {
                        volume(k, a)
                            .partial_cmp(&volume(k, b))
                            .unwrap_or(std::cmp::Ordering::Equal)
                            .then(expiry(b).cmp(&expiry(a)))
                            .then(b.cmp(&a))
                    });
                    let by_volume = match (best, prev) {
                        (Some(b), _) if volume(k, b) > 0.0 => Some(b),
                        // Nothing traded then: stay while the contract held
                        // has not expired.
                        (_, Some(p)) if live(p) => Some(p),
                        // The contract held expired: the nearest live
                        // contract printing now.
                        _ => cands.iter().copied().filter(|&c| expiry(c) >= open).min_by_key(|&c| (expiry(c), c)),
                    };
                    match prev {
                        // `volume_return` (E-212), while the contract held
                        // has not expired: an expired one gives way as above.
                        Some(p) if roll == Roll::VolumeReturn && expiry(p) >= open => {
                            // The sessions before this one, three of them
                            // (fewer at the series' start), each with the
                            // held contract's volume in it, zero where it
                            // did not trade.
                            let before: Vec<(usize, f64)> = (s.saturating_sub(RETURN_SESSIONS)..s).map(|j| (j, volume(j, p))).collect();
                            // The live contract that out-traded the one held
                            // in each of them, among those expiring before
                            // it or among the others: the most traded in the
                            // session before, then the earlier expiry, then
                            // the smaller id.
                            let challenger = |earlier: bool| {
                                per[s - 1]
                                    .keys()
                                    .copied()
                                    .filter(|&c| c != p && (expiry(c) < expiry(p)) == earlier && expiry(c) >= open)
                                    .filter(|&c| before.iter().all(|&(j, v)| volume(j, c) > v))
                                    .max_by(|&a, &b| {
                                        volume(s - 1, a)
                                            .partial_cmp(&volume(s - 1, b))
                                            .unwrap_or(std::cmp::Ordering::Equal)
                                            .then(expiry(b).cmp(&expiry(a)))
                                            .then(b.cmp(&a))
                                    })
                            };
                            // A thin contract does not hand over on one
                            // session. Where the volume rule leaves a
                            // contract that printed fewer than `THIN_BARS`
                            // bars in the session compared, the series
                            // moves only to a contract that out-traded it
                            // through the sessions before, and stays
                            // without one: one session's volume took 6L
                            // from 6LU1 to 6LZ5 in 2011-07, for four years.
                            let thin = per[k].get(&p).map_or(0, |v| v.len()) < THIN_BARS;
                            let pick = match by_volume {
                                Some(c) if c != p && thin => challenger(false).or(Some(p)),
                                pick => pick,
                            };
                            // The way back: a series that stays returns to
                            // a contract expiring before the one held, once
                            // that one out-traded it through the sessions
                            // before.
                            match pick {
                                Some(c) if c == p => challenger(true).or(pick),
                                pick => pick,
                            }
                        }
                        _ => by_volume,
                    }
                }
            };
            match (pick, held.last().copied()) {
                (Some(c), _) => held.push(c),
                // Only contracts expiring before the one held traded this
                // session (a thin deferred month, E-101): the session keeps
                // the contract held and has no bar of it; the series goes on.
                (None, Some(p)) => held.push(p),
                (None, None) => break,
            }
        }
        let sessions = &sessions[..held.len()];
        // The root's grid (A-D53): the smallest decimal exponent at which
        // every price of its bars and the held contracts' tick sizes are
        // integers (a definition's tick can be coarser than the prices
        // traded), at which the gaps, the adjustments and the adjusted
        // prices are computed; a root with a price off every grid takes
        // the `f64` arithmetic (such values are raw exceptions in their
        // blocks, A-D54).
        let grid: Option<u8> = {
            let held_set: BTreeSet<Contract> = held.iter().copied().collect();
            let mut vals: Vec<f64> = rbars.iter().flat_map(|(_, b)| [b.open, b.high, b.low, b.close]).collect();
            vals.extend(held_set.iter().filter_map(|&c| raw.def(c).tick.filter(|t| *t > 0.0)));
            abt_codec::tick::exponent(&vals, abt_codec::tick::Source::F64)
        };
        let p10 = grid.map_or(1.0, |e| abt_agg::exact::pow10(e as u32) as f64);
        let on = |x: f64| -> Option<i64> { grid.and_then(|e| abt_codec::tick::on_grid(x, e)) };
        // The gaps at the rolls, and each session's adjustment: integers on
        // the grid where the prices are, else `f64`.
        let mut gaps = vec![0.0; held.len()];
        let mut gaps_i: Vec<Option<i64>> = vec![Some(0); held.len()];
        let mut rolls = Vec::new();
        let (mut gaps_same_minute, mut gaps_at_or_before, mut gaps_apart) = (0usize, 0usize, Vec::new());
        let mut rolls_back = 0usize;
        for s in 1..held.len() {
            let (o, n) = (held[s - 1], held[s]);
            if o == n {
                continue;
            }
            // The gap at the last session the outgoing contract traded in
            // (it may hold sessions without a bar of its own, E-101).
            let k = (0..s).rev().find(|&k| per[k].get(&o).is_some_and(|v| !v.is_empty())).unwrap_or(s - 1);
            let old: &[&Bar] = per[k].get(&o).map_or(&[], |v| v.as_slice());
            let new: &[&Bar] = per[k].get(&n).map_or(&[], |v| v.as_slice());
            // The two prices (E-213), each with the close of its bar: of the
            // last minute both contracts printed in that session; else the
            // new contract's last close at or before the old one's last bar
            // there, against that bar; else, as before E-213, the old
            // contract's last close against the new one's last of that
            // session, its first open in the roll's session when it did
            // not trade there (E-68, E-101), or its last close before the
            // roll's session when it traded in neither (E-212: one that
            // out-traded, through the sessions before, a contract held
            // without a bar of its own).
            let same = {
                let (mut i, mut j) = (old.len(), new.len());
                let mut found = None;
                while i > 0 && j > 0 {
                    match old[i - 1].t.cmp(&new[j - 1].t) {
                        std::cmp::Ordering::Equal => {
                            found = Some((old[i - 1], new[j - 1]));
                            break;
                        }
                        std::cmp::Ordering::Greater => i -= 1,
                        std::cmp::Ordering::Less => j -= 1,
                    }
                }
                found
            };
            let before = old.last().and_then(|ob| new.iter().rev().find(|nb| nb.t <= ob.t).map(|nb| (*ob, *nb)));
            let ((o_last, o_t), (n_at, n_t)) = match (same, before) {
                (Some((ob, nb)), _) => {
                    gaps_same_minute += 1;
                    ((ob.close, Some(ob.t)), (nb.close, Some(nb.t)))
                }
                (None, Some((ob, nb))) => {
                    gaps_at_or_before += 1;
                    ((ob.close, Some(ob.t)), (nb.close, Some(nb.t)))
                }
                (None, None) => {
                    let o_last = old.last().map_or((f64::NAN, None), |b| (b.close, Some(b.t)));
                    let n_at = match new.last() {
                        Some(nb) => (nb.close, Some(nb.t)),
                        None => match per[s].get(&n).and_then(|v| v.first()) {
                            Some(nb) => (nb.open, Some(nb.start)),
                            None => (0..s).rev().find_map(|j| per[j].get(&n).and_then(|v| v.last())).map_or((f64::NAN, None), |nb| (nb.close, Some(nb.t))),
                        },
                    };
                    (o_last, n_at)
                }
            };
            gaps_i[s] = match (on(n_at), on(o_last)) {
                (Some(a), Some(b)) => Some(a - b),
                _ => None,
            };
            gaps[s] = match gaps_i[s] {
                Some(g) => g as f64 / p10,
                None => n_at - o_last,
            };
            let named = format!("{} {} -> {}", day_of(sessions[s].close), raw.def(o).raw_symbol, raw.def(n).raw_symbol);
            if same.is_none() {
                gaps_apart.push(match (o_t, n_t) {
                    (Some(a), Some(b)) => format!("{}, {} min", named, (b - a).div_euclid(MINUTE)),
                    _ => format!("{}, no price", named),
                });
            }
            if expiry(n) < expiry(o) {
                rolls_back += 1;
            }
            rolls.push(format!("{}, gap {}", named, gaps[s]));
        }
        let mut adjustment = vec![0.0; held.len()];
        let mut adjustment_i: Vec<Option<i64>> = vec![Some(0); held.len()];
        for s in (0..held.len().saturating_sub(1)).rev() {
            adjustment_i[s] = match (adjustment_i[s + 1], gaps_i[s + 1]) {
                (Some(a), Some(g)) => Some(a + g),
                _ => None,
            };
            adjustment[s] = match adjustment_i[s] {
                Some(a) => a as f64 / p10,
                None => adjustment[s + 1] + gaps[s + 1],
            };
        }
        // A price shifted by a session's adjustment: on the grid when both
        // are, divided once.
        let adjusted = |x: f64, s: usize| -> f64 {
            match (adjustment_i[s], on(x)) {
                (Some(0), _) => x,
                (Some(a), Some(xi)) => (xi + a) as f64 / p10,
                _ => x + adjustment[s],
            }
        };
        // What the roll rule is measured by (E-212): the sessions in which
        // the contract held has a bar, and those in which no contract of
        // the root traded more than it.
        let sessions_with_bars = (0..held.len()).filter(|&s| per[s].contains_key(&held[s])).count();
        let sessions_on_most_traded = (0..held.len())
            .filter(|&s| per[s].contains_key(&held[s]) && per[s].keys().all(|&c| volume(s, c) <= volume(s, held[s])))
            .count();
        let root_key = format!("{}.{}.0", root, roll.code());
        // Each contract's own first and last row: its bars' closes.
        let mut own: BTreeMap<Contract, (i64, i64)> = BTreeMap::new();
        for (c, b) in &rbars {
            let e = own.entry(*c).or_insert((b.t, b.t));
            *e = (e.0.min(b.t), e.1.max(b.t));
        }
        // At the session level a contract's rows are stamped at the closes
        // of the sessions it is held in.
        if opts.level == Level::Session {
            for (s, sess) in sessions.iter().enumerate() {
                if let Some(e) = own.get_mut(&held[s]).filter(|_| per[s].contains_key(&held[s])) {
                    e.1 = e.1.max(sess.close);
                }
            }
        }
        let point_of = |c: Contract| -> Option<f64> { opts.point_values.get(root).copied().or(raw.def(c).size) };
        // The root's point value by day, where the configuration gives it
        // one (E-214): the value in force on the day, none before the first.
        let dated = opts.point_series.get(root);
        let point_on = |day: i64| -> Option<f64> {
            let v = dated?;
            let i = v.partition_point(|x| x.0 <= day);
            (i > 0).then(|| v[i - 1].1)
        };
        // A contract's point value as its terms state it, one value: under
        // a dated series the one in force when its terms were first known
        // (the series' first where that is earlier).
        let point_stated = |c: Contract, at: i64| -> Option<f64> {
            match dated {
                Some(v) => point_on(at.div_euclid(DAY) * DAY).or(v.first().map(|x| x.1)),
                None => point_of(c),
            }
        };
        let mut point_values_dated = 0usize;
        // A contract's tick is its definition's, and the root's of `tick_sizes`
        // where the definition states none, never in its place (E-182).
        // The stated one is not read for the root's grid above (A-D53):
        // that grid is for the back-adjustment, and `tick_sizes` moves no price.
        let is_tick = |x: &f64| x.is_finite() && *x > 0.0;
        let stated_tick = opts.tick_sizes.get(root).copied().filter(is_tick);
        let defined_tick = |c: Contract| -> Option<f64> { raw.def(c).tick.filter(is_tick) };
        let (mut ticks_from_definition, mut ticks_stated) = (0usize, 0usize);
        // The day of the root's last tick row, whether that row is the
        // stated tick, and the sessions counted on it.
        let mut tick_day: Option<(i64, bool, usize)> = None;
        let first = rbars.first().map(|(_, b)| b.t).unwrap_or(0);
        // The root's span opens with its first bar, or with its first
        // session's day where that is earlier (a session inside one UTC
        // day): the rows stated at a session's day lie inside it (E-211).
        let listed = sessions.first().map_or(first, |x| first.min(x.close.div_euclid(DAY) * DAY));
        securities.push(Security {
            key: root_key.clone(),
            ticker: root.to_string(),
            from: listed,
            to: None,
        });
        terms.push(Terms {
            key: root_key.clone(),
            class: "future".into(),
            multiplier: match (held.last(), sessions.last()) {
                (Some(&c), Some(x)) if dated.is_some() => point_on(x.close.div_euclid(DAY) * DAY).or(point_of(c)),
                (Some(&c), _) => point_of(c),
                _ => None,
            },
            commission_per_contract: opts.commission,
        });
        for (&c, &(own_first, own_last)) in &own {
            let d = raw.def(c);
            // The contract's key is the vendor's id, over the contract's own
            // span (E-211): from its activation, or its first bar where the
            // definition states none or the bar is earlier, to its
            // expiration, or its last bar where that is later. Another
            // listing of the id, of this root or of another, is another
            // instrument.
            let key = c.0.to_string();
            let first_trade = d.activation.unwrap_or(own_first);
            securities.push(Security {
                key: key.clone(),
                ticker: d.raw_symbol.clone(),
                from: first_trade.min(own_first),
                to: d.expiration.map(|x| x.max(own_last)),
            });
            terms.push(Terms {
                key: key.clone(),
                class: "future".into(),
                multiplier: point_stated(c, first_trade),
                commission_per_contract: opts.commission,
            });
            spec.keys.push(key);
            spec.t.push(first_trade);
            // A contract's terms are known from its first trade.
            spec.r.push(first_trade);
            spec.labels.push(d.root.clone());
            spec.times.push(d.expiration.unwrap_or(i64::MAX));
            // Without a tick of either kind, what the definition holds, as
            // before E-182 (a zero stays a zero).
            let tick = defined_tick(c).or(stated_tick).or(d.tick);
            spec.nums.push(vec![point_stated(c, first_trade).unwrap_or(f64::NAN), tick.unwrap_or(f64::NAN)]);
            spec.others.push(opts.settlement.get(root).cloned().unwrap_or_else(|| "unstated".into()));
            let _ = &d.currency;
        }
        for (s, sess) in sessions.iter().enumerate() {
            let c = held[s];
            let adj = adjustment[s];
            let held_bars: &[&Bar] = per[s].get(&c).map(|v| v.as_slice()).unwrap_or(&[]);
            if opts.level == Level::Session {
                // One bar for the session (E-105): the held contract's first
                // open, highest high, lowest low, last close and summed
                // volume, labelled at the session's close and received with
                // its last bar, as the minutes' `@session` view is.
                if let (Some(first), Some(last)) = (held_bars.first(), held_bars.last()) {
                    let r = held_bars.iter().map(|b| received(b, opts.processing_delay)).max().unwrap_or(sess.close);
                    let high = held_bars.iter().map(|b| adjusted(b.high, s)).fold(f64::NEG_INFINITY, f64::max);
                    let low = held_bars.iter().map(|b| adjusted(b.low, s)).fold(f64::INFINITY, f64::min);
                    let volume: f64 = held_bars.iter().map(|b| b.volume).sum();
                    series.keys.push(root_key.clone());
                    series.t.push(sess.close);
                    series.r.push(r);
                    series.nums.push(vec![adjusted(first.open, s), high, low, adjusted(last.close, s), volume]);
                    cont.keys.push(root_key.clone());
                    cont.t.push(sess.close);
                    cont.r.push(r);
                    cont.others.push(c.0.to_string());
                    cont.nums.push(vec![adj]);
                }
            }
            for b in held_bars.iter().filter(|_| opts.level == Level::Bars) {
                let r = received(b, opts.processing_delay);
                series.keys.push(root_key.clone());
                series.t.push(b.t);
                series.r.push(r);
                series.nums.push(vec![adjusted(b.open, s), adjusted(b.high, s), adjusted(b.low, s), adjusted(b.close, s), b.volume]);
                cont.keys.push(root_key.clone());
                cont.t.push(b.t);
                cont.r.push(r);
                cont.others.push(c.0.to_string());
                cont.nums.push(vec![adj]);
            }
            let last = per[s].get(&c).and_then(|v| v.last()).map(|b| received(b, opts.processing_delay)).unwrap_or(sess.close);
            sessions_rows.keys.push(root_key.clone());
            sessions_rows.t.push(sess.close);
            sessions_rows.times.push(sess.open);
            sessions_rows.r.push(last.max(sess.close + opts.processing_delay));
            let day = sess.close.div_euclid(DAY) * DAY;
            // The venue's statistics of the contract held, for the
            // session's day: the settlement back-adjusted as the bars, the
            // open interest as published; the last received of each.
            for (kind, rows, shifted) in [(STAT_SETTLEMENT, &mut settle_rows, true), (STAT_OPEN_INTEREST, &mut oi_rows, false)] {
                if let Some(st) = raw.stats.iter().filter(|x| x.id == c.0 && x.kind == kind && x.day == day).max_by_key(|x| x.recv) {
                    rows.keys.push(root_key.clone());
                    rows.t.push(sess.close);
                    rows.r.push(st.recv.max(sess.close));
                    rows.nums.push(vec![if shifted { adjusted(st.value, s) } else { st.value }]);
                }
            }
            // The day's point value: the dated series' where the root has
            // one (E-214), else the root's stated one or the contract's.
            let pv = match (dated, point_on(day)) {
                (Some(_), Some(pv)) => {
                    point_values_dated += 1;
                    Some(pv)
                }
                (Some(v), None) if !opts.point_values.contains_key(root) => {
                    return Err(DataError::Malformed(format!(
                        "the point values of {} by day start on {} and its session of {} is before them: state the days before in the series, or a value for the root in `point_values` (E-214)",
                        root,
                        v.first().map_or("no day".into(), |x| day_of(x.0)),
                        day_of(day)
                    )))
                }
                _ => point_of(c),
            };
            if let Some(pv) = pv {
                point_rows.keys.push(root_key.clone());
                point_rows.t.push(day);
                point_rows.r.push(day);
                point_rows.nums.push(vec![pv]);
            }
            // The held contract's minimum price increment (E-102), stated
            // like the point value at the session's day: its definition's,
            // else the root's stated one (E-182).
            let defined = defined_tick(c);
            // Two sessions of a root can close on one day. A stated tick
            // never stands beside a definition's there (two rows of one key
            // that differ, which a store refuses): the day states one tick,
            // the definition's where either session's contract has one.
            let same_day = tick_day.filter(|l| l.0 == day);
            match (same_day, defined) {
                (Some((_, true, n)), Some(tk)) => {
                    *tick_rows.nums.last_mut().expect("the day's tick row") = vec![tk];
                    ticks_stated -= n;
                    ticks_from_definition += n + 1;
                    tick_day = Some((day, false, n + 1));
                }
                (Some((_, stated, n)), None) if stated_tick.is_some() => {
                    match stated {
                        true => ticks_stated += 1,
                        false => ticks_from_definition += 1,
                    }
                    tick_day = Some((day, stated, n + 1));
                }
                _ => {
                    if let Some(tk) = defined.or(stated_tick) {
                        tick_rows.keys.push(root_key.clone());
                        tick_rows.t.push(day);
                        tick_rows.r.push(day);
                        tick_rows.nums.push(vec![tk]);
                        match defined {
                            Some(_) => ticks_from_definition += 1,
                            None => ticks_stated += 1,
                        }
                        tick_day = Some((day, defined.is_none(), same_day.map_or(0, |l| l.2) + 1));
                    }
                }
            }
            if let Some(cm) = opts.commission {
                commission_rows.keys.push(root_key.clone());
                commission_rows.t.push(day);
                commission_rows.r.push(day);
                commission_rows.nums.push(vec![cm]);
            }
        }
        report.roots.insert(
            root.to_string(),
            RootReport {
                contracts: own.len(),
                sessions: held.len(),
                rolls,
                ticks_from_definition,
                ticks_stated,
                sessions_with_bars,
                sessions_on_most_traded,
                rolls_back,
                gaps_same_minute,
                gaps_at_or_before,
                gaps_apart,
                point_values_dated,
            },
        );
    }
    if intervals.len() > 1 {
        return Err(DataError::Malformed(format!("bars of {} intervals in one read; read one schema at a time", intervals.len())));
    }
    report.bars_out = series.keys.len();
    report.first = series.t.iter().min().copied().map(iso);
    report.last = series.t.iter().max().copied().map(iso);
    let col = |rows: &Rows, k: usize| -> ArrayRef { f64s(rows.nums.iter().map(|v| v[k]).collect()) };
    let mut relations = Vec::new();
    for (k, (rel, name)) in [("future.open", "O"), ("future.high", "H"), ("future.low", "L"), ("future.close", "P"), ("future.volume", "V")]
        .into_iter()
        .enumerate()
    {
        relations.push((rel.to_string(), keyed("T", series.keys.clone(), series.t.clone(), vec![(name, col(&series, k))], series.r.clone())?));
    }
    let ts_col = |v: &[i64]| -> ArrayRef { Arc::new(TimestampNanosecondArray::from(v.to_vec())) };
    relations.push((
        "future.session".to_string(),
        keyed(
            "S",
            sessions_rows.keys.clone(),
            sessions_rows.t.clone(),
            vec![("Open", ts_col(&sessions_rows.times))],
            sessions_rows.r.clone(),
        )?,
    ));
    relations.push((
        "future.point_value".to_string(),
        keyed("T", point_rows.keys.clone(), point_rows.t.clone(), vec![("V", col(&point_rows, 0))], point_rows.r.clone())?,
    ));
    relations.push((
        "future.tick".to_string(),
        keyed("T", tick_rows.keys.clone(), tick_rows.t.clone(), vec![("Size", col(&tick_rows, 0))], tick_rows.r.clone())?,
    ));
    if !settle_rows.keys.is_empty() {
        relations.push((
            "future.settlement".to_string(),
            keyed("T", settle_rows.keys.clone(), settle_rows.t.clone(), vec![("P", col(&settle_rows, 0))], settle_rows.r.clone())?,
        ));
    }
    if !oi_rows.keys.is_empty() {
        relations.push((
            "future.open_interest".to_string(),
            keyed("T", oi_rows.keys.clone(), oi_rows.t.clone(), vec![("N", col(&oi_rows, 0))], oi_rows.r.clone())?,
        ));
    }
    if opts.commission.is_some() {
        relations.push((
            "future.commission".to_string(),
            keyed(
                "T",
                commission_rows.keys.clone(),
                commission_rows.t.clone(),
                vec![("C", col(&commission_rows, 0))],
                commission_rows.r.clone(),
            )?,
        ));
    }
    // The registry's relations: which contract each bar is of, and the
    // contracts' terms.
    let ts = DataType::Timestamp(TimeUnit::Nanosecond, None);
    relations.push((
        "continuous".to_string(),
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("root_id", DataType::Utf8, false),
                Field::new("t", ts.clone(), false),
                Field::new("contract_id", DataType::Utf8, true),
                Field::new("adjustment", DataType::Float64, true),
                Field::new("r", ts.clone(), false),
            ])),
            vec![
                Arc::new(StringArray::from(cont.keys.clone())),
                ts_col(&cont.t),
                Arc::new(StringArray::from(cont.others.clone())),
                col(&cont, 0),
                ts_col(&cont.r),
            ],
        )?,
    ));
    relations.push((
        "future_spec".to_string(),
        RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("id", DataType::Utf8, false),
                Field::new("first_trade", ts.clone(), false),
                Field::new("root", DataType::Utf8, true),
                Field::new("expiry", ts.clone(), true),
                Field::new("last_trade", ts.clone(), true),
                Field::new("point_value", DataType::Float64, true),
                Field::new("tick", DataType::Float64, true),
                Field::new("settlement", DataType::Utf8, true),
                Field::new("r", ts.clone(), false),
            ])),
            vec![
                Arc::new(StringArray::from(spec.keys.clone())),
                ts_col(&spec.t),
                Arc::new(StringArray::from(spec.labels.clone())),
                ts_col(&spec.times),
                ts_col(&spec.times),
                col(&spec, 0),
                col(&spec, 1),
                Arc::new(StringArray::from(spec.others.clone())),
                ts_col(&spec.r),
            ],
        )?,
    ));
    let mut attributes = BTreeMap::new();
    if let Some(i) = intervals.iter().next() {
        attributes.insert("calendar".to_string(), calendar_of(*i));
    }
    if opts.level == Level::Session {
        // A day's bar is the trade date's session (A-D46), so a need of
        // `bars @1d` binds it (E-105).
        attributes.insert("calendar".to_string(), "1d".to_string());
        attributes.insert("bars".to_string(), "session".to_string());
    }
    if let Some(d) = &raw.dataset {
        attributes.insert("dataset".to_string(), d.clone());
    }
    attributes.insert("prices".to_string(), "back_adjusted".to_string());
    // The rule that made the series: the key's letter is the vendor's and
    // is one for both volume rules (E-212).
    attributes.insert("roll".to_string(), roll.name().to_string());
    attributes.insert("receipt".to_string(), receipt(&bars, opts));
    Ok((
        Fetched {
            securities,
            terms,
            relations,
            attributes,
            // A contract is its `instrument_id` over its own span (E-211).
            keys: Keys::Listed,
            ..Fetched::default()
        },
        report,
    ))
}

/// A file of point values by day (E-214): a line `ROOT,YYYY-MM-DD,VALUE`
/// for each day a root's value changes, the days of a root in order and
/// each value a positive finite number; empty lines and lines starting with
/// `#` are skipped.
pub fn point_series(path: &Path) -> Result<BTreeMap<String, Vec<(i64, f64)>>, DataError> {
    let text = std::fs::read_to_string(path).map_err(|e| DataError::NotFound(format!("{}: {}", path.display(), e)))?;
    let mut out: BTreeMap<String, Vec<(i64, f64)>> = BTreeMap::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let bad = |want: &str| DataError::Malformed(format!("{} line {}: {} in `{}` (a line is ROOT,YYYY-MM-DD,VALUE)", path.display(), n + 1, want, line));
        let fields: Vec<&str> = line.split(',').map(str::trim).collect();
        let [root, day, value] = fields[..] else { return Err(bad("not three fields")) };
        let day = abt_wire::scalar::parse_timestamp(day)
            .filter(|t| t.rem_euclid(DAY) == 0 && !root.is_empty())
            .ok_or_else(|| bad("no root or no date"))?;
        let value = value.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0).ok_or_else(|| bad("no positive finite value"))?;
        let series = out.entry(root.to_string()).or_default();
        if series.last().is_some_and(|last| last.0 >= day) {
            return Err(bad("a day not after the root's day before"));
        }
        series.push((day, value));
    }
    Ok(out)
}

/// Where the adapter reads from.
#[derive(Clone, Debug, PartialEq)]
pub enum Locator {
    /// DBN or Parquet files: a file, or a directory searched through.
    Files(PathBuf),
    /// The historical API.
    Api(super::http::Historical),
}

/// Databento as a source: its files or its API, read for a request's span.
pub struct Databento {
    locator: Locator,
    opts: Options,
    last: Mutex<Option<(Options, Fetched)>>,
}

impl Databento {
    pub fn new(locator: Locator, opts: Options) -> Databento {
        Databento {
            locator,
            opts,
            last: Mutex::new(None),
        }
    }

    /// The adapter a catalog's source configures (D-7.1): `files` (a path)
    /// or `api` (the historical API's base URL, `https://hist.databento.com`)
    /// with `dataset`, `schema` (`ohlcv-1m`), `symbols` (`ES.FUT,NQ.FUT`),
    /// `stype_in` (`parent`) and `key_env` (the environment variable that
    /// holds the key, `DATABENTO_API_KEY` by default); and `class` (`future`
    /// or `equity`), `processing_delay` (seconds), `roll` (`volume`,
    /// `expiry` or `volume_return`, E-212), `session_gap` (minutes),
    /// `session_break` and
    /// `session_windows` (`ES=09:30-16:00;ZC=10:30-14:15,09:30-14:20@2012-04-09`,
    /// New York time, E-176), `point_values` and `settlement`
    /// (`ZN=1000;ES=cash`), `point_value_series` (a file of
    /// `ROOT,YYYY-MM-DD,VALUE` lines: a root's point value by day, E-214),
    /// `tick_sizes` (`MES=0.25`: a root's minimum price
    /// increment where a definition states none, each a positive finite
    /// number, E-182), `commission`, `from` and `to` (dates).
    pub fn from_settings(settings: &BTreeMap<String, String>) -> Result<Databento, DataError> {
        let bad = |k: &str, v: &str, want: &str| DataError::Malformed(format!("the databento setting `{}` is {}, not `{}`", k, want, v));
        let mut opts = Options::default();
        let mut api = super::http::Historical::default();
        let mut files: Option<PathBuf> = None;
        let pairs = |k: &str, v: &str| -> Result<Vec<(String, String)>, DataError> {
            v.split(';')
                .filter(|x| !x.trim().is_empty())
                .map(|x| {
                    x.split_once('=')
                        .map(|(a, b)| (a.trim().to_string(), b.trim().to_string()))
                        .ok_or_else(|| bad(k, v, "ROOT=VALUE[;ROOT=VALUE...]"))
                })
                .collect()
        };
        let date = |k: &str, v: &str| abt_wire::scalar::parse_timestamp(v).ok_or_else(|| bad(k, v, "a date"));
        let hm = |x: &str| -> Option<i64> {
            let (h, m) = x.trim().split_once(':')?;
            Some((h.parse::<i64>().ok()? * 60 + m.parse::<i64>().ok()?) * MINUTE)
        };
        for (k, v) in settings {
            match k.as_str() {
                "files" => files = Some(PathBuf::from(v)),
                "api" => api.base = v.clone(),
                "dataset" => api.dataset = v.clone(),
                "schema" => api.schema = v.clone(),
                "symbols" => api.symbols = v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect(),
                "stype_in" => api.stype_in = v.clone(),
                "key_env" => api.key_env = v.clone(),
                "class" if v == "future" || v == "equity" => opts.class = v.clone(),
                "class" => return Err(bad(k, v, "future or equity")),
                "undefined" => {
                    opts.undefined = match v.as_str() {
                        "refuse" => Undefined::Refuse,
                        "drop" => Undefined::Drop,
                        _ => return Err(bad(k, v, "refuse or drop")),
                    }
                }
                "processing_delay" => opts.processing_delay = (v.parse::<f64>().map_err(|_| bad(k, v, "a number of seconds"))? * SECOND as f64).round() as i64,
                "roll" => opts.roll = Roll::named(v).ok_or_else(|| bad(k, v, Roll::NAMES))?,
                "session_gap" => opts.session_gap = v.parse::<i64>().map_err(|_| bad(k, v, "a number of minutes"))? * MINUTE,
                "level" => {
                    opts.level = match v.as_str() {
                        "bars" | "minute" => Level::Bars,
                        "session" => Level::Session,
                        _ => return Err(bad(k, v, "bars or session")),
                    }
                }
                "session_break" => opts.session_break = hm(v).ok_or_else(|| bad(k, v, "HH:MM in New York"))?,
                "session_windows" => {
                    let want = "ROOT=HH:MM-HH:MM[,HH:MM-HH:MM@YYYY-MM-DD...] in New York, each window inside 03:00 to 19:00, each after the first from a later date";
                    for (root, list) in pairs(k, v)? {
                        let mut windows: Vec<Window> = Vec::new();
                        for w in list.split(',') {
                            let (span, since) = match w.split_once('@') {
                                Some((span, since)) => (span, Some(since.trim())),
                                None => (w, None),
                            };
                            let (open, close) = span.split_once('-').and_then(|(a, b)| Some((hm(a)?, hm(b)?))).ok_or_else(|| bad(k, w, want))?;
                            let from = match (windows.last(), since) {
                                (None, None) => i64::MIN,
                                (Some(last), Some(d)) => Some(date(k, d)?.div_euclid(DAY)).filter(|&f| f > last.from).ok_or_else(|| bad(k, w, want))?,
                                _ => return Err(bad(k, w, want)),
                            };
                            if !(WINDOW_SPAN.0..close).contains(&open) || close > WINDOW_SPAN.1 {
                                return Err(bad(k, w, want));
                            }
                            windows.push(Window { from, open, close });
                        }
                        opts.session_windows.insert(root, windows);
                    }
                }
                "point_values" => {
                    for (r, x) in pairs(k, v)? {
                        opts.point_values.insert(r, x.parse().map_err(|_| bad(k, &x, "a number"))?);
                    }
                }
                "point_value_series" => opts.point_series = point_series(Path::new(v))?,
                "settlement" => opts.settlement = pairs(k, v)?.into_iter().collect(),
                "tick_sizes" => {
                    for (r, x) in pairs(k, v)? {
                        let tick = x.parse::<f64>().ok().filter(|t| t.is_finite() && *t > 0.0);
                        opts.tick_sizes.insert(r, tick.ok_or_else(|| bad(k, &x, "a positive finite number"))?);
                    }
                }
                "commission" => opts.commission = Some(v.parse().map_err(|_| bad(k, v, "a number"))?),
                "from" => opts.from = Some(date(k, v)?),
                "to" => opts.to = Some(date(k, v)?.saturating_add(DAY - 1)),
                _ => return Err(DataError::Malformed(format!("the databento adapter has no setting `{}`", k))),
            }
        }
        let locator = match (files, api.base.is_empty()) {
            (Some(f), true) => Locator::Files(f),
            (None, false) => Locator::Api(api),
            _ => return Err(DataError::Malformed("a databento source names `files` or `api`, one of them".into())),
        };
        Ok(Databento::new(locator, opts))
    }

    /// A `session_windows` setting (`ES=09:30-16:00;ZC=10:30-14:15,09:30-14:20@2012-04-09`)
    /// read as a source's is, for a reader of the same bars that is not
    /// this adapter (the live gateway's recording, E-187).
    pub fn session_windows(setting: &str) -> Result<BTreeMap<String, Vec<Window>>, DataError> {
        let settings: BTreeMap<String, String> = [("files".to_string(), String::new()), ("session_windows".to_string(), setting.to_string())].into_iter().collect();
        Ok(Databento::from_settings(&settings)?.opts.session_windows)
    }

    /// What the locator holds over the options' window, read and made the
    /// class's relations, with the read's report.
    pub fn read(&self, opts: &Options) -> Result<(Fetched, Report), DataError> {
        let mut raw = Raw::default();
        match &self.locator {
            Locator::Files(p) => raw.add_path(p)?,
            Locator::Api(api) => {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0);
                let (from, to) = (opts.from.unwrap_or(0), opts.to.unwrap_or(now));
                if opts.class == "future" {
                    let defs = api.get_range("definition", from, to)?;
                    raw.add_dbn(&defs, "the definitions of the historical API")?;
                }
                let bars = api.get_range(&api.schema, from, to)?;
                raw.add_dbn(&bars, "the bars of the historical API")?;
            }
        }
        match opts.class.as_str() {
            "equity" => equities(&raw, opts),
            _ => futures(&raw, opts),
        }
    }

    pub fn options(&self) -> &Options {
        &self.opts
    }
}

/// The future relations the adapter provides.
pub const FUTURE_RELATIONS: [&str; 8] = ["open", "high", "low", "close", "volume", "session", "point_value", "tick"];
/// The equity relations.
pub const EQUITY_RELATIONS: [&str; 5] = ["open", "high", "low", "close", "volume"];

impl Adapter for Databento {
    fn vendor(&self) -> &str {
        "databento"
    }

    fn offers(&self) -> Vec<Offer> {
        let relations: &[&str] = if self.opts.class == "equity" { &EQUITY_RELATIONS } else { &FUTURE_RELATIONS };
        let calendar = match &self.locator {
            Locator::Api(a) => a.schema.trim_start_matches("ohlcv-").to_string(),
            Locator::Files(_) => "1m".to_string(),
        };
        vec![Offer {
            class: self.opts.class.clone(),
            relations: relations.iter().map(|r| r.to_string()).collect(),
            calendar,
            from: self.opts.from.map(day_of),
            to: self.opts.to.map(day_of),
            scope: "all".into(),
            has_receipt: false,
            supplies: vec![],
            attributes: BTreeMap::new(),
            instruments: None,
        }]
    }

    fn fetch(&self, req: &FetchRequest) -> Result<Fetched, DataError> {
        let mut opts = self.opts.clone();
        opts.from = Some(opts.from.map_or(req.from, |f| f.max(req.from)));
        opts.to = Some(opts.to.map_or(req.to, |t| t.min(req.to)));
        let cached = self.last.lock().ok().and_then(|l| l.as_ref().filter(|(o, _)| *o == opts).map(|(_, f)| f.clone()));
        let mut got = match cached {
            Some(f) => f,
            None => {
                let (f, _) = self.read(&opts)?;
                if let Ok(mut l) = self.last.lock() {
                    *l = Some((opts, f.clone()));
                }
                f
            }
        };
        // The registry's relations travel with the bars they key.
        got.relations.retain(|(r, _)| req.relations.contains(r) || r == "continuous" || r == "future_spec");
        Ok(got)
    }
}
