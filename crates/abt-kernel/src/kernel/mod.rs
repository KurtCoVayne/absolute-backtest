//! The kernel: evaluation of a checked program over the data its demand
//! binds, in the closed executor loop of section 7. Evaluation is top-down with
//! memoisation; every derived tuple is requested at a bound temporal key, and
//! WF-4 and WF-8 guarantee that every such request terminates.

pub(crate) mod cexpr;
pub(crate) mod col;
pub(crate) mod colops;
pub(crate) mod colplan;
pub mod eval;
pub(crate) mod eval_set;
pub mod rows;
pub mod time;
pub mod value;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use hash::{FxHashMap, FxHashSet};
pub use rows::{RowSlice, Rows};

use crate::check::Program;
use crate::ir::*;
pub mod bind;
pub mod checkpoints;
pub mod events;

pub mod fold;
pub mod hash;
pub mod levels;
pub mod outputs;
pub mod parallel;
pub mod pushdown;
pub(crate) mod reach;
pub mod service;
pub use crate::sim::{Executor, SimExecutor};
pub use bind::{bind, connect_dataset, connect_store, install_provider, install_store_provider, Bound, Connector, DataClient};
pub use events::{Book, EventKind, OrderId, RunEvent};
pub use fold::{Checkpoint, CheckpointEvery, Event, Fold};
pub use value::{Ctor, Decision, Order, OrderKind, Sym, Symbols, Tif, Value};

/// A relation's tuple: its values inline up to four (no allocation for
/// nearly every tuple), on the heap beyond.
pub type Tuple = smallvec::SmallVec<[Value; 4]>;
/// Memo key: relation id, then the key time and the input values.
pub(crate) type MemoKey = (usize, Vec<Value>);
/// The key of an as-of walk's memo: the relation, the atom's bound terms
/// with its time unbound, and the bar walked from (`Kernel::asof_memo`).
pub(crate) type AsofKey = (usize, Vec<Option<Value>>, i64);

/// The memo of derived results, bucketed by the temporal key so that
/// dropping the past costs only what is dropped; the latest old result of
/// each relation read through `asof`, per inputs, is kept apart (a later bar
/// may read it however old), and in a run that keeps its whole history the
/// results no eviction drops (`kept`, E-190).
#[derive(Clone, Default)]
pub(crate) struct Memo {
    by_time: BTreeMap<i64, FxHashMap<MemoKey, Derived>>,
    latest: FxHashMap<(usize, Vec<Value>), (i64, Derived)>,
    /// Of the evicted buckets, the latest tuples of each entity of each
    /// derived relation with one: what a read of an entity's previous row
    /// behind the horizon finds once the stores are trimmed (E-126). An
    /// entity the relation's `latest_block` holds at a later bar is read
    /// there; what is kept here for it is then stale.
    latest_rows: FxHashMap<(usize, Value), (i64, Derived)>,
    /// Of the evicted buckets, the latest result of each such relation that
    /// was in entity order, kept whole: the latest tuples of every entity
    /// it holds, without a regrouping per entity at each barrier. The
    /// entities a later result no longer holds move to `latest_rows`.
    latest_block: FxHashMap<usize, LatestBlock>,
    /// The results no eviction drops (E-190), in a run that keeps its whole
    /// history: those of the relations later bars read at old keys
    /// (`Kernel::memo_pinned`), moved here as their buckets fall behind the
    /// cutoff, and every result derived behind the eviction's last cutoff
    /// (`Kernel::keeps_behind`), which a later bar asked for after its
    /// bucket was dropped and would ask for again. Not E-184's keep of each
    /// entity's latest tuples (`latest_rows`, `latest_block`, `kept_rows`),
    /// which serves a run whose stores are trimmed and keeps nothing here.
    kept: FxHashMap<MemoKey, Derived>,
    len: usize,
    /// The derived results read as columns (the block evaluator), by
    /// relation and bar: each is the result the row memo holds at that key,
    /// so it is counted once, and evicted with it.
    pub(crate) blocks: col::BlockMemo,
}

/// A relation's last evicted result, whole (`Memo::latest_block`).
#[derive(Clone)]
struct LatestBlock {
    /// The bar it was derived at.
    t: i64,
    /// The position of the relation's first entity: the tuples ascend by it.
    entity: usize,
    rows: Derived,
}

impl LatestBlock {
    /// Whether the block holds a tuple of `entity`.
    fn holds(&self, entity: &Value) -> bool {
        self.rows.binary_search_by(|(tu, _)| tu[self.entity].cmp(entity)).is_ok()
    }
}

/// An entity's tuples of `rel` at `t` kept in `latest_rows`, unless it holds
/// the entity's tuples of that bar or a later one: of two results evicted at
/// one bar the first stands.
fn keep_entity_rows(latest_rows: &mut FxHashMap<(usize, Value), (i64, Derived)>, rel: usize, entity: Value, t: i64, rows: impl FnOnce() -> Vec<(Tuple, usize)>) {
    match latest_rows.entry((rel, entity)) {
        std::collections::hash_map::Entry::Occupied(mut slot) => {
            if slot.get().0 < t {
                slot.insert((t, Arc::new(rows())));
            }
        }
        std::collections::hash_map::Entry::Vacant(slot) => {
            slot.insert((t, Arc::new(rows())));
        }
    }
}

impl Memo {
    pub(crate) fn time_of(key: &MemoKey) -> i64 {
        key.1.first().and_then(|v| v.as_time()).unwrap_or(i64::MAX)
    }

    pub(crate) fn get(&self, key: &MemoKey) -> Option<&Derived> {
        let t = Memo::time_of(key);
        if let Some(hit) = self.by_time.get(&t).and_then(|b| b.get(key)) {
            return Some(hit);
        }
        if !self.kept.is_empty() {
            if let Some(hit) = self.kept.get(key) {
                return Some(hit);
            }
        }
        // Before the oldest bucket: only a kept latest result can answer.
        if !self.latest.is_empty() && self.by_time.first_key_value().map(|(k, _)| t < *k).unwrap_or(true) {
            if let Some((kt, d)) = self.latest.get(&(key.0, key.1[1..].to_vec())) {
                if *kt == t {
                    return Some(d);
                }
            }
        }
        None
    }

    pub(crate) fn insert(&mut self, key: MemoKey, d: Derived) {
        if self.by_time.entry(Memo::time_of(&key)).or_default().insert(key, d).is_none() {
            self.len += 1;
        }
    }

    /// A result kept for the run, outside the buckets the eviction drops
    /// (E-190).
    pub(crate) fn keep(&mut self, key: MemoKey, d: Derived) {
        self.kept.insert(key, d);
    }

    /// Whether the result at `key` is kept for the run.
    pub(crate) fn is_kept(&self, key: &MemoKey) -> bool {
        !self.kept.is_empty() && self.kept.contains_key(key)
    }

    pub(crate) fn clear(&mut self) {
        *self = Memo::default();
    }

    /// The oldest bucket held, if any.
    #[cfg(test)]
    pub(crate) fn oldest(&self) -> Option<i64> {
        self.by_time.keys().next().copied()
    }

    /// Every result keyed at `key` or after dropped, with the blocks beside
    /// them, and their keys returned: what a tuple received late at `key`
    /// may contradict (E-181). The results before `key` read nothing at it
    /// and stand, and so does what the eviction kept (`latest`,
    /// `latest_rows`, `latest_block`), which is of bars before every bucket
    /// held; a kept tuple of `key` or after, were there one, is dropped.
    /// Only a run whose stores are trimmed drops so, and such a run keeps
    /// no result for the run (`kept`, E-190: `Kernel::memo_pinned` is empty
    /// and `Kernel::keeps_behind` false there).
    fn drop_from(&mut self, key: i64) -> Vec<MemoKey> {
        debug_assert!(self.kept.is_empty(), "a run whose stores are trimmed kept a result for the run (E-190)");
        self.blocks.drop_from(key);
        let mut keys = Vec::new();
        for (_, bucket) in self.by_time.split_off(&key) {
            self.len -= bucket.len();
            keys.extend(bucket.into_keys());
        }
        self.latest.retain(|_, (t, _)| *t < key);
        self.latest_rows.retain(|_, (t, _)| *t < key);
        self.latest_block.retain(|_, b| b.t < key);
        keys
    }

    /// An entity's latest tuples of `rel` among the evicted buckets, with
    /// their bar: the entity's own tuples, or the relation's last evicted
    /// result whole when that holds the entity at a later bar (the caller
    /// narrows either to its pattern).
    pub(crate) fn latest_row(&self, rel: usize, entity: &Value) -> Option<(i64, &Derived)> {
        let own = self.latest_rows.get(&(rel, entity.clone())).map(|(t, d)| (*t, d));
        match self.latest_block.get(&rel) {
            Some(b) if own.is_none_or(|(t, _)| t < b.t) && b.holds(entity) => Some((b.t, &b.rows)),
            _ => own,
        }
    }

    /// Every result, bucket by bucket (a worker's overlay absorbed).
    pub(crate) fn into_entries(self) -> impl Iterator<Item = (MemoKey, Derived)> {
        self.by_time.into_values().flatten().chain(self.kept)
    }

    pub(crate) fn len(&self) -> usize {
        self.len + self.latest.len() + self.kept.len()
    }

    /// The results an eviction pass weighs (`Kernel::evict_memo`): every
    /// one but those kept for the run.
    pub(crate) fn evictable(&self) -> usize {
        self.len + self.latest.len()
    }

    /// The results kept for the run (`kept`, E-190).
    pub(crate) fn kept_for_run(&self) -> usize {
        self.kept.len()
    }

    /// The tuples kept of the evicted buckets as entities' latest (ERRATA
    /// E-184): what the run holds of each entity behind its horizon. Not
    /// the results kept for the run (`kept_for_run`, E-190).
    pub(crate) fn kept_rows(&self) -> usize {
        self.latest_rows.values().map(|(_, d)| d.len()).sum::<usize>() + self.latest_block.values().map(|b| b.rows.len()).sum::<usize>()
    }

    /// Drop every result keyed before `cutoff`, keeping the latest of each
    /// `keep` relation per inputs, and every result of a `pinned` relation
    /// whole (E-190).
    fn evict_before(&mut self, cutoff: i64, keep: &FxHashSet<usize>, entity_pos: &[Option<usize>], chained: &FxHashSet<usize>, pinned: &FxHashSet<usize>) {
        self.blocks.evict_before(cutoff);
        let recent = self.by_time.split_off(&cutoff);
        let old = std::mem::replace(&mut self.by_time, recent);
        for (t, bucket) in old {
            self.len -= bucket.len();
            for (k, d) in bucket {
                if pinned.contains(&k.0) {
                    self.kept.entry(k).or_insert(d);
                    continue;
                }
                // Per entity, the latest tuples of a temporally recursive
                // relation: a run whose stores are trimmed answers a read of
                // the entity's previous row from here (`Kernel::call`); no
                // other relation is read behind the horizon.
                if let (Some(Some(e)), true) = (entity_pos.get(k.0), chained.contains(&k.0)) {
                    self.keep_latest_rows(k.0, *e, t, &d, k.1.len() == 1);
                }
                if !keep.contains(&k.0) {
                    continue;
                }
                let ins = k.1[1..].to_vec();
                match self.latest.get_mut(&(k.0, ins.clone())) {
                    Some(slot) if slot.0 < t => *slot = (t, d),
                    Some(_) => {}
                    None => {
                        self.latest.insert((k.0, ins), (t, d));
                    }
                }
            }
        }
    }

    /// The tuples of `d`, the result of `rel` at `t` being evicted, become
    /// the latest of each entity they hold, unless tuples of that bar or a
    /// later one are kept for it. `e` is the relation's first entity;
    /// `whole` says the result is the relation's whole cross-section (no
    /// inputs in its key).
    fn keep_latest_rows(&mut self, rel: usize, e: usize, t: i64, d: &Derived, whole: bool) {
        // A cross-section of more than `SORTED_MIN` tuples is in entity
        // order (`Kernel::call`). Later than the block held, it takes its
        // place as it is: every entity it holds reads it from now on, and
        // only the entities the block before held and it lacks are
        // regrouped, each keeping the tuples that block had for it.
        let ascending = whole && d.len() > eval::SORTED_MIN && d.iter().all(|(tu, _)| tu[e].as_equity().is_some()) && d.windows(2).all(|w| w[0].0[e] <= w[1].0[e]);
        if ascending && self.latest_block.get(&rel).is_none_or(|b| b.t < t) {
            let block = LatestBlock { t, entity: e, rows: d.clone() };
            if let Some(prev) = self.latest_block.insert(rel, block) {
                let mut rest = &d[..];
                for run in prev.rows.chunk_by(|a, b| a.0[e] == b.0[e]) {
                    let entity = &run[0].0[e];
                    rest = &rest[rest.iter().take_while(|(tu, _)| tu[e] < *entity).count()..];
                    if rest.first().is_none_or(|(tu, _)| tu[e] != *entity) {
                        keep_entity_rows(&mut self.latest_rows, rel, entity.clone(), prev.t, || run.to_vec());
                    }
                }
            }
            return;
        }
        // Any other result (a few tuples, a result with inputs, one not
        // later than the block held: a bar derived again behind the
        // horizon) is regrouped per entity. An entity the block holds at
        // this bar or a later one keeps the block's tuples.
        let mut by_entity: FxHashMap<Value, Vec<(Tuple, usize)>> = FxHashMap::default();
        for (tu, ri) in d.iter() {
            by_entity.entry(tu[e].clone()).or_default().push((tu.clone(), *ri));
        }
        let block = self.latest_block.get(&rel).filter(|b| b.t >= t);
        for (entity, rows) in by_entity {
            if block.is_some_and(|b| b.holds(&entity)) {
                continue;
            }
            keep_entity_rows(&mut self.latest_rows, rel, entity, t, || rows);
        }
    }

    /// `evict_before` as it was before the last result was kept whole:
    /// every evicted result of a chained relation regrouped per entity.
    /// The oracle of `memo_tests`.
    #[cfg(test)]
    fn evict_before_per_entity(&mut self, cutoff: i64, keep: &FxHashSet<usize>, entity_pos: &[Option<usize>], chained: &FxHashSet<usize>) {
        let recent = self.by_time.split_off(&cutoff);
        let old = std::mem::replace(&mut self.by_time, recent);
        for (t, bucket) in old {
            self.len -= bucket.len();
            for (k, d) in bucket {
                if let (Some(Some(e)), true) = (entity_pos.get(k.0), chained.contains(&k.0)) {
                    let mut by_entity: FxHashMap<Value, Vec<(Tuple, usize)>> = FxHashMap::default();
                    for (tu, ri) in d.iter() {
                        by_entity.entry(tu[*e].clone()).or_default().push((tu.clone(), *ri));
                    }
                    for (ent, rows) in by_entity {
                        match self.latest_rows.get_mut(&(k.0, ent.clone())) {
                            Some(slot) if slot.0 < t => *slot = (t, Arc::new(rows)),
                            Some(_) => {}
                            None => {
                                self.latest_rows.insert((k.0, ent), (t, Arc::new(rows)));
                            }
                        }
                    }
                }
                if !keep.contains(&k.0) {
                    continue;
                }
                let ins = k.1[1..].to_vec();
                match self.latest.get_mut(&(k.0, ins.clone())) {
                    Some(slot) if slot.0 < t => *slot = (t, d),
                    Some(_) => {}
                    None => {
                        self.latest.insert((k.0, ins), (t, d));
                    }
                }
            }
        }
    }
}
pub(crate) type Derived = Arc<Vec<(Tuple, usize)>>;

/// With the stores trimmed, the bars of a calendar the program reads a
/// `rows` window over that may follow a late tuple's bar for the run to
/// derive again what the tuple contradicts (`Kernel::recomputable`, E-181):
/// a group's buffer keeps `ROWS_SLACK` anchored bars beyond its window and
/// its checkpoint's span, so a group cut back by no more bars than that
/// still serves each of them along its canonical walk.
pub(crate) const LATE_ROWS_BARS: usize = eval::ROWS_SLACK - 4;

/// A week: the slack the retention horizon adds to what its lookbacks reach,
/// for a key a rule takes from a tuple (an entity's previous row across a
/// weekend and its holidays) and for a tuple received after its bar
/// (`Kernel::recomputable`).
pub(crate) const LINK_GAP: i64 = 7 * time::DAY;

/// The instances a call left stuck: partial head tuples with their errors.
pub(crate) type StuckSet = Vec<(Vec<Option<Value>>, RunError)>;

/// Heavy state a run shares with its worker kernels for the length of one
/// parallel step (F-5.3, `parallel.rs`): an `Arc` whose exclusive owner between
/// steps is the main kernel. A read derefs to the value; a write takes the
/// `Arc` back, which succeeds exactly when no worker holds a share -- the
/// workers give theirs back before the main thread continues.
pub(crate) struct Shared<T>(Arc<T>);

impl<T> Shared<T> {
    pub(crate) fn new(v: T) -> Shared<T> {
        Shared(Arc::new(v))
    }
    pub(crate) fn share(&self) -> Shared<T> {
        Shared(self.0.clone())
    }
}

impl<T> std::ops::Deref for Shared<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for Shared<T> {
    fn deref_mut(&mut self) -> &mut T {
        Arc::get_mut(&mut self.0).expect("the kernel's shared state is written while a worker holds it (F-5.3)")
    }
}

impl<T: Default> Default for Shared<T> {
    fn default() -> Self {
        Shared::new(T::default())
    }
}

/// A clone is a share: the worker kernels are clones of the main one.
impl<T> Clone for Shared<T> {
    fn clone(&self) -> Self {
        self.share()
    }
}

/// One row of the bundle's security table (data-bundle doc, section 3,
/// "Identity"): the security `id` carried `ticker` from `from` (inclusive)
/// to `to` (exclusive; `None` is still).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Security {
    pub id: Sym,
    pub ticker: String,
    pub from: i64,
    pub to: Option<i64>,
}

/// The instrument a `sessions of "ROOT"` calendar names (ERRATA E-178): the
/// security carrying the root's ticker, as an instruments table resolves
/// it (a vendor's continuous series is the symbol `ES.v.0` and carries
/// `ES`), else the symbol of that name, for a binding with no security
/// table.
pub fn sessions_root(securities: &[Security], symbols: &Symbols, root: &str, as_of: i64) -> Option<Sym> {
    resolve_ticker(securities, root, as_of).ok().or_else(|| symbols.get(root))
}

/// The security carrying `ticker` at `as_of`, in a table; when none does
/// yet, the first to carry it after (E-117): a root of an instruments table
/// that lists after a plan's in-sample end (ETH_N, from 2021, in a study
/// whose in-sample ends in 2017) enters the universe when it lists, and the
/// plan binds.
pub fn resolve_ticker(securities: &[Security], ticker: &str, as_of: i64) -> Result<Sym, String> {
    let carrying = || securities.iter().filter(|s| s.ticker == ticker);
    carrying()
        .find(|s| s.from <= as_of && s.to.map(|to| as_of < to).unwrap_or(true))
        .or_else(|| carrying().filter(|s| s.from > as_of).min_by_key(|s| s.from))
        .map(|s| s.id)
        .ok_or_else(|| {
            format!(
                "`{}` is not a ticker of the bundle as of {} (a ticker literal names the security carrying it at the bundle date)",
                ticker,
                time::format_timestamp(as_of)
            )
        })
}

/// Primitive facts: an environment instance E (section 7).
#[derive(Clone, Debug, Default)]
pub struct Dataset {
    pub symbols: Symbols,
    /// Labels (`Ty::Label`), interned apart from the equities.
    pub labels: Symbols,
    pub facts: BTreeMap<String, Vec<Tuple>>,
    /// Availability time per tuple, parallel to `facts` (data-bundle doc,
    /// section 2): absent for a relation whose tuples are available at their
    /// own bar's close, the labelling convention.
    pub available_at: BTreeMap<String, Vec<i64>>,
    /// The security table: stable ids and their ticker history. Empty for
    /// a dataset without one, where the ticker is the id.
    pub securities: Vec<Security>,
    /// The bundle date a ticker literal resolves at; the last bar when unset.
    pub as_of: Option<i64>,
    /// Contract terms of the securities that are not plain shares (a
    /// future's multiplier and per-contract commission); a security absent
    /// here is a share with multiplier 1.
    pub contracts: BTreeMap<Sym, Contract>,
    /// No reviewer vouched for the data (D-2.1's `reviewed` attribute): a
    /// bundle whose tests have not passed, a loose Parquet directory. A
    /// dataset the generators or a test build is complete by construction.
    pub unreviewed: bool,
    /// The bundle version it was loaded from (the `version` a demand's
    /// `prefer version V` names).
    pub version: Option<String>,
}

/// The contract terms of a security (data-bundle doc, section 3, the
/// security table's contract columns).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Contract {
    /// Currency per point per contract: P&L is quantity x price change x multiplier.
    pub multiplier: f64,
    /// A future: its (back-adjusted) price may be zero or negative.
    pub future: bool,
    /// Commission per contract per side, replacing the per-share schedule.
    pub commission_per_contract: Option<f64>,
    /// An option's terms (D-2.4 `option_spec`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<OptionTerms>,
    /// A futures contract's terms (D-2.4 `future_spec`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub future_spec: Option<FutureSpec>,
}

/// An option's terms (D-2.4 `option_spec`, the kernel's `spec` of K-2.4),
/// adjusted by its underlying's corporate actions from their ex-dates
/// (K-5.5.5) once the book holds it.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OptionTerms {
    pub underlying: Sym,
    pub right: crate::functions::Right,
    pub strike: f64,
    /// The expiry date, at midnight UTC of its day.
    pub expiry: i64,
    pub style: crate::functions::Style,
    /// Settled in cash (an index option) rather than by delivery.
    pub cash: bool,
    /// Settled on the expiry day's opening prints rather than its close.
    pub am: bool,
    /// Units of the underlying a contract delivers.
    pub multiplier: f64,
    pub occ: String,
    /// When the terms were first known.
    pub listed: i64,
}

impl OptionTerms {
    /// The intrinsic value of a unit at the underlying's price `s`.
    pub fn intrinsic(&self, s: f64) -> f64 {
        (self.right.sign() * (s - self.strike)).max(0.0)
    }

    /// The instant the option expires at, which its time to expiry runs to:
    /// the expiry day's open (AM) or its end (PM), ERRATA E-71.
    pub fn expires_at(&self) -> i64 {
        if self.am {
            self.expiry
        } else {
            self.expiry + time::DAY
        }
    }
}

/// A futures contract's terms (D-2.4 `future_spec`).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FutureSpec {
    pub root: String,
    pub expiry: i64,
    pub last_trade: Option<i64>,
    pub point_value: f64,
    /// Settled in cash at expiry rather than by delivery.
    pub cash: bool,
}

impl Default for Contract {
    fn default() -> Contract {
        Contract {
            multiplier: 1.0,
            future: false,
            commission_per_contract: None,
            option: None,
            future_spec: None,
        }
    }
}

impl Dataset {
    pub fn new() -> Dataset {
        Dataset::default()
    }
    pub fn intern(&mut self, name: &str) -> Sym {
        self.symbols.intern(name)
    }
    /// The contract terms of a security (a share's when none were recorded).
    pub fn contract(&self, s: Sym) -> Contract {
        self.contracts.get(&s).cloned().unwrap_or_default()
    }
    pub fn is_future(&self, s: Sym) -> bool {
        self.contracts.get(&s).map(|c| c.future).unwrap_or(false)
    }
    /// Record that security `id` carried `ticker` over `[from, to)`.
    pub fn add_security(&mut self, id: &str, ticker: &str, from: i64, to: Option<i64>) -> Sym {
        let sym = self.symbols.intern(id);
        self.securities.push(Security {
            id: sym,
            ticker: ticker.to_string(),
            from,
            to,
        });
        sym
    }
    /// The last temporal key of any fact.
    pub fn last_bar(&self) -> Option<i64> {
        self.facts.values().flatten().filter_map(|tu| tu.iter().find_map(|v| v.as_time())).max()
    }
    /// The date a ticker literal resolves at: `as_of`, or the last bar.
    pub fn bundle_date(&self) -> Option<i64> {
        self.as_of.or_else(|| self.last_bar())
    }
    /// The security carrying `ticker` at the bundle date (or `as_of`).
    pub fn resolve_ticker(&self, ticker: &str, as_of: Option<i64>) -> Result<Sym, String> {
        let at = as_of.or_else(|| self.bundle_date()).unwrap_or(0);
        resolve_ticker(&self.securities, ticker, at)
    }
    /// Materialise `ticker(A, @T, S)` from the security table over the bars
    /// of `universe` (or of every fact), one row per security and bar in its
    /// interval; without a table every symbol is its own ticker. Replaces
    /// any `ticker` facts present.
    pub fn derive_tickers(&mut self) {
        let mut bars: BTreeSet<i64> = BTreeSet::new();
        let source = if self.facts.contains_key("universe") {
            vec!["universe".to_string()]
        } else {
            self.facts.keys().cloned().collect()
        };
        for rel in &source {
            for tu in &self.facts[rel] {
                bars.extend(tu.iter().find_map(|v| v.as_time()));
            }
        }
        let rows: Vec<(Sym, i64, String)> = if self.securities.is_empty() {
            let mut present: BTreeSet<(Sym, i64)> = BTreeSet::new();
            for rel in &source {
                for tu in &self.facts[rel] {
                    if let (Some(sym), Some(t)) = (tu.iter().find_map(|v| v.as_equity()), tu.iter().find_map(|v| v.as_time())) {
                        present.insert((sym, t));
                    }
                }
            }
            present.into_iter().map(|(sym, t)| (sym, t, self.symbols.name(sym).to_string())).collect()
        } else {
            let mut rows = Vec::new();
            for s in &self.securities {
                for &t in bars.range(s.from..) {
                    if s.to.map(|to| t >= to).unwrap_or(false) {
                        break;
                    }
                    rows.push((s.id, t, s.ticker.clone()));
                }
            }
            rows.sort_by_key(|r| (r.0, r.1));
            rows
        };
        let mut out = Vec::with_capacity(rows.len());
        for (sym, t, ticker) in rows {
            let label = self.labels.intern(&ticker);
            out.push(smallvec::smallvec![Value::Equity(sym), Value::Time(t), Value::Label(label)]);
        }
        self.facts.insert("ticker".to_string(), out);
    }
    pub fn intern_label(&mut self, name: &str) -> Sym {
        self.labels.intern(name)
    }
    /// The spelling of a label value.
    pub fn label_name(&self, v: &Value) -> Option<&str> {
        match v {
            Value::Label(s) => Some(self.labels.name(*s)),
            _ => None,
        }
    }
    /// Add a tuple, from a `Tuple` or from anything that converts into one
    /// (a `Vec<Value>`, which is how the loaders and the tests build theirs).
    pub fn add(&mut self, relation: &str, tuple: impl Into<Tuple>) {
        let tuple: Tuple = tuple.into();
        let key = tuple.iter().find_map(|v| v.as_time());
        let n = self.facts.get(relation).map(|v| v.len()).unwrap_or(0);
        if let Some(avails) = self.available_at.get_mut(relation) {
            // The relation records availability: this tuple's is its bar.
            avails.push(key.unwrap_or(i64::MIN));
        } else if n == 0 {
            // Nothing to record yet.
        }
        self.facts.entry(relation.to_string()).or_default().push(tuple);
    }
    /// Add a tuple available at `avail` (at or after its bar's close); the
    /// relation then records availability for every tuple.
    pub fn add_available(&mut self, relation: &str, tuple: impl Into<Tuple>, avail: i64) {
        let tuple: Tuple = tuple.into();
        if !self.available_at.contains_key(relation) {
            let existing: Vec<i64> = self
                .facts
                .get(relation)
                .map(|tus| tus.iter().map(|tu| tu.iter().find_map(|v| v.as_time()).unwrap_or(i64::MIN)).collect())
                .unwrap_or_default();
            self.available_at.insert(relation.to_string(), existing);
        }
        self.available_at.get_mut(relation).unwrap().push(avail);
        self.facts.entry(relation.to_string()).or_default().push(tuple);
    }
    /// Whether any relation records availability apart from its bars.
    pub fn has_availability(&self) -> bool {
        !self.available_at.is_empty()
    }
    pub fn availability_of(&self, relation: &str) -> Option<&[i64]> {
        self.available_at.get(relation).map(|v| v.as_slice())
    }
    /// When tuple `i` of `relation` is available: its recorded time, or the
    /// close of its bucket at `res` (its own bar).
    pub fn available(&self, relation: &str, i: usize, key: i64, res: Resolution) -> i64 {
        match self.available_at.get(relation).and_then(|v| v.get(i)) {
            Some(&a) if a != i64::MIN => a,
            _ => time::bucket_range(res, key).1.max(key),
        }
    }
}

/// What the executor does when a fill would borrow: cash would go negative,
/// or gross exposure (Σ |position| × price) would exceed equity (section 6,
/// executor policy). Orders that reduce exposure are never leverage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum OnLeverage {
    /// Halt the run naming the bar, the decision and its rule.
    #[default]
    Halt,
    /// Drop the order with a reason and continue.
    Reject,
    /// Fill it; cash may go negative.
    Allow,
}

/// What the executor does with a `sell` larger than the long position or a
/// `cover` larger than the short (an order that would cross zero).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum OnOversize {
    #[default]
    Halt,
    /// Fill up to the position and drop the remainder with a reason.
    Clamp,
    /// Fill the signed order; the position crosses zero.
    Allow,
}

/// What the executor does when equity at the execution bar is not positive
/// while orders are pending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum OnRuin {
    #[default]
    Halt,
    /// Continue: `target_weight` sizes from an equity of zero (a positive
    /// weight targets flat) and the other policies still apply.
    Continue,
}

/// Rounding of every order quantity (section 6, executor policy). The
/// type system keeps `Quantity<Shares>` real-valued; this is the one place
/// a contract size could later apply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum Lot {
    /// Truncate toward zero to whole shares; an order that rounds to zero
    /// makes neither a fill nor a drop.
    #[default]
    Whole,
    Fractional,
}

impl std::str::FromStr for OnLeverage {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "halt" => Ok(OnLeverage::Halt),
            "reject" => Ok(OnLeverage::Reject),
            "allow" => Ok(OnLeverage::Allow),
            _ => Err(format!("`{}` is not one of halt, reject, allow", s)),
        }
    }
}

impl std::str::FromStr for OnOversize {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "halt" => Ok(OnOversize::Halt),
            "clamp" => Ok(OnOversize::Clamp),
            "allow" => Ok(OnOversize::Allow),
            _ => Err(format!("`{}` is not one of halt, clamp, allow", s)),
        }
    }
}

impl std::str::FromStr for OnRuin {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "halt" => Ok(OnRuin::Halt),
            "continue" => Ok(OnRuin::Continue),
            _ => Err(format!("`{}` is not one of halt, continue", s)),
        }
    }
}

impl std::str::FromStr for Lot {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "whole" => Ok(Lot::Whole),
            "fractional" => Ok(Lot::Fractional),
            _ => Err(format!("`{}` is not one of whole, fractional", s)),
        }
    }
}

/// What the executor does when, at a bar's mark, equity is positive but
/// below the maintenance margin of gross exposure (a margin call).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum OnMarginCall {
    #[default]
    Halt,
    /// Sell the fraction of every position that restores maintenance, at
    /// the bar's close plus commission and fee; the fills are flagged forced.
    Liquidate,
    /// Carry on; the run reports how many calls it ignored.
    Allow,
}

impl std::str::FromStr for OnMarginCall {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "halt" => Ok(OnMarginCall::Halt),
            "liquidate" => Ok(OnMarginCall::Liquidate),
            "allow" => Ok(OnMarginCall::Allow),
            _ => Err(format!("`{}` is not one of halt, liquidate, allow", s)),
        }
    }
}

/// A borrow bucket (data-bundle doc, section 5, shorting and borrow
/// availability): instruments whose average daily volume is below
/// `adv_below` (and not below the previous bucket's) pay `fee_bps` a year
/// on their short notional, or cannot be shorted at all.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BorrowBucket {
    /// Infinity for the last bucket (JSON has no infinity: it is stored as null).
    #[serde(with = "infinite_as_null")]
    pub adv_below: f64,
    pub fee_bps: f64,
    pub shortable: bool,
}

/// A corporate action or delisting the executor applied to the book
/// (data-bundle doc, section 4: splits adjust positions on the ex-date,
/// dividends are credited on the pay date, a delisted name is force-closed
/// at its last trade with a haircut by reason).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Action {
    Split {
        factor: f64,
    },
    /// `amount` a share on `shares` held at the ex-date, credited at the pay date.
    Dividend {
        amount: f64,
        shares: f64,
    },
    Delisting {
        reason: String,
        haircut: f64,
    },
    /// `amount` a share on `shares` held at the ex-date, reinvested at the
    /// ex-date close in `added` shares of the same name.
    Reinvest {
        amount: f64,
        shares: f64,
        added: f64,
    },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ActionRecord {
    pub t: i64,
    pub equity: Sym,
    pub action: Action,
    /// The cash the action moved (a cashed fraction, a dividend, the
    /// proceeds of a forced close).
    pub cash: f64,
}

/// What the evaluator did, for tests of its incremental state.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct KernelStats {
    /// Windowed aggregations evaluated.
    pub window_calls: usize,
    /// Bars whose rows a windowed aggregation solved (once per group with the cache).
    /// This and the two below say how the windows were computed, not what
    /// the run derived: an evaluator that reads a window without the
    /// per-group cache counts none. Like the clocks, they are not stored
    /// (ERRATA E-165): `--timing` reads them from the result in process.
    #[serde(skip)]
    pub window_bars_solved: usize,
    /// Windowed aggregation groups the cache holds.
    #[serde(skip)]
    pub window_groups: usize,
    /// Bars' rows the cache holds now.
    #[serde(skip)]
    pub window_rows_cached: usize,
    /// Tuples that arrived after their bar closed (the fold only).
    pub late_tuples: usize,
    /// Derived results held in the memo at the end of the run.
    #[serde(default)]
    pub memo_entries: usize,
    /// Instances that met a partial operation and were excluded by a later
    /// literal (Kleene conjunction: never a halt).
    #[serde(default)]
    pub excluded_after_undefined: usize,
    /// Rule applications cut across the worker kernels, and the rows they cut.
    #[serde(default)]
    pub parallel_steps: usize,
    #[serde(default)]
    pub parallel_rows: usize,
    /// Seconds the main thread spent inside cut steps (workers running).
    #[serde(skip)]
    pub parallel_secs: f64,
    /// Live incremental window groups (`rows_state`), the main kernel's and
    /// the workers' together at the end of the run.
    #[serde(default)]
    pub rows_state_groups: usize,
    /// Stored rows dropped behind the retention horizon.
    #[serde(default)]
    pub trimmed_rows: usize,
    /// With the stores trimmed, the reads of a derived relation with its
    /// entity bound at a bar behind the horizon, which nothing derives: each
    /// is answered from the tuples the eviction kept for the entity
    /// (`Kernel::call`, the walk's anchor). `horizon_misses` are those
    /// answered with nothing, the entity having no tuple kept at that bar:
    /// where the whole history may have derived one (ERRATA E-134, open).
    /// Zero in a run that keeps its history. A row of the report's `stats`,
    /// which is replaced and not held to its first writing (E-180).
    #[serde(default)]
    pub horizon_reads: usize,
    #[serde(default)]
    pub horizon_misses: usize,
    /// What the run keeps of each entity behind its horizon at its end
    /// (ERRATA E-184): the derived tuples kept as entities' latest
    /// (`Memo::latest_rows` and the blocks kept whole), and the stored rows
    /// kept at entities' anchors (`Store::anchored`). They follow the history
    /// kept, so they are in process only (`--timing`), like the clocks.
    #[serde(skip)]
    pub kept_entity_rows: usize,
    #[serde(skip)]
    pub kept_anchor_rows: usize,
    /// Seconds in the fold's phases: the stream's tuples met at the door and
    /// stored (one clock a batch: its time less its barriers and checkpoints),
    /// the barriers' fills, decisions and executor steps, and the wait for the
    /// next batch. Every `*_secs` field is wall-clock time, so none is
    /// serialised: the stats are a row of the run's `report` output and a
    /// part of its checkpoints, and two runs of one program over one
    /// binding, made with the same options, write the same bytes (E-133;
    /// the counters that follow the thread count or the history kept are
    /// its open part).
    #[serde(skip)]
    pub insert_secs: f64,
    #[serde(skip)]
    pub fill_secs: f64,
    #[serde(skip)]
    pub decide_secs: f64,
    #[serde(skip)]
    pub exec_secs: f64,
    #[serde(skip)]
    pub wait_secs: f64,
    /// Seconds in the recursive relations' warm-up, the trim of the stores
    /// and the memo's eviction.
    #[serde(skip)]
    pub warm_secs: f64,
    #[serde(skip)]
    pub trim_secs: f64,
    #[serde(skip)]
    pub evict_secs: f64,
    /// Running-sums windows built at the bar asked for because the buffer
    /// no longer held the checkpoint's window (a departure from the
    /// canonical walk; zero in a run whose groups are asked for in order).
    #[serde(default)]
    pub window_noncanonical: usize,
    /// Rows-window requests behind a group's last bar (a query after the
    /// run), each served from a buffer rebuilt by walking back from its bar.
    #[serde(default)]
    pub window_backward: usize,
    /// Aggregate literals answered by the data layer's pass (K-4.5).
    #[serde(default)]
    pub pushed_answers: usize,
    /// Rows-window conjunctions not solved over a block because no row of
    /// it would have read the result (`eval::prefetch_rows_window`). It
    /// follows the evaluator and the thread count, not the run, so it is
    /// not serialised (E-133).
    #[serde(skip)]
    pub prefetch_skipped: usize,
    /// The rows window groups walked back from their first call
    /// (`eval::Kernel::rows_walk`), and the bars the walks visited: a
    /// measure of the run's work, never stored.
    #[serde(skip)]
    pub rows_walks: usize,
    #[serde(skip)]
    pub rows_walked_bars: usize,
    /// The process's resident set in MB when the stream reached its first
    /// barrier, and its peak until then (`fold::resident_mb`): what the
    /// binding, the preconditions and the first batch hold before anything
    /// is derived. The machine's, so not serialised (E-133).
    #[serde(skip)]
    pub rss_at_first_barrier_mb: Option<f64>,
    #[serde(skip)]
    pub peak_rss_at_first_barrier_mb: Option<f64>,
    /// Tuples the stream delivered, of every relation, kept or not (the
    /// fold counts them at its door; the rows the executor and the kernel
    /// write into the stores themselves are not among them): what
    /// `--timing` prints as `tuples=` for a served run.
    #[serde(default)]
    pub received_rows: usize,
    /// Of those, the tuples keyed before what the run's window can reach,
    /// which the fold counted and did not keep (ERRATA E-183). They follow
    /// the window, which is the run's, but say how the run was held, not
    /// what it derived: in process only, like the clocks.
    #[serde(skip)]
    pub unreached_rows: usize,
    /// Seconds turning the stream's event batches into the kernel's tuples
    /// (`bind::Decoder::events`); `wait_secs` is the time blocked on the
    /// next batch, which is the data layer's merge and the transport.
    #[serde(skip)]
    pub decode_secs: f64,
    /// Seconds of a run outside its fold (`replay_observed`): the binding
    /// resolved, the preconditions checked, the pushed aggregates asked of
    /// the data layer, the subscription opened, and, after the last
    /// barrier, the ledgers and the outputs written. `stream_secs` is the
    /// whole stream loop, the fold's phases and its per-event bookkeeping.
    #[serde(skip)]
    pub bind_secs: f64,
    #[serde(skip)]
    pub check_secs: f64,
    #[serde(skip)]
    pub push_secs: f64,
    #[serde(skip)]
    pub open_secs: f64,
    #[serde(skip)]
    pub stream_secs: f64,
    #[serde(skip)]
    pub write_secs: f64,
    /// Seconds the phases above left without a name. Outside the stream
    /// loop: the kernels built (the probe a truncated stream resolves its
    /// literals on, and the run's own) and the stream's specification made
    /// with its calendars put. Inside it: the invariants checked and the
    /// observed relations read at each barrier, and `loop_other_secs`, what
    /// is left of `stream_secs` once every phase of the fold is taken from
    /// it (the rest of a barrier, the checkpoints, the progress reports).
    /// After the run: `post_secs`, what the command does with the kernel
    /// before it prints (`cli::run_keeping`: the coverage report and its
    /// explanations, the ledger, the state tables).
    #[serde(skip)]
    pub build_secs: f64,
    #[serde(skip)]
    pub spec_secs: f64,
    #[serde(skip)]
    pub inv_secs: f64,
    #[serde(skip)]
    pub observe_secs: f64,
    #[serde(skip)]
    pub post_secs: f64,
    #[serde(skip)]
    pub loop_other_secs: f64,
    /// The seconds the fold spent at each barrier of the decision calendar
    /// inside the run's window, in the stream's order: the fills, the marks,
    /// the decision, the executor's take, the invariants, the observation
    /// and the trimming, without the insertion of the bar's tuples. It is
    /// what the kernel adds between a bar's barrier and its decisions (A-7.3,
    /// "barrier to decision"). In process only, like the clocks (E-133).
    #[serde(skip)]
    pub barrier_secs: Vec<f32>,
    /// Of `barrier_secs`, the barriers at which a decision was scheduled.
    #[serde(skip)]
    pub decision_barrier_secs: Vec<f32>,
}

/// What the evaluator derived for one relation over a run: how many times
/// it was asked for (one call per bar and input tuple that some rule or the
/// decision needed), how many of those calls derived at least one tuple, and
/// the tuples derived in all. A derived relation with calls and no tuples was
/// demanded and never held: the empty link the never-fired report names.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RelationCoverage {
    pub name: String,
    /// `true` for a relation defined by rules; a primitive's counts are of lookups.
    pub derived: bool,
    pub calls: usize,
    pub nonempty: usize,
    pub tuples: usize,
    /// A stored relation the run read through its levels alone: the stream
    /// counted its tuples and carried none (08-levels, L-7.1), so `tuples`
    /// counts only the rows of the buckets no level answered (a session's,
    /// L-10.3) and says nothing of what the data holds.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub on_levels: bool,
}

/// Serde for an `f64` that may be infinite (JSON has no infinity): null
/// stands for +∞.
mod infinite_as_null {
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(x: &f64, s: S) -> Result<S::Ok, S::Error> {
        if x.is_finite() {
            s.serialize_some(x)
        } else {
            s.serialize_none()
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        Ok(Option::<f64>::deserialize(d)?.unwrap_or(f64::INFINITY))
    }
}

/// Interest and fees accrued over a run, between consecutive decision bars
/// at the configured annual rates over calendar time.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FundingSummary {
    pub cash_interest: f64,
    pub margin_interest: f64,
    pub borrow_fees: f64,
    pub short_rebate: f64,
}

/// The book at a bar's mark, before that bar's decisions (K-5.1, the
/// book-level row of `kernel.<run>.book`).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ExposureRecord {
    pub t: i64,
    pub cash: f64,
    /// Σ |position| · price.
    pub gross: f64,
    /// Σ position · price.
    pub net: f64,
    /// The NAV: cash, the marked positions and the receivables.
    pub equity: f64,
    /// gross / equity (0 when equity is not positive).
    pub leverage: f64,
    /// Dividends gone ex and not yet paid.
    #[serde(default)]
    pub receivables: f64,
    /// What a weight is a fraction of: the equity, or the fixed capital.
    #[serde(default)]
    pub capital: f64,
    /// The requirement of the leverage model at the mark (K-5.6 `approx`
    /// until the margin models land): gross over the gross multiple to
    /// open, the maintenance fraction of gross to hold.
    #[serde(default)]
    pub margin_initial: f64,
    #[serde(default)]
    pub margin_maintenance: f64,
    /// K-5.1's variation account: the variation of the futures margined
    /// daily since their last settlement, Σ Q · (mark − reference) · point
    /// value, which the NAV counts (ERRATA E-73).
    #[serde(default)]
    pub variation: f64,
    /// The margin model the requirement is from: the one every holding's
    /// came from, `mixed` when they differ, `approx` for the leverage
    /// model's (E-73).
    #[serde(default)]
    pub margin_source: String,
}

/// One holding of the book at a bar's mark (K-5.1, an instrument's row of
/// `kernel.<run>.book`).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct HoldingRecord {
    pub t: i64,
    pub instrument: Sym,
    pub position: f64,
    pub avg_cost: f64,
    /// The price the holding is marked at, and whether the bar has it
    /// (`price`) or it is the last one seen (`stale`); `None` when the
    /// instrument has had no price yet.
    pub mark: Option<f64>,
    pub mark_source: String,
    /// An option's underlying and Greeks at the mark (E-73); `None` for any
    /// other instrument.
    #[serde(default)]
    pub option: Option<OptionHolding>,
}

/// What a holding of an option adds to its row (Q-3.1, ERRATA E-73): its
/// underlying and the underlying's price at the bar, its expiry date and
/// multiplier, and its Greeks as the `greeks` relation holds them at the
/// bar, `[IV, Delta, Gamma, Theta, Vega, Rho]` with theta per year and vega
/// per unit of volatility (`None` where the model has none).
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OptionHolding {
    pub underlying: Sym,
    pub spot: Option<f64>,
    pub expiry: i64,
    pub multiplier: f64,
    pub greeks: Option<[f64; 6]>,
}

fn pushdown_on() -> bool {
    true
}

fn one_thread() -> usize {
    1
}

fn parallel_min_rows_default() -> usize {
    64
}

fn memo_min_default() -> usize {
    200_000
}

/// Executor configuration: part of the kernel, not of the program (section 6).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct ExecConfig {
    /// The starting cash, and under fixed-base accounting the capital every
    /// weight is a fraction of.
    pub initial_cash: f64,
    /// Accounting (data-bundle doc, section 5): off (the default), the book
    /// is a fixed base of `initial_cash`: `target_weight` sizes against it,
    /// leverage is measured against it, and a bar's return is the change in
    /// NAV over it, so profits are not reinvested; on, weights size against
    /// the book's equity and returns compound.
    #[serde(default)]
    pub compounding: bool,
    /// Fixed slippage applied to the fill price, in basis points, against
    /// the order; added to the volatility-scaled part.
    pub slippage_bps: f64,
    /// Volatility-scaled slippage (data-bundle doc, section 5): the fill
    /// price moves against the order by `slippage_vol_mult` times the
    /// instrument's realized volatility, the sample standard deviation of
    /// its log returns over the last `vol_window` bars ending at the fill
    /// bar; with fewer than `vol_min_obs` returns only the fixed part applies.
    pub slippage_vol_mult: f64,
    pub vol_window: usize,
    pub vol_min_obs: usize,
    /// Commission per share, subject to a per-order minimum.
    pub commission_per_share: f64,
    /// Commission in basis points of the traded notional, on both sides
    /// (0 by default), added to the per-share schedule.
    #[serde(default)]
    pub commission_bps: f64,
    pub commission_min_per_order: f64,
    /// Regulatory fee on the notional of sells (and shorts), in basis points.
    pub fee_bps_on_sells: f64,
    /// Liquidity (data-bundle doc, section 5): a fill is at most
    /// `participation_cap` times the bar's volume (0 is no cap); a delta
    /// order's remainder expires, a target's re-issues itself at the next
    /// bars until reached or superseded. Impact moves the fill price against
    /// the order by `impact_coef` times the square root of the filled
    /// quantity over average daily volume (the mean bar volume over the
    /// `adv_window` bars ending at the fill bar); 0 is no impact. A fill
    /// above `participation_warn` of bar volume is reported on the run.
    pub participation_cap: f64,
    pub impact_coef: f64,
    pub adv_window: usize,
    pub participation_warn: f64,
    /// Primitive relation that supplies bar volumes; `None` picks a
    /// `Quantity<Shares>`-valued primitive, preferring one named `volume`.
    pub volume_relation: Option<String>,
    /// Margin (data-bundle doc, section 5, leverage): gross exposure may not
    /// exceed `max_gross` times equity after a fill, and cash may not go
    /// below −(max_gross − 1) times equity (1 is no borrowing, the default;
    /// 2 is Reg T's 50% initial margin, see `ExecConfig::reg_t`); what the
    /// `on_leverage` policy judges. At every bar's mark, positive equity
    /// below `maintenance_margin` times gross is a margin call, judged by
    /// `on_margin_call`. Infinity under `leverage unconstrained` (stored as
    /// null).
    #[serde(with = "infinite_as_null")]
    pub max_gross: f64,
    pub maintenance_margin: f64,
    pub on_margin_call: OnMarginCall,
    /// Funding, as annual rates accrued over the calendar time between
    /// consecutive decision bars: positive cash earns `cash_rate` (0 under
    /// `financing cash 0`, warned), a debit pays `margin_rate`, short notional pays its borrow
    /// bucket's fee and earns `short_rebate`.
    pub cash_rate: f64,
    pub margin_rate: f64,
    pub short_rebate: f64,
    /// Borrow buckets by average daily volume, ascending `adv_below`, the
    /// last unbounded; an instrument whose ADV is unknown is in the last.
    pub borrow: Vec<BorrowBucket>,
    /// The bundle date a ticker literal resolves at (data-bundle doc,
    /// section 3); the dataset's own, or its last bar, when `None`.
    pub as_of: Option<i64>,
    /// Keep, per windowed aggregation group, the rows of every bar solved,
    /// so that a rolling feature solves each bar once (data-bundle doc,
    /// section 2, "State"); off only to prove the cache exact.
    pub window_cache: bool,
    /// Push eligible aggregate literals down to the data layer's pass (K-4.5);
    /// off only to compare the two (`--no-pushdown`, G3). Not part of the
    /// configuration's identity: both give the same bits (D-6.1).
    #[serde(skip, default = "pushdown_on")]
    pub pushdown: bool,
    /// Deliver a pushed literal's answers in the stream where the pass
    /// proves no input row late, read with no local window (ERRATA E-157);
    /// off only to compare the two. Not part of the configuration's
    /// identity: both give the same bits.
    #[serde(skip, default = "pushdown_on")]
    pub deliver: bool,
    /// A session's run, live or the replay of its recording, reads the
    /// levels its stream makes at each decision barrier and no row of a
    /// relation only they read (08-levels, L-10; ERRATA E-226). The run
    /// sets it from the two switches above, which it then turns off for
    /// what else they govern (E-69): a pushed aggregate answered as a table
    /// is the bucket's end's, not the barrier's instant's. Not part of the
    /// configuration's identity: both give the same bits.
    #[serde(skip)]
    pub session_levels: bool,
    /// Read the universe's view on a coarser calendar at each bucket's last
    /// bar where the universe holds on in every bucket (08-levels L-9.3,
    /// rewrite R10); off only to compare the two (`--no-pushdown`). It
    /// reads nothing of the data layer, so a session's run keeps it. Not
    /// part of the configuration's identity: both give the same bits
    /// (Proposition L-9.3).
    #[serde(skip, default = "pushdown_on")]
    pub last_bar: bool,
    /// A rows window asked at a bar behind its group's last bar is served
    /// from the group's state, extended below it where the walk a new group
    /// makes would reach further (06-performance 3.5, ERRATA E-237); off
    /// only to compare the two. Not part of the configuration's identity:
    /// both give the same bits (06-performance, Propositions 3.3 and 3.4).
    #[serde(skip, default = "pushdown_on")]
    pub rows_backward: bool,
    /// Solve rule bodies over blocks of bindings (the set evaluator, M-8)
    /// rather than one environment at a time; off only to compare the two
    /// (`--evaluator tuple`, `tests/eval_set.rs`). Not part of the
    /// configuration's identity: both give the same bits.
    #[serde(skip, default = "pushdown_on")]
    pub set_eval: bool,
    /// Under the set evaluator, derive a relation that has a plan over
    /// columns (`colplan.rs`) a whole bar at a time, declining to the rules
    /// wherever the plan cannot do exactly what they do (`--evaluator
    /// block`, ERRATA E-150). Not part of the configuration's identity:
    /// both give the same bits (`tests/eval_set.rs`).
    #[serde(skip)]
    pub block_eval: bool,
    /// A test switch of the block evaluator: every derived relation the
    /// rules derive whose result has columns is served as tuples built
    /// back from its columns (the identity plan), so that the suites hold
    /// the columns' round trip and their memo to the row path's results.
    #[serde(skip)]
    pub block_identity: bool,
    /// Worker kernels for the entity-local rules (F-5.3): `1` is one thread,
    /// `0` the machine's cores up to four. The result does not depend on it,
    /// so it is not part of the configuration's identity (D-6.1), nor are
    /// `parallel_min_rows` and `trim_stores`.
    #[serde(skip, default = "one_thread")]
    pub threads: usize,
    /// Rows a rule must bind after its first literal before it is cut across
    /// the workers (below it the fan-out costs more than the rows). The
    /// suites set it to 1 so that every entity-local rule takes the cut.
    #[serde(skip, default = "parallel_min_rows_default")]
    pub parallel_min_rows: usize,
    /// Drop the stored rows no reader can reach any more at every barrier
    /// (the retention horizon of 06-performance 3.1): what the windows,
    /// lags, as-of reads and the executor look back over is kept, the rest
    /// goes. Off for a kernel that is read after its run (a ledger, the
    /// state tables, a query at an old bar).
    #[serde(skip)]
    pub trim_stores: bool,
    /// With `trim_stores`: halt at the first read behind the horizon the
    /// run cannot answer as its whole history would (a derived relation
    /// read where its results were evicted and no tuple was kept, a walk
    /// back over bars whose rows were dropped), saying so in the words the
    /// query layer reads (`abt_wire::BEHIND_WINDOW`), instead of answering
    /// with nothing and counting it (`KernelStats::horizon_misses`). What a
    /// run made through the kernel service sets (ERRATA E-180), and `abt
    /// run` (E-184, amended Nov 30): the plan executor, and `abt run`, then
    /// make the run again with its whole history (`abt run
    /// --halt-behind-window` leaves it halted, exit 1). Off, the read is
    /// counted and the run goes on (the tests that measure the misses). Not
    /// part of the identity.
    #[serde(skip)]
    pub halt_behind_window: bool,
    /// Memo entries below which no eviction pass runs (200,000; the suites
    /// set 0 to evict at every barrier). Not part of the identity.
    #[serde(skip, default = "memo_min_default")]
    pub memo_min: usize,
    /// The pre-trade limits of the execution block (K-3.5).
    #[serde(default)]
    pub limits: Vec<crate::check::Limit>,
    /// The execution block's `late reject` (K-6.3): a live run drops the
    /// decisions of a bar evaluated after its deadline.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub late_reject: bool,
    /// The memory the derived state may take (K-4.6, `--memory-budget`);
    /// half the machine's memory when unset. Not part of the identity.
    #[serde(skip)]
    pub memory_budget: Option<u64>,
    /// A fault made deliberately at a bar, for the acceptance tests of the
    /// invariants (G7): the clause whose check it trips, and the bar.
    #[serde(skip)]
    pub inject: Option<(String, i64)>,
    /// Rolling `mean`, `sum`, `std`, `cov`, `corr` and `ols_slope` over a rows
    /// window from sliding sums (compensated, shifted, rebuilt exactly every
    /// N rows): O(1) a bar instead of O(N), equal to the exact two-pass
    /// formulas to rounding (about 1e-12 relative), not to the bit. A
    /// decision on an exact tie or threshold can differ; false gives the
    /// exact formulas. Records written before the option read as false.
    #[serde(default)]
    pub running_sums: bool,
    /// Delisting haircuts by reason label on the last trade price, and the
    /// haircut for a reason not listed (data-bundle doc, section 4 and
    /// section 10 item 2: conservative by default, 1 is a total loss).
    pub delisting_haircuts: Vec<(String, f64)>,
    pub delisting_haircut_default: f64,
    /// Delisting proceeds (data-bundle doc, section 4): false (the
    /// default), a delisted name is closed at its last trade less the
    /// haircut for its reason, with commission; true, at its last trade
    /// with no haircut and no cost (a vendor's convention that a name which
    /// stops printing leaves the book at its last price).
    #[serde(default)]
    pub delist_at_last_price: bool,
    /// Dividends: false (the default), a receivable credited in cash at the
    /// pay date; true, reinvested at the ex-date close in fractional shares
    /// of the same name, at no cost (a total-return book).
    #[serde(default)]
    pub reinvest_dividends: bool,
    /// Splits and dividends are already in the execution prices (a total
    /// return series as `price_relation`): the executor does not apply them
    /// to the book. Delistings still apply. False by default.
    #[serde(default)]
    pub actions_in_prices: bool,
    /// Primitive relation that supplies fill and valuation prices; `None`
    /// picks a Price-valued primitive, preferring one named `close`.
    pub price_relation: Option<String>,
    /// Parameter values replacing the program's defaults (section 3: the
    /// only values the kernel may vary between runs of one program). A name
    /// is `param` in the strategy or `unit::param`; each value must be of
    /// the parameter's type and within its declared range.
    pub param_overrides: Vec<(String, Lit)>,
    /// Policies for degenerate book states (section 6, executor policy);
    /// every default halts.
    pub on_leverage: OnLeverage,
    pub on_oversize: OnOversize,
    pub on_ruin: OnRuin,
    /// Rounding of order quantities; whole shares by default.
    pub lot: Lot,
    /// The run's window (data-bundle doc, section 7): the first and last
    /// decision bars at which the executor runs and the strategy decides.
    /// Bars before `start` remain data, so features and recursions warm up
    /// on them; `None` is the data's first or last bar.
    #[serde(default)]
    pub start: Option<i64>,
    #[serde(default)]
    pub end: Option<i64>,
    /// `silence flat` (language-v2, 4.4): an instrument with no decision at
    /// a decision bar is closed; `silence hold` keeps it.
    #[serde(default)]
    pub silence_flat: bool,
    /// A block hold-out's mask (Q-2.3): `[from, to)` spans whose bars the
    /// run's ledgers leave out. Part of the run's id through π, not of the
    /// configuration's (the run crosses the blocks the same way).
    #[serde(skip)]
    pub embargo_mask: Vec<(i64, i64)>,
    /// The option model of an option program (K-5.5), from the execution
    /// block's option fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<OptionConfig>,
    /// `commission per_contract P USD`: a fixed commission per contract per
    /// side, an option's or a future's, where the catalog states none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_contract: Option<f64>,
    /// The margin models in order of preference (K-5.6); the leverage
    /// model's margin when none is listed (ERRATA E-71).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub margin_models: Vec<crate::check::MarginModel>,
    /// A future's daily settlement through cash (K-5.4, `settlement daily`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub settlement_daily: bool,
}

/// How an option is marked (K-5.5.2): at the mid of its quote, at its last
/// trade, or at the model's price at its implied volatility.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OptionMark {
    Mid,
    Last,
    Model,
}

/// The option model's configuration (K-2.2, K-5.5).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OptionConfig {
    pub mark: OptionMark,
    /// The fill (K-5.5.3): `touch`, `mid` or `last`, moved against the order
    /// by `spread` times the quoted spread (the half-spread from the mid).
    pub fill: String,
    pub spread: f64,
    /// `greeks data`: the binding's `greeks` rows; the model's otherwise.
    pub greeks_data: bool,
    pub exercise: crate::syntax::ast::ExerciseRule,
}

impl Default for ExecConfig {
    /// Conservative, non-zero costs (data-bundle doc, section 5: "defaults
    /// are conservative on purpose"): half a cent a share with a dollar
    /// minimum, the SEC-style fee on sells, and slippage of a tenth of a
    /// bar's realized volatility.
    fn default() -> ExecConfig {
        ExecConfig {
            initial_cash: 1_000_000.0,
            compounding: false,
            slippage_bps: 0.0,
            slippage_vol_mult: 0.1,
            vol_window: 20,
            vol_min_obs: 10,
            commission_per_share: 0.005,
            commission_bps: 0.0,
            commission_min_per_order: 1.0,
            fee_bps_on_sells: 0.278,
            participation_cap: 0.1,
            impact_coef: 0.1,
            adv_window: 20,
            participation_warn: 0.05,
            volume_relation: None,
            max_gross: 1.0,
            maintenance_margin: 0.25,
            on_margin_call: OnMarginCall::Halt,
            cash_rate: 0.0,
            margin_rate: 0.05,
            short_rebate: 0.0,
            borrow: vec![
                BorrowBucket {
                    adv_below: 100_000.0,
                    fee_bps: 0.0,
                    shortable: false,
                },
                BorrowBucket {
                    adv_below: 1_000_000.0,
                    fee_bps: 300.0,
                    shortable: true,
                },
                BorrowBucket {
                    adv_below: f64::INFINITY,
                    fee_bps: 25.0,
                    shortable: true,
                },
            ],
            price_relation: None,
            as_of: None,
            window_cache: true,
            pushdown: true,
            deliver: true,
            session_levels: false,
            last_bar: true,
            rows_backward: true,
            set_eval: true,
            block_eval: false,
            block_identity: false,
            threads: 1,
            parallel_min_rows: 64,
            trim_stores: false,
            halt_behind_window: false,
            memo_min: 200_000,
            limits: Vec::new(),
            late_reject: false,
            memory_budget: None,
            inject: None,
            running_sums: true,
            delisting_haircuts: vec![("bankruptcy".into(), 1.0), ("regulatory".into(), 1.0), ("acquisition".into(), 0.0), ("voluntary".into(), 0.0)],
            delisting_haircut_default: 1.0,
            delist_at_last_price: false,
            reinvest_dividends: false,
            actions_in_prices: false,
            param_overrides: Vec::new(),
            on_leverage: OnLeverage::Halt,
            on_oversize: OnOversize::Halt,
            on_ruin: OnRuin::Halt,
            lot: Lot::Whole,
            start: None,
            end: None,
            silence_flat: false,
            options: None,
            per_contract: None,
            margin_models: Vec::new(),
            settlement_daily: false,
            embargo_mask: Vec::new(),
        }
    }
}

impl ExecConfig {
    /// The configuration the program's `execution`, `decisions` and
    /// `report` blocks fix (language-v2, 4.3 to 4.5): every field of the
    /// executor is a field of the block or derived from one.
    pub fn from_program(prog: &Program) -> ExecConfig {
        use crate::check::{Commission, Delisting, Impact, Leverage, Slippage};
        let x = &prog.exec;
        let mut cfg = ExecConfig {
            initial_cash: x.capital,
            compounding: x.compounding,
            price_relation: Some(x.price_instance.clone()),
            volume_relation: prog.relations.contains_key("volume").then(|| "volume".to_string()),
            lot: if x.lot_fractional { Lot::Fractional } else { Lot::Whole },
            actions_in_prices: x.actions_in_price,
            running_sums: x.numerics == "running",
            silence_flat: prog.silence_flat,
            start: prog.report.window.map(|w| w.0),
            end: prog.report.window.map(|w| w.1),
            fee_bps_on_sells: 0.0,
            ..ExecConfig::default()
        };
        match &x.commission {
            Commission::None | Commission::PerContract => {
                cfg.commission_per_share = 0.0;
                cfg.commission_min_per_order = 0.0;
                cfg.commission_bps = 0.0;
            }
            Commission::PerContractFixed(c) => {
                cfg.commission_per_share = 0.0;
                cfg.commission_min_per_order = 0.0;
                cfg.commission_bps = 0.0;
                cfg.per_contract = Some(*c);
            }
            Commission::PerShare { per_share, min } => {
                cfg.commission_per_share = *per_share;
                cfg.commission_min_per_order = *min;
                cfg.commission_bps = 0.0;
            }
            Commission::Bps(b) => {
                cfg.commission_per_share = 0.0;
                cfg.commission_min_per_order = 0.0;
                cfg.commission_bps = *b;
            }
        }
        match &x.slippage {
            Slippage::None => {
                cfg.slippage_bps = 0.0;
                cfg.slippage_vol_mult = 0.0;
            }
            Slippage::Fixed(b) => {
                cfg.slippage_bps = *b;
                cfg.slippage_vol_mult = 0.0;
            }
            Slippage::Vol { mult, bars } => {
                cfg.slippage_bps = 0.0;
                cfg.slippage_vol_mult = *mult;
                cfg.vol_window = *bars as usize;
                cfg.vol_min_obs = (*bars as usize / 2).max(2);
            }
        }
        match &x.impact {
            Impact::None => cfg.impact_coef = 0.0,
            Impact::Sqrt { coef, days } => {
                cfg.impact_coef = *coef;
                cfg.adv_window = *days as usize;
            }
        }
        cfg.participation_cap = x.participation.unwrap_or(0.0);
        match x.financing {
            None => {
                cfg.cash_rate = 0.0;
                cfg.margin_rate = 0.0;
                cfg.short_rebate = 0.0;
                cfg.borrow = vec![BorrowBucket {
                    adv_below: f64::INFINITY,
                    fee_bps: 0.0,
                    shortable: true,
                }];
            }
            Some((cash, debit, short)) => {
                cfg.cash_rate = cash;
                cfg.margin_rate = debit;
                cfg.short_rebate = short;
            }
        }
        match &x.leverage {
            Leverage::Unconstrained => {
                cfg.max_gross = f64::INFINITY;
                cfg.on_leverage = OnLeverage::Allow;
                cfg.on_margin_call = OnMarginCall::Allow;
                cfg.maintenance_margin = 0.0;
            }
            Leverage::RegT => {
                cfg.max_gross = 2.0;
                cfg.maintenance_margin = 0.25;
                cfg.on_leverage = OnLeverage::Reject;
            }
            Leverage::Gross { max, halt } => {
                cfg.max_gross = *max;
                cfg.on_leverage = if *halt { OnLeverage::Halt } else { OnLeverage::Reject };
            }
        }
        match &x.delisting {
            Delisting::LastPrice => cfg.delist_at_last_price = true,
            Delisting::Haircut(hs) => {
                cfg.delist_at_last_price = false;
                cfg.delisting_haircuts = hs.iter().filter(|(r, _)| r != "other").cloned().collect();
                cfg.delisting_haircut_default = hs.iter().find(|(r, _)| r == "other").map(|(_, h)| *h).unwrap_or(1.0);
            }
        }
        cfg.on_oversize = match x.oversize.as_str() {
            "clamp" => OnOversize::Clamp,
            "allow" => OnOversize::Allow,
            _ => OnOversize::Halt,
        };
        cfg.on_ruin = if x.ruin == "continue" { OnRuin::Continue } else { OnRuin::Halt };
        cfg.limits = x.limits.clone();
        cfg.late_reject = x.late == "reject";
        if let (Some(mark), Some(fill), Some(greeks), Some(exercise)) = (&x.option_mark, &x.option_fill, &x.greeks, &x.exercise) {
            cfg.options = Some(OptionConfig {
                mark: match mark.as_str() {
                    "last" => OptionMark::Last,
                    "model" => OptionMark::Model,
                    _ => OptionMark::Mid,
                },
                fill: fill.base.clone(),
                spread: fill.spread,
                greeks_data: greeks == "data",
                exercise: *exercise,
            });
        }
        cfg.margin_models = x.margin.clone();
        cfg.settlement_daily = x.settlement.as_deref() == Some("daily");
        if let Some(m) = &x.margin_call {
            cfg.on_margin_call = match m.as_str() {
                "liquidate" => OnMarginCall::Liquidate,
                "allow" => OnMarginCall::Allow,
                _ => OnMarginCall::Halt,
            };
        }
        cfg
    }

    /// Every cost, liquidity and funding model off and every name shortable
    /// for free: the executor of the semantic model alone, for hand-computed
    /// tests and for an author who wants a frictionless run (which is then
    /// warned on, see `RunResult::warnings`). The margin limits keep their
    /// defaults.
    pub fn frictionless() -> ExecConfig {
        ExecConfig {
            slippage_bps: 0.0,
            slippage_vol_mult: 0.0,
            commission_per_share: 0.0,
            commission_bps: 0.0,
            commission_min_per_order: 0.0,
            fee_bps_on_sells: 0.0,
            participation_cap: 0.0,
            impact_coef: 0.0,
            margin_rate: 0.0,
            short_rebate: 0.0,
            borrow: vec![BorrowBucket {
                adv_below: f64::INFINITY,
                fee_bps: 0.0,
                shortable: true,
            }],
            ..ExecConfig::default()
        }
    }

    /// Reg T buying power (data-bundle doc, section 5): 50% initial margin,
    /// so gross exposure up to twice equity, 25% maintenance, and orders
    /// beyond it rejected and logged rather than halting. The cost and
    /// liquidity models keep their defaults.
    pub fn reg_t() -> ExecConfig {
        ExecConfig {
            max_gross: 2.0,
            maintenance_margin: 0.25,
            on_leverage: OnLeverage::Reject,
            ..ExecConfig::default()
        }
    }

    /// This configuration with the margin and funding settings of `other`
    /// (what `--frictionless --margin reg-t` means).
    pub fn with_margin_of(self, other: &ExecConfig) -> ExecConfig {
        ExecConfig {
            max_gross: other.max_gross,
            maintenance_margin: other.maintenance_margin,
            on_margin_call: other.on_margin_call,
            on_leverage: other.on_leverage,
            cash_rate: other.cash_rate,
            margin_rate: other.margin_rate,
            short_rebate: other.short_rebate,
            borrow: other.borrow.clone(),
            ..self
        }
    }

    /// The haircut on the last trade of a name delisted for `reason`.
    pub fn delisting_haircut(&self, reason: &str) -> f64 {
        self.delisting_haircuts.iter().find(|(r, _)| r == reason).map(|(_, h)| *h).unwrap_or(self.delisting_haircut_default)
    }

    /// The borrow bucket of an instrument with average daily volume `adv`
    /// (the last bucket when unknown).
    pub fn borrow_bucket(&self, adv: Option<f64>) -> BorrowBucket {
        let last = self.borrow.last().copied().unwrap_or(BorrowBucket {
            adv_below: f64::INFINITY,
            fee_bps: 0.0,
            shortable: true,
        });
        match adv {
            None => last,
            Some(a) => self.borrow.iter().find(|b| a < b.adv_below).copied().unwrap_or(last),
        }
    }

    /// The models this configuration turns off, each named by the bias of
    /// the data-bundle doc it leaves unmodeled.
    pub fn warnings(&self) -> Vec<RunWarning> {
        let mut w = Vec::new();
        if self.cash_rate == 0.0 {
            w.push(RunWarning {
                bias: "cash-management".into(),
                message: "cash earns nothing (the execution block's financing credits no cash rate)".into(),
            });
        }
        if self.commission_per_share == 0.0 && self.commission_min_per_order == 0.0 && self.fee_bps_on_sells == 0.0 {
            w.push(RunWarning {
                bias: "transaction-cost neglect".into(),
                message: "commissions and fees are zero; fills cost nothing but their price".into(),
            });
        }
        if self.slippage_bps == 0.0 && self.slippage_vol_mult == 0.0 {
            w.push(RunWarning {
                bias: "slippage".into(),
                message: "slippage is zero; every order fills at the bar's close".into(),
            });
        }
        if self.participation_cap == 0.0 {
            w.push(RunWarning {
                bias: "liquidity".into(),
                message: "no participation cap; an order fills whole whatever the bar's volume".into(),
            });
        }
        if self.impact_coef == 0.0 {
            w.push(RunWarning {
                bias: "market-impact".into(),
                message: "impact is zero; a large order fills at the quoted price".into(),
            });
        }
        w
    }
}

/// A model the run's configuration turned off (data-bundle doc, section 5:
/// a study run at zero cost is warned, never silent).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RunWarning {
    /// The bias of the data-bundle doc's audit the warning relates to.
    pub bias: String,
    pub message: String,
}

/// Costs paid over a run, and the notional traded.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CostSummary {
    pub commissions: f64,
    pub fees: f64,
    /// The notional lost to slippage: Σ |quantity| · |fill price − bar price|.
    pub slippage: f64,
    /// The notional lost to impact: Σ |quantity| · bar price · impact fraction.
    pub impact: f64,
    /// Σ |quantity| · fill price.
    pub turnover: f64,
}

/// How much of what was asked for was filled, and at what share of volume.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LiquiditySummary {
    /// Σ filled quantity over Σ quantity the decisions asked for (a target's
    /// re-issues count their fills, not a new request); 1 when nothing was asked.
    pub fill_ratio: f64,
    /// Mean and maximum of |filled| / bar volume over fills with a volume.
    pub avg_participation: f64,
    pub max_participation: f64,
}

/// The advice that ends the words of every halt of a run that keeps only
/// its window (`RunError::BehindWindow`: E-180, E-181, E-183). `abt run`,
/// which makes such a run again with its whole history itself, quotes the
/// halt without it (ERRATA E-184, amended Nov 30).
pub const MAKE_IT_WHOLE: &str = ". The run keeps only its window (`--history window`): make it with its whole history (`--history all`)";

#[derive(Clone, Debug)]
pub enum RunError {
    /// Partial arithmetic (section 7): the rule, the tuple and the expression.
    Arithmetic {
        rule: String,
        bindings: String,
        expr: String,
        message: String,
    },
    /// Two distinct decisions for one instrument at one T (section 6).
    Conflict {
        t: i64,
        equity: String,
        first: (String, String),
        second: (String, String),
    },
    /// A delta decision with a non-positive quantity (section 4).
    BadDecision {
        t: i64,
        rule: String,
        decision: String,
        message: String,
    },
    NoBars,
    /// An explain request at a timestamp outside the rule's time domain
    /// (section 6): the nearest bars before and after it, if any.
    NotABar {
        t: i64,
        cal: String,
        before: Option<i64>,
        after: Option<i64>,
    },
    /// A request the kernel cannot serve as asked: missing or ill-typed
    /// explain inputs, a binding of a variable the rule does not have, a
    /// parameter override outside its type or range.
    Request(String),
    /// A run that keeps only its window met what is behind it (ERRATA
    /// E-180, E-181): a tuple received too long after its bar, or a read
    /// whose rows the horizon dropped. The run halts, in the words
    /// `abt_wire::BEHIND_WINDOW`; the run that keeps its history answers.
    /// Its words end with `MAKE_IT_WHOLE`.
    BehindWindow(String),
    /// An executor configuration the program cannot honour.
    Config(String),
    /// The demand has no binding (K-3.2): the data layer's refusal, naming
    /// the need no version satisfies and what each held version lacks.
    Unbound(String),
    /// A precondition refused the run before its first barrier (K-3.2).
    Precondition {
        clause: String,
        message: String,
    },
    /// An invariant failed at a decision barrier (K-3.3): the run halts.
    Invariant {
        clause: String,
        t: i64,
        message: String,
    },
    /// A degenerate book state that the configured policy halts on
    /// (section 6, executor policy): ruin, leverage, or an oversize order.
    Risk {
        t: i64,
        rule: String,
        decision: String,
        message: String,
    },
    Internal(String),
}

impl std::fmt::Display for RunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RunError::Arithmetic { rule, bindings, expr, message } => write!(f, "partial arithmetic in rule {} at tuple [{}]: `{}`: {}", rule, bindings, expr, message),
            RunError::Conflict { t, equity, first, second } => write!(
                f,
                "conflicting decisions for {} at {}: {} (rule {}) and {} (rule {})",
                equity,
                time::format_timestamp(*t),
                first.0,
                first.1,
                second.0,
                second.1
            ),
            RunError::BadDecision { t, rule, decision, message } => write!(f, "invalid decision {} from rule {} at {}: {}", decision, rule, time::format_timestamp(*t), message),
            RunError::NoBars => write!(f, "the data has no bars on the decision calendar"),
            RunError::NotABar { t, cal, before, after } => {
                write!(f, "{} is not a bar of calendar {}; ", time::format_timestamp(*t), cal)?;
                match (before, after) {
                    (Some(b), Some(a)) => write!(f, "nearest bars are {} and {}", time::format_timestamp(*b), time::format_timestamp(*a)),
                    (Some(b), None) | (None, Some(b)) => write!(f, "the nearest bar is {}", time::format_timestamp(*b)),
                    (None, None) => write!(f, "the time domain is empty"),
                }
            }
            RunError::Request(m) | RunError::BehindWindow(m) => write!(f, "{}", m),
            RunError::Unbound(m) => write!(f, "the demand has no binding: {}", m),
            RunError::Precondition { clause, message } => write!(f, "precondition `{}` refused the run: {}", clause, message),
            RunError::Invariant { clause, t, message } => write!(f, "invariant `{}` failed at {}: {}", clause, time::format_timestamp(*t), message),
            RunError::Config(m) => write!(f, "configuration error: {}", m),
            RunError::Risk { t, rule, decision, message } => write!(f, "risk policy halted the run at {}: {} (rule {}): {}", time::format_timestamp(*t), decision, rule, message),
            RunError::Internal(m) => write!(f, "internal kernel error: {}", m),
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DecisionRecord {
    pub t: i64,
    pub decision: Decision,
    pub rule: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct FillRecord {
    pub t: i64,
    pub equity: Sym,
    pub quantity: f64,
    pub price: f64,
    /// The bar had no price for the instrument and the order reduced the
    /// position, so it filled at the last known price (section 6).
    pub at_last_price: bool,
    /// Commission charged (per share, at least the per-order minimum).
    pub commission: f64,
    /// Regulatory fee charged (on sells).
    pub fee: f64,
    /// Slippage paid: |quantity| · bar price · slippage fraction.
    pub slippage: f64,
    /// Impact paid: |quantity| · bar price · impact fraction.
    pub impact: f64,
    /// |quantity| / bar volume (0 when the bar has no volume).
    pub participation: f64,
    /// The fill was capped by participation; the remainder expired (delta)
    /// or was re-issued (target).
    pub partial: bool,
    /// A forced liquidation by a margin call, not a decision of the strategy.
    pub forced: bool,
    /// An option's cost against its quote's mid (K-5.5.3): (price − mid) ×
    /// quantity × multiplier; 0 for every other fill.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub spread: f64,
    /// Under daily settlement, the price the future's position is valued
    /// against after the fill (E-10): the opening fill's, else unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference: Option<f64>,
    /// A broker's fill (K-6.4): the broker's id of the order; none for a
    /// simulated one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub broker: Option<String>,
}

fn is_zero(x: &f64) -> bool {
    *x == 0.0
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct RunResult {
    pub symbols: Vec<String>,
    pub bars: Vec<i64>,
    /// The event log (K-5.2), of which `decisions`, `fills`, `dropped` and
    /// `actions` are projections (`emit` keeps them).
    #[serde(default)]
    pub events: Vec<RunEvent>,
    pub decisions: Vec<DecisionRecord>,
    pub fills: Vec<FillRecord>,
    /// Decisions the executor could not carry out, with the reason.
    pub dropped: Vec<(i64, Decision, String)>,
    /// The decision bars a live run evaluated past their deadline (K-6.3).
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub late_bars: BTreeSet<i64>,
    /// Cash plus marked positions at each bar, before that bar's decisions.
    pub equity_curve: Vec<(i64, f64)>,
    /// The fixed capital a bar's return is measured against when profits are
    /// not reinvested (`ExecConfig::compounding` off); `None` when returns
    /// compound on equity.
    #[serde(default)]
    pub base_capital: Option<f64>,
    /// The multiplier of every security that is not a share (what a fill's
    /// price is worth per unit), for reading trades back from the fills.
    #[serde(default)]
    pub multipliers: BTreeMap<Sym, f64>,
    pub final_cash: f64,
    pub final_positions: BTreeMap<Sym, f64>,
    pub costs: CostSummary,
    pub liquidity: LiquiditySummary,
    pub funding: FundingSummary,
    /// The book at every bar's mark, parallel to `equity_curve`.
    pub exposure: Vec<ExposureRecord>,
    /// The holdings at every bar's mark.
    #[serde(default)]
    pub holdings: Vec<HoldingRecord>,
    /// Splits, dividends and delistings applied to the book.
    pub actions: Vec<ActionRecord>,
    pub stats: KernelStats,
    /// The models the configuration turned off, and what the run observed
    /// that the author should know (fills above the participation threshold).
    pub warnings: Vec<RunWarning>,
    /// The primitives the executor filled at and read volume from.
    pub price_relation: Option<String>,
    pub volume_relation: Option<String>,
    /// What every relation derived over the run (the coverage report).
    #[serde(default)]
    pub coverage: Vec<RelationCoverage>,
    /// Per rule and body literal (written index): bindings entering, bindings
    /// leaving, and calls at which the literal left no binding (the observed
    /// cardinalities of the plan and the failure counts).
    #[serde(default)]
    pub literal_counts: Vec<Vec<(u64, u64, u64)>>,
    /// The plan the run evaluated under (`written` or `optimised`).
    #[serde(default)]
    pub plan: String,
    /// The program's contract with the run's statuses (K-3).
    #[serde(default)]
    pub contract: crate::contract::Contract,
    /// The tuples that arrived after their bucket's barrier (K-4.4).
    #[serde(default)]
    pub late: Vec<LateRecord>,
    /// The run's identity, under which its outputs are written
    /// (`kernel.<run id>.*`, K-7.1).
    #[serde(default)]
    pub run_id: String,
    /// The binding the run read (β, D-7.5).
    #[serde(default)]
    pub binding_id: String,
    /// The run's mode (A-5), and in a live mode its deployment's hash
    /// (K-6.5): what `binding` records with β.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment_hash: Option<String>,
    /// How the report block's calendar partitions the run (what the query
    /// layer's period metrics read, Q-3.1).
    #[serde(default)]
    pub periods: ReportPeriods,
    /// Why the run was made again with its whole history: the run asked
    /// to keep only its window halted on what was behind it, in these
    /// words (`abt run`, ERRATA E-180, E-184; a plan's outcome says it as
    /// `Outcome::made_whole`). The report's `made_whole` row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_whole: Option<String>,
}

/// How the report block's calendar (V-4.5) partitions a run into periods:
/// per decision bar when it is the decision calendar, per calendar day on
/// `days`, per session day on a sessions calendar (the days the root, or
/// any root, had a session), and per decision bar, with a note, on another
/// calendar.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReportPeriods {
    pub periods_per_year: f64,
    pub by_day: bool,
    /// The days of a sessions calendar, each as its first instant.
    pub days: Option<Vec<i64>>,
    pub note: Option<String>,
}

/// The periods of a run of `prog` over its binding: the days of a sessions
/// calendar are read from the binding's `session` rows (labelled at each
/// session's close).
pub fn report_periods(prog: &Program, bound: &Bound, client: &DataClient) -> Result<ReportPeriods, RunError> {
    let mut p = ReportPeriods {
        periods_per_year: prog.report.periods_per_year,
        ..Default::default()
    };
    let cal = prog.report_cal();
    if cal == prog.decision_cal {
        return Ok(p);
    }
    match &cal {
        Cal::Days => p.by_day = true,
        Cal::Sessions | Cal::SessionsOf(_) => {
            // The root's instrument, as the kernel's calendar names it
            // (`sessions_root`, ERRATA E-178); none when no instrument is it.
            let root: Option<Option<Sym>> = match &cal {
                Cal::SessionsOf(r) => Some(sessions_root(&bound.securities, &bound.symbols, r, bound.bundle_date().unwrap_or(0))),
                _ => None,
            };
            let days: BTreeSet<i64> = bound
                .scan(client, "session", None)?
                .iter()
                .filter(|r| root.is_none_or(|of| r.sym.is_some() && r.sym == of))
                .map(|r| time::day_key(r.t) * time::DAY)
                .collect();
            p.by_day = true;
            p.days = Some(days.into_iter().collect());
        }
        other => {
            p.note = Some(format!(
                "report calendar `{}` is not the decision calendar, `days` or a sessions calendar; the periods are the decision bars",
                prog.cal_name(other)
            ))
        }
    }
    Ok(p)
}

/// A run's identity (Definition A-4.1, A-6): H(P), β, the run mode, and the
/// run id over them and the plan step.
#[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Identity {
    pub program_hash: String,
    pub binding_id: String,
    pub mode: String,
    pub run_id: String,
    /// The effective configuration's hash: what a checkpoint is verified
    /// against besides (H(P), β, mode), for a configuration the program's
    /// blocks do not state (a test's override).
    #[serde(default)]
    pub config: String,
    /// The hash of a live run's deployment document (K-6.5).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<String>,
}

/// A tuple that arrived after its bucket's barrier (K-4.4): its place in
/// the stream, its relation, instrument, time and receipt.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct LateRecord {
    pub seq: u64,
    pub relation: String,
    pub entity: Option<Sym>,
    pub t: i64,
    pub r: i64,
}

/// How much of a run's result is recorded: the lengths of what a bar appends
/// to (`RunResult::recorded`, `RunResult::cut_back`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Recorded {
    bars: usize,
    events: usize,
    decisions: usize,
    fills: usize,
    dropped: usize,
    equity_curve: usize,
    exposure: usize,
    holdings: usize,
    actions: usize,
}

impl RunResult {
    /// How much of the result is recorded now.
    pub(crate) fn recorded(&self) -> Recorded {
        Recorded {
            bars: self.bars.len(),
            events: self.events.len(),
            decisions: self.decisions.len(),
            fills: self.fills.len(),
            dropped: self.dropped.len(),
            equity_curve: self.equity_curve.len(),
            exposure: self.exposure.len(),
            holdings: self.holdings.len(),
            actions: self.actions.len(),
        }
    }

    /// The result as it was when `at` was taken: what a bar recorded since
    /// is dropped. The bar at which a run that keeps only its window met
    /// what is behind it (`RunError::BehindWindow`) may have recorded a
    /// fill or a decision from an answer the whole history gives otherwise
    /// (a read noted and answered short, ERRATA E-183; a halt a caller took
    /// for no answer, E-180): the halted run writes none of that bar's
    /// rows, so that what it wrote are the whole run's first rows, and the
    /// run made again with its whole history writes that bar's. The
    /// summaries keep what they counted: they are the report's, which that
    /// run replaces.
    pub(crate) fn cut_back(&mut self, at: &Recorded) {
        self.bars.truncate(at.bars);
        self.events.truncate(at.events);
        self.decisions.truncate(at.decisions);
        self.fills.truncate(at.fills);
        self.dropped.truncate(at.dropped);
        self.equity_curve.truncate(at.equity_curve);
        self.exposure.truncate(at.exposure);
        self.holdings.truncate(at.holdings);
        self.actions.truncate(at.actions);
    }

    /// Appends an event to the log, numbering it, and to the projection its
    /// kind feeds; returns its seq.
    pub fn emit(&mut self, mut e: RunEvent) -> u64 {
        let seq = self.events.len() as u64;
        e.seq = seq;
        match &e.kind {
            EventKind::Decision { decision } => self.decisions.push(DecisionRecord {
                t: e.t,
                decision: decision.clone(),
                rule: e.rule.unwrap_or(usize::MAX),
            }),
            EventKind::Fill { fill, .. } => self.fills.push(fill.clone()),
            EventKind::Dropped { decided, decision, reason } | EventKind::ExpiredOrder { decided, decision, reason } | EventKind::Rejected { decided, decision, reason } => {
                self.dropped.push((*decided, decision.clone(), reason.clone()))
            }
            EventKind::Action { action, .. } => {
                if let Some(sym) = e.instrument {
                    self.actions.push(ActionRecord {
                        t: e.t,
                        equity: sym,
                        action: action.clone(),
                        cash: e.cash_flow.unwrap_or(0.0),
                    });
                }
            }
            _ => {}
        }
        self.events.push(e);
        seq
    }

    /// The bar returns under the run's accounting: the change in NAV over
    /// the previous bar's equity, or over the fixed capital when profits are
    /// not reinvested.
    pub fn bar_returns(&self) -> Vec<(i64, f64)> {
        self.equity_curve
            .windows(2)
            .map(|w| {
                let base = self.base_capital.unwrap_or(w[0].1);
                (w[1].0, if base > 0.0 { (w[1].1 - w[0].1) / base } else { 0.0 })
            })
            .collect()
    }

    /// The curve the metrics read: the equity curve when returns compound,
    /// otherwise the capital compounded by the fixed-base bar returns (what
    /// a CAGR or a drawdown of a non-reinvesting book is computed on).
    pub fn metric_curve(&self) -> Vec<(i64, f64)> {
        let Some(base) = self.base_capital else { return self.equity_curve.clone() };
        let Some(&(t0, _)) = self.equity_curve.first() else { return vec![] };
        let mut e = base;
        let mut out = vec![(t0, e)];
        for (t, r) in self.bar_returns() {
            e *= 1.0 + r;
            out.push((t, e));
        }
        out
    }

    pub fn decisions_at(&self, t: i64) -> Vec<&Decision> {
        self.decisions.iter().filter(|d| d.t == t).map(|d| &d.decision).collect()
    }
    pub fn describe_decision(&self, d: &Decision) -> String {
        if d.ctor == Ctor::Combo {
            let legs: Vec<String> = d.legs.iter().map(|(s, q)| format!("leg({}, {})", self.symbols[*s as usize], q)).collect();
            return if d.order.is_market() {
                format!("combo([{}])", legs.join(", "))
            } else {
                format!("combo([{}], {})", legs.join(", "), d.order)
            };
        }
        if d.order.is_market() {
            format!("{}({}, {})", d.ctor.name(), self.symbols[d.equity as usize], d.amount)
        } else {
            format!("{}({}, {}, {})", d.ctor.name(), self.symbols[d.equity as usize], d.amount, d.order)
        }
    }
}

/// A stored relation (primitive, executor or kernel state), indexed by key
/// and, within a key's block, by the relation's first entity: a lookup that
/// binds the entity is a binary search, not a scan of the bar's tuples.
/// Blocks are sorted lazily: an insert marks its block dirty and the next
/// indexed lookup sorts it once (bulk loads and event streams stay linear).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Store {
    pub by_time: BTreeMap<i64, Rows>,
    /// The argument position the blocks are sorted by; `None` for a
    /// relation without an entity (then every lookup scans).
    #[serde(default)]
    pub entity_pos: Option<usize>,
    /// Keys whose block may be out of order.
    #[serde(default)]
    pub dirty: BTreeSet<i64>,
    /// The receipt instant of the stream's latest tuple, and the run of
    /// tuples it has brought to each key since (`Kernel::insert_fact`).
    #[serde(skip)]
    runs: Option<(i64, FxHashMap<i64, Run>)>,
    /// The key the latest insert went to.
    #[serde(skip)]
    open: Option<i64>,
    /// Of the blocks trimmed away (`trim_before`), the latest row of each
    /// identity: what an `asof` read reaching behind the horizon finds.
    #[serde(default)]
    pub kept: Vec<Tuple>,
    /// Of the blocks trimmed away, each entity's rows at its anchors, the
    /// keys a read at the entity's previous row lands on (ERRATA E-184,
    /// `trim_keeping`), with their keys. Not in a checkpoint: a run resumed
    /// from one answers such a read as one behind the horizon.
    #[serde(skip)]
    pub anchored: FxHashMap<Value, AnchorRows>,
    /// Rows ever inserted, trimmed ones included (the coverage report's
    /// "tuples in the data").
    #[serde(default)]
    pub inserted: u64,
}

/// An entity's rows kept at its anchors behind the trim, each with its key
/// (`Store::anchored`, ERRATA E-184).
pub type AnchorRows = Vec<(i64, Tuple)>;

/// The block of `key` for a tuple of `width` values. A new key's block is
/// sized like the block inserts went to before, which is shrunk to its rows:
/// a bar's tuples arrive together, and the bars of a relation hold about as
/// many.
fn block_for<'a>(by_time: &'a mut BTreeMap<i64, Rows>, open: &mut Option<i64>, key: i64, width: usize) -> &'a mut Rows {
    let mut rows = 0;
    if *open != Some(key) {
        if let Some(prev) = open.and_then(|k| by_time.get_mut(&k)) {
            prev.shrink_to_fit();
            rows = prev.len();
        }
        *open = Some(key);
    }
    by_time.entry(key).or_insert_with(|| Rows::with_capacity(width, rows))
}

/// The tuples one receipt instant of the stream has brought to a key of a
/// store.
#[derive(Clone, Debug, Default)]
struct Run {
    /// Where they begin in the key's block: the rows before were received
    /// at earlier instants.
    start: usize,
    /// The block's length after the latest of them: anything else that
    /// changes the block ends the run.
    after: usize,
    /// Whether each of them so far came after the one before in the order
    /// of their identities: then no two share an identity, and none is
    /// hashed.
    ascending: bool,
    /// Their identities, hashed, from the first that came out of that
    /// order on.
    seen: FxHashSet<u64>,
    /// Whether the key's block was in entity order when they began and
    /// each of them has kept it so: the key is then not marked dirty, the
    /// sort it would ask for having nothing to move.
    ordered: bool,
}

/// The hash of a tuple's identity (`RelInfo::identity`).
fn identity_hash(tuple: &[Value], identity: &[usize]) -> u64 {
    let mut h = hash::FxHasher::default();
    for &i in identity {
        tuple[i].hash(&mut h);
    }
    h.finish()
}

/// Whether `tuple`'s identity comes strictly after `prev`'s, column by
/// column. Only entities and labels are compared, whose order is their
/// equality (a number's is not: 0.0 and -0.0 are equal and ordered), so a
/// run of tuples each after the one before holds no identity twice; any
/// other value answers `false`.
fn identity_after(prev: &[Value], tuple: &[Value], identity: &[usize]) -> bool {
    for &i in identity {
        let order = match (&prev[i], &tuple[i]) {
            (Value::Equity(a), Value::Equity(b)) | (Value::Label(a), Value::Label(b)) => a.cmp(b),
            _ => return false,
        };
        if order != std::cmp::Ordering::Equal {
            return order == std::cmp::Ordering::Less;
        }
    }
    false
}

/// The latest row of each identity among dropped blocks: the blocks walked
/// from the latest key back and each from its last row, the first row met of
/// an identity, with its place by the hash of the identity. `None` when two
/// identities share a hash.
#[allow(clippy::type_complexity)]
fn latest_dropped(old: &BTreeMap<i64, Rows>, identity: &[usize], hash: &impl Fn(&[Value]) -> u64) -> Option<(Vec<Tuple>, FxHashMap<u64, usize>)> {
    let mut rows: Vec<Tuple> = Vec::new();
    let mut by_hash: FxHashMap<u64, usize> = FxHashMap::default();
    for block in old.values().rev() {
        for tu in block.iter().rev() {
            match by_hash.entry(hash(tu)) {
                std::collections::hash_map::Entry::Occupied(at) => {
                    if !identity.iter().all(|&i| rows[*at.get()][i] == tu[i]) {
                        return None;
                    }
                }
                std::collections::hash_map::Entry::Vacant(at) => {
                    at.insert(rows.len());
                    rows.push(smallvec::SmallVec::from(tu));
                }
            }
        }
    }
    Some((rows, by_hash))
}

/// A store's kept rows after the blocks of `old` are dropped: the latest
/// row of each identity among the rows kept before and the dropped ones (a
/// dropped row replaces a kept one, a later dropped row an earlier), in
/// tuple order. Only the dropped rows are hashed and sorted: the rows kept
/// before are in order already, less those a dropped row replaces, and the
/// two runs are merged. `hash` is `identity_hash`; two identities sharing a
/// hash leave the call to `kept_rebuilt`.
fn kept_after(mut kept: Vec<Tuple>, old: &BTreeMap<i64, Rows>, identity: &[usize], hash: impl Fn(&[Value]) -> u64) -> Vec<Tuple> {
    let Some((mut latest, by_hash)) = latest_dropped(old, identity, &hash) else {
        return kept_rebuilt(kept, old, identity);
    };
    kept.retain(|tu| by_hash.get(&hash(tu)).is_none_or(|&at| !identity.iter().all(|&i| latest[at][i] == tu[i])));
    latest.sort();
    // The rows kept before are in tuple order as this function leaves
    // them; rows a caller set are put in it.
    if !kept.windows(2).all(|w| w[0] <= w[1]) {
        kept.sort();
    }
    let mut out: Vec<Tuple> = Vec::with_capacity(kept.len() + latest.len());
    let (mut a, mut b) = (kept.into_iter().peekable(), latest.into_iter().peekable());
    while let (Some(x), Some(y)) = (a.peek(), b.peek()) {
        out.extend(if x <= y { a.next() } else { b.next() });
    }
    out.extend(a);
    out.extend(b);
    out
}

/// `kept_after` through the identities themselves: every row kept before
/// and every dropped row entered in a map by its identity, the later
/// replacing the earlier, and the map's rows sorted.
fn kept_rebuilt(kept: Vec<Tuple>, old: &BTreeMap<i64, Rows>, identity: &[usize]) -> Vec<Tuple> {
    let mut latest: FxHashMap<Vec<Value>, Tuple> = kept.into_iter().map(|tu| (identity.iter().map(|&i| tu[i].clone()).collect(), tu)).collect();
    for block in old.values() {
        for tu in block.iter() {
            latest.insert(identity.iter().map(|&i| tu[i].clone()).collect(), smallvec::SmallVec::from(tu));
        }
    }
    let mut kept: Vec<Tuple> = latest.into_values().collect();
    kept.sort();
    kept
}

impl Store {
    /// Tuples held, over every key.
    pub fn len(&self) -> usize {
        self.by_time.values().map(|v| v.len()).sum()
    }
    pub fn is_empty(&self) -> bool {
        self.by_time.values().all(|v| v.is_empty())
    }
    pub fn insert(&mut self, key: i64, tuple: Tuple) {
        block_for(&mut self.by_time, &mut self.open, key, tuple.len()).push(tuple);
        self.inserted += 1;
        if self.entity_pos.is_some() {
            self.dirty.insert(key);
        }
    }

    /// A tuple of the stream the fold counted and did not keep: one keyed
    /// before what the run's window can reach (ERRATA E-183). The coverage
    /// report's "tuples in the data" counts it as it counts a trimmed row.
    pub fn pass(&mut self) {
        self.inserted += 1;
    }

    /// Rows ever inserted (the live ones when nothing was trimmed).
    pub fn inserted(&self) -> usize {
        (self.inserted as usize).max(self.len())
    }

    /// Drop every block keyed before `cutoff`. With `keep_latest`, the last
    /// row of each identity among the dropped rows is kept in `kept` (the
    /// as-of reads of a relation read behind the horizon), the later row of
    /// one identity replacing the earlier. Returns the rows dropped.
    pub fn trim_before(&mut self, cutoff: i64, identity: &[usize], keep_latest: bool) -> usize {
        if self.by_time.first_key_value().map(|(k, _)| *k >= cutoff).unwrap_or(true) {
            return 0;
        }
        let recent = self.by_time.split_off(&cutoff);
        let old = std::mem::replace(&mut self.by_time, recent);
        let dropped = old.values().map(|b| b.len()).sum();
        if keep_latest {
            self.kept = kept_after(std::mem::take(&mut self.kept), &old, identity, |tu| identity_hash(tu, identity));
        }
        self.dirty = self.dirty.split_off(&cutoff);
        if let Some((_, runs)) = &mut self.runs {
            runs.retain(|k, _| *k >= cutoff);
        }
        if self.open.map(|k| k < cutoff).unwrap_or(false) {
            self.open = None;
        }
        dropped
    }

    /// `trim_before` of a relation read at keys no chain of reads keeps (an
    /// entity's previous row, ERRATA E-184): every identity's latest dropped
    /// row is kept, and so are the dropped rows of each entity at its anchors
    /// (`anchors`, by the entity at position `entity`), the rows a read at
    /// the entity's previous row finds however long ago that row is. Rows
    /// kept at a key that is no longer one of their entity's anchors are let
    /// go: what an entity can be read at behind the trim is bounded by its
    /// anchors, not by the history.
    pub fn trim_keeping(&mut self, cutoff: i64, identity: &[usize], entity: usize, anchors: &FxHashMap<Value, smallvec::SmallVec<[i64; 2]>>) -> usize {
        if self.by_time.first_key_value().map(|(k, _)| *k >= cutoff).unwrap_or(true) {
            return 0;
        }
        self.anchored.retain(|e, rows| match anchors.get(e) {
            Some(keys) => {
                rows.retain(|(k, _)| keys.contains(k));
                !rows.is_empty()
            }
            None => false,
        });
        for (&k, block) in self.by_time.range(..cutoff) {
            for tu in block.iter() {
                if anchors.get(&tu[entity]).is_some_and(|keys| keys.contains(&k)) {
                    self.anchored.entry(tu[entity].clone()).or_default().push((k, smallvec::SmallVec::from(tu)));
                }
            }
        }
        self.trim_before(cutoff, identity, true)
    }

    /// The rows the trim kept of the entity `v` (at position `entity`): those
    /// at its anchors, with their keys, and each of its identities' latest
    /// (`kept`, sorted by tuple, so by the first column).
    pub fn kept_of(&self, entity: usize, v: &Value) -> (Option<&AnchorRows>, Vec<&Tuple>) {
        let latest: Vec<&Tuple> = if entity == 0 {
            let lo = self.kept.partition_point(|tu| tu[0] < *v);
            self.kept[lo..].iter().take_while(|tu| tu[0] == *v).collect()
        } else {
            self.kept.iter().filter(|tu| tu[entity] == *v).collect()
        };
        (self.anchored.get(v), latest)
    }

    /// A tuple of the stream at `key`, received at instant `r`: a later
    /// receipt of a fact, one with the same `identity` at the key, replaces
    /// it (K-4.2). Only the rows of the key received at earlier instants
    /// are searched, and the instant's own when it has brought the identity
    /// already (two versions of one fact), so a bar received whole searches
    /// none. An instant's rows that arrive in ascending order of identity
    /// cannot hold one twice and are not hashed; the first out of that
    /// order hashes those before it, and the rest are hashed as they come.
    /// A row that keeps a block in entity order does not mark its key
    /// dirty.
    pub fn insert_received(&mut self, key: i64, tuple: Tuple, identity: &[usize], r: i64) {
        self.inserted += 1;
        let Store {
            by_time,
            entity_pos,
            dirty,
            runs,
            open,
            ..
        } = self;
        if runs.as_ref().is_none_or(|(at, _)| *at != r) {
            *runs = Some((r, FxHashMap::default()));
        }
        let runs = &mut runs.as_mut().expect("just set").1;
        let block = block_for(by_time, open, key, tuple.len());
        let len = block.len();
        let run = runs.entry(key).or_default();
        if run.after != len || run.after == run.start {
            // A block whose key is not dirty is in entity order.
            *run = Run {
                start: len,
                after: len,
                ascending: true,
                seen: FxHashSet::default(),
                ordered: entity_pos.is_some() && !dirty.contains(&key),
            };
        }
        let same = |t: &[Value]| identity.iter().all(|&i| t[i] == tuple[i]);
        let found = match (0..run.start).find(|&i| same(block.row(i))) {
            Some(i) => Some(i),
            None if run.ascending && (run.start == len || identity_after(block.row(len - 1), &tuple, identity)) => None,
            None => {
                if run.ascending {
                    run.ascending = false;
                    run.seen = (run.start..len).map(|i| identity_hash(block.row(i), identity)).collect();
                }
                if run.seen.contains(&identity_hash(&tuple, identity)) {
                    (run.start..len).find(|&i| same(block.row(i)))
                } else {
                    None
                }
            }
        };
        match found {
            Some(i) => block.set(i, tuple),
            None => {
                if !run.ascending {
                    run.seen.insert(identity_hash(&tuple, identity));
                }
                if let Some(e) = *entity_pos {
                    if run.ordered && len > 0 && tuple[e] < block.row(len - 1)[e] {
                        run.ordered = false;
                        dirty.insert(key);
                    }
                }
                block.push(tuple);
                run.after = len + 1;
            }
        }
    }

    /// `insert_received` as it was before an instant's rows in ascending
    /// order went unhashed: every row hashed, every push marking its key
    /// dirty. The oracle of `store_tests`.
    #[cfg(test)]
    fn insert_received_hashed(&mut self, key: i64, tuple: Tuple, identity: &[usize], r: i64) {
        self.inserted += 1;
        let Store {
            by_time,
            entity_pos,
            dirty,
            runs,
            open,
            ..
        } = self;
        if runs.as_ref().is_none_or(|(at, _)| *at != r) {
            *runs = Some((r, FxHashMap::default()));
        }
        let runs = &mut runs.as_mut().expect("just set").1;
        let block = block_for(by_time, open, key, tuple.len());
        let len = block.len();
        let run = runs.entry(key).or_default();
        if run.after != len || run.seen.is_empty() {
            *run = Run {
                start: len,
                after: len,
                ..Run::default()
            };
        }
        let same = |t: &[Value]| identity.iter().all(|&i| t[i] == tuple[i]);
        let ident = identity_hash(&tuple, identity);
        let found = match (0..run.start).find(|&i| same(block.row(i))) {
            Some(i) => Some(i),
            None if run.seen.contains(&ident) => (run.start..len).find(|&i| same(block.row(i))),
            None => None,
        };
        match found {
            Some(i) => block.set(i, tuple),
            None => {
                block.push(tuple);
                run.seen.insert(ident);
                run.after = len + 1;
                if entity_pos.is_some() {
                    dirty.insert(key);
                }
            }
        }
    }

    /// Index the store by `entity_pos` (every block re-sorted on first use).
    pub fn index_by(&mut self, entity_pos: Option<usize>) {
        self.entity_pos = entity_pos;
        self.dirty = if entity_pos.is_some() { self.by_time.keys().copied().collect() } else { BTreeSet::new() };
        // Every block may be out of order now: no run is known to have kept its block's.
        self.runs = None;
    }

    /// The tuples at `key`, narrowed to those whose entity is `entity` when
    /// the store is indexed and the entity is bound (a superset of the
    /// matches otherwise: callers still filter on the full pattern).
    pub fn lookup(&mut self, key: i64, entity: Option<&Value>) -> RowSlice<'_> {
        let Some(e) = self.entity_pos else {
            return self.by_time.get(&key).map(|v| v.all()).unwrap_or_default();
        };
        let Some(block) = self.by_time.get_mut(&key) else { return RowSlice::default() };
        if self.dirty.remove(&key) {
            block.sort_by_column(e);
            // The sort moves the run's tuples among the earlier ones.
            if let Some((_, runs)) = &mut self.runs {
                runs.remove(&key);
            }
        }
        match entity {
            Some(v) => {
                let lo = block.partition_point(|t| t[e] < *v);
                let hi = block.partition_point(|t| t[e] <= *v);
                block.slice(lo, hi)
            }
            None => block.all(),
        }
    }

    /// Sort every dirty block now, so that `lookup_sealed` can read without
    /// writing (the worker kernels of `parallel.rs`).
    pub fn seal(&mut self) {
        let Some(e) = self.entity_pos else {
            self.dirty.clear();
            return;
        };
        for key in std::mem::take(&mut self.dirty) {
            if let Some(block) = self.by_time.get_mut(&key) {
                block.sort_by_column(e);
                if let Some((_, runs)) = &mut self.runs {
                    runs.remove(&key);
                }
            }
        }
    }

    /// `lookup` over a sealed store: the block is sorted already.
    pub fn lookup_sealed(&self, key: i64, entity: Option<&Value>) -> RowSlice<'_> {
        debug_assert!(!self.dirty.contains(&key), "a worker read a dirty block (seal the stores before the step)");
        let Some(e) = self.entity_pos else {
            return self.by_time.get(&key).map(|v| v.all()).unwrap_or_default();
        };
        let Some(block) = self.by_time.get(&key) else { return RowSlice::default() };
        match entity {
            Some(v) => {
                let lo = block.partition_point(|t| t[e] < *v);
                let hi = block.partition_point(|t| t[e] <= *v);
                block.slice(lo, hi)
            }
            None => block.all(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct RelInfo {
    pub name: String,
    pub key_pos: usize,
    pub inputs: Vec<usize>,
    pub stored: bool,
    pub cal: Cal,
    pub rules: Vec<usize>,
    pub entity_positions: Vec<usize>,
    /// A fact's key besides its time (ERRATA E-35): the entity arguments,
    /// then the labels. A stored relation holds one tuple per identity at
    /// a time (K-3.3); a later one is a revision and replaces it (K-4.2).
    pub identity: Vec<usize>,
}

#[derive(Debug)]
pub(crate) struct CompiledRule {
    pub idx: usize,
    pub slots: FxHashMap<String, usize>,
    pub nslots: usize,
    pub label: String,
    /// The slot of the head's first entity variable: the instrument whose
    /// sessions a per-instrument calendar ranges over.
    pub entity_slot: Option<usize>,
    /// The universe's view on a coarser calendar whose bucket window ranges
    /// over the bucket's last bar (08-levels L-9.3, rewrite R10): the
    /// universe holds on in every bucket, by its rules and, where one reads
    /// `session_of`, by the sessions this kernel was given (guard G6).
    pub last_bar: bool,
    /// The parameters of the rule's unit by name, with the values the run
    /// uses (the overrides applied): what a parameter in the rule evaluates
    /// to, read on every row that tests one.
    pub params: FxHashMap<String, Value>,
}

pub type Env = Vec<Option<Value>>;

/// The explanation of why a rule did or did not fire at a bar (section 7, diagnostics).
#[derive(Clone, Debug)]
pub struct Explanation {
    pub rule: String,
    pub t: i64,
    /// Variables pre-bound for this explanation, with the shown values.
    pub bindings: Vec<(String, String)>,
    pub solutions: usize,
    /// Index and text of the first body literal with no solution, if any.
    pub failed_at: Option<(usize, String)>,
    /// The variables of the first solution with their values, by name, when
    /// the rule fired: the instance a reader can check against the data.
    pub solution: Vec<(String, String)>,
    /// The bindings of the first instance entering the excluding literal,
    /// when the rule did not fire (the `failure` table's bindings).
    pub at_failure: Vec<(String, String)>,
}

impl std::fmt::Display for Explanation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let with = if self.bindings.is_empty() {
            String::new()
        } else {
            format!(" with {}", self.bindings.iter().map(|(v, x)| format!("{} = {}", v, x)).collect::<Vec<_>>().join(", "))
        };
        match &self.failed_at {
            Some((i, text)) => write!(
                f,
                "rule {} did not fire at {}{}: literal {} `{}` has no solution",
                self.rule,
                time::format_timestamp(self.t),
                with,
                i + 1,
                text
            ),
            None => {
                write!(f, "rule {} fired at {}{} with {} solution(s)", self.rule, time::format_timestamp(self.t), with, self.solutions)?;
                if !self.solution.is_empty() {
                    write!(f, "; first solution: {}", self.solution.iter().map(|(v, x)| format!("{} = {}", v, x)).collect::<Vec<_>>().join(", "))?;
                }
                Ok(())
            }
        }
    }
}

/// One walk of `Kernel::rows_back_from` kept by the trim (`rows_back_trim`).
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct RowsBack {
    /// The labels the window's calendar had.
    labels: usize,
    /// The bar walked from, and the first bar from which the walk may differ.
    from: i64,
    until: i64,
    /// The bar reached; `None` where the calendar had too few labels.
    back: Option<i64>,
}

#[derive(Clone)]
pub struct Kernel<'p> {
    /// The program the kernel evaluates: the checked one, or the lowered copy
    /// with its constants folded (compiler design, R6).
    pub(crate) prog: &'p Program,
    /// The checked program as written, for diagnostics in the author's words.
    pub(crate) source: &'p Program,
    /// The plan (compiler design, "Lower"): per rule the evaluation order of
    /// its body, the rules that contribute no work, the aggregation literals
    /// sharing one window state, and the plan's name.
    pub(crate) plan_order: Vec<Option<Arc<Vec<usize>>>>,
    /// Evaluate every rule in its written order rather than the plan's
    /// (`why not ... in written order`, V-8.3).
    pub(crate) written_order: bool,
    /// The instruments' ids in the data layer, set when the kernel is
    /// bound (what the outputs name an instrument by, K-7.1).
    pub(crate) data_ids: outputs::Ids,
    /// The run's identity (Definition A-4.1), set when it is bound: what a
    /// checkpoint is verified against (K-4.7).
    pub(crate) identity: Identity,
    pub(crate) skip_rule: Vec<bool>,
    pub(crate) shared_windows: FxHashMap<(usize, usize), usize>,
    pub(crate) plan_label: String,
    /// Per rule and written body literal: bindings in, bindings out, calls at
    /// which the literal emptied the survivors.
    pub(crate) literal_counts: Vec<Vec<(u64, u64, u64)>>,
    pub symbols: Symbols,
    pub(crate) stores: Shared<Vec<Store>>,
    /// Shared so that a call holds its relation's facts without copying them.
    pub(crate) rels: Vec<Arc<RelInfo>>,
    pub(crate) rel_ids: HashMap<String, usize>,
    pub(crate) compiled: Vec<Arc<CompiledRule>>,
    pub(crate) memo: Shared<Memo>,
    /// A worker's own derivations during a step (`parallel.rs`).
    pub(crate) overlay: Memo,
    /// This kernel's worker index, `None` for the main kernel.
    pub(crate) worker: Option<usize>,
    /// The worker kernels of the main kernel, made on the first step.
    pub(crate) workers: Vec<Kernel<'p>>,
    /// Per rule, whether its rows after the first literal are independent
    /// across entities (no cross-sectional literal).
    pub(crate) parallel_ok: Vec<bool>,
    /// Per rule, whether its body holds a window aggregate: such a rule is
    /// cut at any row count, so its window groups live on one worker.
    pub(crate) rule_has_window: Vec<bool>,
    /// The open-loop derived relations in stratum order, warmed before a
    /// decision when the run has workers, and those of them the last
    /// decision demanded (what the next one warms).
    pub(crate) warm_rels: Vec<usize>,
    pub(crate) warm_next: Option<Vec<usize>>,
    /// Per relation, whether anything in the run reads it (`read_relations`):
    /// a streamed tuple of a relation nothing reads is not kept (E-127).
    pub(crate) read_rels: Vec<bool>,
    /// The temporally recursive derived relations (a rule reads its head at
    /// a strictly earlier bar: a total-return index, a cumulative split):
    /// extended at every barrier before the stores are trimmed (E-126).
    pub(crate) recursive_rels: Vec<usize>,
    /// Per relation, whether a chain of reads leads from it back to itself
    /// (through its own rules or another relation's): a derivation of it at
    /// a bar may ask for it at an earlier one, and that one for an earlier
    /// still. What `Kernel::extend_chain` derives forward (ERRATA E-194).
    pub(crate) cyclic: Vec<bool>,
    /// The derivations in progress on this thread, one inside another
    /// (`Kernel::call`), and the count at which the chain being extended
    /// forward began (`Kernel::extend_chain`, ERRATA E-194).
    pub(crate) chain_depth: usize,
    pub(crate) chain_base: usize,
    /// A scratch vector for a window group's fresh bars.
    pub(crate) fresh_scratch: Vec<i64>,
    /// The solutions of a rows window's conjunction at the bar for every row
    /// of the block being solved (`eval::prefetch_rows_window`), and the row
    /// the block solver is at.
    pub(crate) prefetch: Option<eval::Prefetch>,
    pub(crate) prefetch_bucket: Option<eval::PrefetchBucket>,
    pub(crate) prefetch_row: usize,
    /// `R(...) asof T` on a derived relation: for (relation, the atom's
    /// bound terms with the key unbound, bar) the latest bar at or before
    /// it with a matching tuple, a cache like `memo` (E-132: the entity is
    /// in the key).
    pub(crate) asof_memo: FxHashMap<AsofKey, Option<i64>>,
    pub(crate) in_progress: FxHashSet<MemoKey>,
    /// Calls that halted on a stuck instance, by memo key (see `call`).
    pub(crate) memo_errors: FxHashMap<MemoKey, RunError>,
    /// The instances a call left stuck on a partial operation (section 7:
    /// a ⊥ instance halts the run where a decision demands it, and only
    /// there): by memo key, the partial head tuple of each with its error.
    /// A later call whose pattern meets one halts; one that does not reads
    /// the live tuples.
    pub(crate) memo_stuck: FxHashMap<MemoKey, Arc<StuckSet>>,
    pub(crate) domains: HashMap<Cal, BTreeSet<i64>>,
    /// Every calendar's labels over the whole dataset (the bars' keys, the
    /// periods' last bars, the sessions): what a fold opens buckets from.
    pub(crate) schedule: HashMap<Cal, BTreeSet<i64>>,
    /// Each instrument's sessions as (open, label) pairs by label (3.5), for
    /// the `sessions` calendars, `session_of` and the session constraints.
    pub(crate) sessions: FxHashMap<Sym, Arc<Vec<(i64, i64)>>>,
    /// Each instrument's session labels: its domain on the `sessions` calendar.
    pub(crate) session_domains: FxHashMap<Sym, BTreeSet<i64>>,
    /// The `clock(A, @T)` relation of a session-offset clock.
    pub(crate) clock_rel: Option<usize>,
    pub(crate) cfg: ExecConfig,
    /// The pushed-down aggregate literals' answers, by (rule, literal).
    pub(crate) pushed: FxHashMap<(usize, usize), Arc<pushdown::Pushed>>,
    /// The kernel's stores for the executor's bar levels (08-levels, L-5;
    /// ERRATA E-222): per role, the role's relation and the store of its
    /// level, whether or not a run delivers it.
    pub(crate) level_stores: Vec<(levels::Role, usize, usize)>,
    /// Per role, the store the stream fills with the role's level in this
    /// run: its own, or a delivered literal's that asked the same request.
    /// The accessors read it at the decision bar and no base bar.
    pub(crate) bar_levels: [Option<usize>; 5],
    /// The cache objects the stream carries for a bar level alone, each
    /// with the store its rows go to (`bind::Decoder`).
    pub(crate) level_objects: Vec<(String, usize)>,
    /// A session on levels (08-levels, L-10; ERRATA E-226): whether this
    /// run reads the levels its stream makes; the program's relations they
    /// cover, whose rows the stream counts, and the stored names of those;
    /// the relation each covered one's buckets without a level arrive in,
    /// with the program's name of the relation they are rows of; the level
    /// rows the stream withdrew, by store, label and instrument; and the
    /// tuples the stream carried beyond the session's own (a bucket's rows
    /// sent again, a withdrawal), which a late record's seq leaves out.
    pub(crate) session_levels: bool,
    pub(crate) covered: Vec<bool>,
    pub(crate) covered_stored: Vec<String>,
    pub(crate) rows_objects: Vec<(String, String)>,
    pub(crate) level_gone: FxHashSet<(usize, i64, Sym)>,
    pub(crate) session_extra: u64,
    /// The stored relations the fold drops and the stream counts without
    /// carrying (E-158, E-220): every reader of each reads a level.
    pub(crate) left: Vec<bool>,
    /// A bar level read at an instant that is no decision bar, noted for
    /// the fold to halt on: a level answers its labels alone.
    pub(crate) off_level: Arc<std::sync::Mutex<Option<(usize, i64)>>>,
    /// The instant of the last barrier the fold passed: every tuple received
    /// by it is held, so a pushed answer that waits on no later receipt is
    /// what the kernel computes (ERRATA E-47). Before the first barrier (a
    /// kernel just built or restored) it is no instant, and no pushed answer
    /// is read; after the fold it stays the last barrier's.
    pub(crate) now: i64,
    /// The latest receipt among the tuples received and among the pushed
    /// answers read since the last decision barrier's checks (what
    /// `inv.no_read_past` and `inv.pushdown_receipt` compare with at(T)).
    pub(crate) received_r: i64,
    /// The tuples the stream delivered per relation id since the kernel
    /// was built (a resumed run's count starts at its checkpoint; the
    /// total, `KernelStats::received_rows`, is kept across it).
    pub(crate) received: Vec<u64>,
    pub(crate) pushed_read_r: i64,
    pub(crate) price_rel: Option<usize>,
    pub(crate) price_col: usize,
    pub(crate) volume_rel: Option<usize>,
    pub(crate) volume_col: usize,
    /// The price relation's open, high and low companions (`open` next to
    /// `close`, `open_m` next to `close_m`), with their price columns: what
    /// market-on-open, limit and stop orders execute against.
    pub(crate) open_rel: Option<(usize, usize)>,
    pub(crate) high_rel: Option<(usize, usize)>,
    pub(crate) low_rel: Option<(usize, usize)>,
    pub(crate) last_price: FxHashMap<Sym, f64>,
    pub(crate) params: FxHashMap<(String, String), Value>,
    /// The bound instruments' symbols to the kernel's (identifier order).
    pub(crate) remap_syms: Vec<Sym>,
    /// The rows of every bar a windowed aggregation group has solved, by
    /// (rule, literal, the outer bindings the group reads), by bar.
    pub(crate) windows: FxHashMap<eval::WindowKey, eval::WindowCache>,
    /// For a `rows` window group, the earliest bar with rows when every bar
    /// before it is known to have none (where a walk back may stop).
    pub(crate) rows_floor: FxHashMap<eval::WindowKey, i64>,
    /// For a `rows` window group, the solved bars at which its anchor (the
    /// conjunction's first atom) holds: the group's rows.
    pub(crate) rows_anchor: FxHashMap<eval::WindowKey, BTreeSet<i64>>,
    /// Per (rule, literal): whether its rows window yields rows in
    /// environment order (see `eval::time_ordered`).
    pub(crate) time_ordered_memo: FxHashMap<(usize, usize), bool>,
    pub(crate) rows_plans: FxHashMap<(usize, usize), Arc<eval::RowsPlan>>,
    /// Per (rule, literal): what an aggregation's calls share.
    pub(crate) agg_plans: FxHashMap<(usize, usize), Arc<eval::AggPlan>>,
    pub(crate) rows_state: FxHashMap<eval::WindowKey, Box<eval::RowsState>>,
    /// Per rows window group, the state of its requests below the bars its
    /// first state holds (06-performance 3.5, Proposition 3.5).
    pub(crate) rows_behind: FxHashMap<eval::WindowKey, Box<eval::RowsState>>,
    /// The rows window groups' states dense by entity, one table per group
    /// with a state per entity (`eval::RowsPlan::ent`).
    pub(crate) ent_rows: Vec<eval::EntRows>,
    /// The window steps the block evaluator's window operator ran on the
    /// row path at a bar it then declined, by (rule, literal, binding):
    /// what the rules' derivation of the bar meets instead of running them
    /// again (`colops.rs`).
    pub(crate) rows_replay: Vec<colops::Replayed>,
    /// Per rule, the window steps that operator handed to the row path (an
    /// entity with no state yet, a bar the columns cannot read). Never
    /// stored.
    pub(crate) row_steps: Vec<u64>,
    /// Each calendar's time domain as a sorted vector, for the running
    /// sums' bar walk.
    pub(crate) domain_vecs: FxHashMap<(Cal, Option<Sym>), Arc<Vec<i64>>>,
    /// Memo retention (data-bundle doc, section 2, "State"): derived tuples
    /// older than `memo_horizon` seconds before the current bar (and than the
    /// last few bars) are dropped, except the latest of each relation read
    /// through `asof`, which a later bar may read however old, and with the
    /// whole history kept what `memo_pinned` and `keeps_behind` keep
    /// (E-190). `None` keeps everything (a lookback the program does not
    /// bound).
    pub(crate) memo_horizon: Option<i64>,
    pub(crate) asof_read: FxHashSet<usize>,
    /// In a run that keeps its whole history, the derived relations later
    /// bars read at old keys, whose results no eviction drops (E-190): those
    /// read through `asof` (a walk reaches each entity's own old bars since
    /// E-132), the temporally recursive ones (a read of an entity's
    /// previous row reaches back over a gap), the observed ones (their
    /// ledgers read every bar after the run). Empty when the stores are
    /// trimmed: such a run reads none of them behind its horizon (E-126).
    pub(crate) memo_pinned: FxHashSet<usize>,
    /// The longest `rows` window per resolution, in bars: a window cache
    /// that went cold re-solves up to that many bars back, so the memo keeps
    /// them (plus slack).
    pub(crate) rows_lookback: Vec<(Cal, usize)>,
    pub(crate) asof_memo_next: usize,
    /// Below this many results the memo is left alone.
    pub(crate) memo_min: usize,
    pub stats: KernelStats,
    pub(crate) labels: Symbols,
    /// The security table with ids in the kernel's symbol order, and the
    /// bundle date ticker literals and command-line names resolve at.
    pub(crate) securities: Vec<Security>,
    pub(crate) as_of: Option<i64>,
    /// The catalog's action relations, when the environment declares them.
    pub(crate) split_rel: Option<usize>,
    pub(crate) dividend_rel: Option<usize>,
    pub(crate) delisted_rel: Option<usize>,
    /// The equity class's `special_dividend`, what OCC adjusts strikes for.
    pub(crate) special_dividend_rel: Option<usize>,
    /// The option class's `quote` columns, when the program reads it.
    pub(crate) quote_cols: Option<crate::sim::option::QuoteCols>,
    /// Some instrument is an option: marks and volumes are its quote's.
    pub(crate) has_options: bool,
    /// What each equity literal of the program (a ticker; in an
    /// observation's `where`, an id or a ticker, E-191) resolved to.
    pub(crate) literal_equities: HashMap<String, Sym>,
    /// Contract terms by kernel symbol (futures); a symbol absent is a share.
    pub(crate) contracts: FxHashMap<Sym, Contract>,
    /// Each underlying's chain snapshots: the contracts known at an
    /// instant, each with its receipt (D-2.4 `chain_index`).
    pub(crate) chains: FxHashMap<Sym, BTreeMap<i64, Vec<(Sym, i64)>>>,
    /// Each futures root's contracts by bar (D-2.4 `continuous`), which the
    /// futures model reads (M-7d).
    #[allow(dead_code)]
    pub(crate) rolls: FxHashMap<Sym, Vec<bind::Roll>>,
    /// Each futures root's point value by day `(t, r, value)`, in the order
    /// of `t` (`multiplier_at`, ERRATA E-240).
    pub(crate) point_values: FxHashMap<Sym, Vec<(i64, i64, f64)>>,
    /// Under `greeks data`, each contract's rows `(t, r, values)`.
    pub(crate) greeks_rows: FxHashMap<Sym, Vec<(i64, i64, [f64; 6])>>,
    /// The program's chains (D-7.2): what its `chain` relation holds.
    pub(crate) chain_needs: Vec<ChainNeed>,
    /// Per relation: calls computed (memo misses), calls that derived a
    /// tuple, tuples derived; the coverage report of a run.
    pub(crate) coverage: Vec<(usize, usize, usize)>,
    /// Per relation, the seconds spent deriving it, its callees excluded
    /// (`--timing`'s per-relation table).
    pub(crate) derive_secs: Vec<f64>,
    pub(crate) derive_stack: Vec<(usize, std::time::Instant, f64)>,
    /// Per relation, the derivations that left a stuck instance or a halt
    /// at their key (`memo_stuck`, `memo_errors`), and those of at most
    /// `eval::SORTED_MIN` tuples: the bars an evaluator over whole blocks
    /// would decline, and those too small to gain by it. Beside the
    /// seconds in `--timing`'s per-relation table; never stored.
    pub(crate) stuck_bars: Vec<u64>,
    pub(crate) small_bars: Vec<u64>,
    /// Per relation, under the block evaluator: its plan over columns
    /// (`colplan.rs`), the bars it derived and those it declined to the
    /// rules, and the results built back into tuples from columns (row
    /// views). Never stored.
    pub(crate) col_plans: Vec<Option<Arc<colplan::ColPlan>>>,
    pub(crate) plan_bars: Vec<u64>,
    pub(crate) plan_declined_bars: Vec<u64>,
    pub(crate) row_views: Vec<u64>,
    /// Per relation, whether it reads the executor's state
    /// (`plan::planner::closed_loop`): never read as columns.
    pub(crate) closed_rels: Vec<bool>,
    /// The bar before which no plan runs and no relation is read as
    /// columns: the last cutoff of the memo's eviction and of the stores'
    /// trim, `i64::MAX` once the memo is cleared under trimming (a resumed
    /// run) until the next trim. `evict_cutoff` is the eviction's last: no
    /// bucket before it is held, and what the eviction kept is of bars
    /// before it. `trim_cutoff` is the latest cutoff the stores were trimmed
    /// at once a row was dropped (`i64::MIN` while they hold every row):
    /// with the two the kernel knows where its history ends whatever the
    /// memo holds (E-135, E-181).
    pub(crate) horizon_floor: i64,
    pub(crate) evict_cutoff: i64,
    pub(crate) trim_cutoff: i64,
    /// The results a late tuple dropped with the stores trimmed, to be
    /// derived again at the next decision barrier before the bar reads any
    /// of them (`rederive_late`, E-181), and the earliest bar such a tuple
    /// was received at since (`i64::MAX`: none).
    pub(crate) redo: Vec<MemoKey>,
    pub(crate) late_from: i64,
    /// Per relation, the earliest key the run's window can reach
    /// (`reach::window_floors`, ERRATA E-183): the fold keeps no tuple of
    /// the stream keyed before it, and a read before it is refused
    /// (`behind_reach`). Empty when the window bounds nothing, and in a run
    /// that keeps its history (`ExecConfig::trim_stores` off).
    pub(crate) floors: Vec<i64>,
    /// The first read behind a relation's floor that could not be refused
    /// where it was made (a store's block is read without a `Result`): the
    /// relation and the bar. The fold halts on it at the end of the bar;
    /// the worker kernels share it.
    pub(crate) behind: Arc<std::sync::Mutex<Option<(usize, i64)>>>,
    /// Per `rows_lookback` entry, the latest bar of its calendar the
    /// eviction last walked back from and the bar it reached.
    pub(crate) rows_back: Vec<(i64, i64)>,
    /// Per `rows_lookback` entry, the trim's own walk (`trim_stores`, a
    /// slack further back than the eviction's): the labels its calendar
    /// had and the bar it was walked from, the bar before which the walk
    /// from any later bar is the same walk (the next label of the calendar
    /// or of an instrument's own), and the bar it reached, or that the
    /// calendar had too few labels.
    pub(crate) rows_back_trim: Vec<RowsBack>,
    /// The bar the chains of reads were last followed back from, and the
    /// bar they reached (`chain_floor`); `chain_from` is, per relation, the
    /// earliest bar a derivation of it was asked for at along them. A
    /// derivation at or after that bar reads rows the horizon holds; one
    /// before it (a key a rule took from a tuple) is followed by itself
    /// (`reads_dropped`), and `reach_seen` remembers per relation the
    /// earliest bar found to read held rows with the bar it reached, and
    /// the latest found to read rows the trim dropped.
    pub(crate) chain_back: (i64, i64),
    pub(crate) chain_from: Vec<i64>,
    pub(crate) reach_seen: Vec<(i64, i64, i64)>,
    /// What is kept of each entity behind the horizon (ERRATA E-184), per
    /// relation. `entity_kept`: a derived relation with an entity and no
    /// input that a read can reach behind the horizon
    /// (`reach::reads_behind`), or a temporal recursion; the eviction keeps
    /// each entity's latest tuples of it (`Memo::latest_rows`). `warm_kept`:
    /// the open-loop ones, in stratum order, derived at every label of their
    /// calendar as the fold passes it (`keep_entities`), so that what the
    /// eviction keeps is each entity's latest tuples, not those some read
    /// happened to ask for; `warmed_to`, the last label each was derived at.
    /// `checked_to`: the eviction's cutoff up to which each was found
    /// derived at every label (`i64::MAX` before its first warm-up), and
    /// `known_from` the earliest label it was found so from: behind the
    /// horizon, an entity with no tuple kept at a key from there on had none
    /// there (`i64::MAX`: nothing is known).
    pub(crate) entity_kept: Vec<bool>,
    pub(crate) warm_kept: Vec<usize>,
    pub(crate) warmed_to: Vec<i64>,
    pub(crate) checked_to: Vec<i64>,
    pub(crate) known_from: Vec<i64>,
    /// `stored_kept`: a stored relation read at such a key, whose trim keeps
    /// each identity's latest row and each entity's rows at its anchors
    /// (`Store::trim_keeping`). `walked`: the derived relations read as of a
    /// bar with no floor (an entity's previous row walks `universe` back),
    /// and `anchors`, per such relation and entity, the latest key of a
    /// tuple the eviction dropped: the key a read at the entity's previous
    /// row lands on once that row is behind the horizon.
    pub(crate) stored_kept: Vec<bool>,
    pub(crate) walked: Vec<usize>,
    pub(crate) anchors: Arc<FxHashMap<(usize, Value), i64>>,
    /// What the build noticed about the program against this data (a label
    /// the data never carries); reported with the run's warnings.
    pub(crate) run_warnings: Vec<RunWarning>,
    /// Record the summary state of every windowed aggregation group at
    /// every bar it serves (the `summary` state table of the compiler
    /// design, section 7.2); off by default.
    pub(crate) recording: bool,
    pub(crate) summary_rows: Vec<SummaryRow>,
}

/// A dynamic need as the kernel's `chain` evaluates it (K-2.4, D-4.4): the
/// underlying resolved, the filters of the data layer's chain query, and the
/// program's relation the spot is read from.
#[derive(Clone, Debug)]
pub(crate) struct ChainNeed {
    pub underlying: Sym,
    pub filters: abt_wire::generated::abt::wire::ChainFilters,
    pub spot: String,
}

/// One row of the `summary` state table: a windowed aggregation group
/// (rule, literal, the outer bindings it reads) at a bar, with the rows it
/// held and, when running sums served it, the shifted moment sums.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SummaryRow {
    pub rule: usize,
    pub literal: usize,
    pub outer: Vec<Option<Value>>,
    pub bar: i64,
    pub agg: String,
    pub rows: usize,
    /// `running` (sliding compensated sums), `two_pass` (the window's rows
    /// solved whole), `cached rows` (a calendar window's per-bar rows).
    pub path: &'static str,
    pub shift: Option<(f64, f64)>,
    /// `Σx, Σy, Σx², Σy², Σxy` of the shifted values.
    pub sums: Option<[f64; 5]>,
    pub value: Option<f64>,
}

impl<'p> Kernel<'p> {
    /// A kernel over what Bind read of the data layer (K-4.1): the binding's
    /// instruments, labels, ticker spans and contract terms, and every
    /// calendar's labels as the schedule. It holds no fact yet: the fold
    /// feeds the stream's tuples (`insert_fact`) and opens each calendar's
    /// buckets at their barriers (`open_bucket`).
    pub fn bound(prog: &'p Program, bound: &bind::Bound, cfg: ExecConfig) -> Result<Kernel<'p>, RunError> {
        Kernel::build(prog, bound, cfg)
    }

    /// A bound kernel evaluating `prog` under a plan (compiler design,
    /// "Lower"): the plan's literal orders, infeasible rules, shared window
    /// states and folded constants are applied; everything else is `bound`.
    pub fn bound_planned(prog: &'p Program, lowered: &'p crate::lower::Lowered, bound: &bind::Bound, cfg: ExecConfig) -> Result<Kernel<'p>, RunError> {
        let mut k = Kernel::build(lowered.program_for(prog), bound, cfg)?;
        k.apply_plan(prog, lowered);
        Ok(k)
    }

    fn apply_plan(&mut self, source: &'p Program, lowered: &'p crate::lower::Lowered) {
        self.source = source;
        self.plan_label = lowered.label.clone();
        self.plan_order = (0..self.prog.rules.len())
            .map(|ri| {
                let order = lowered.order.get(ri)?;
                let written: Vec<usize> = (0..self.prog.rules[ri].body.len()).collect();
                (*order != written).then(|| Arc::new(order.clone()))
            })
            .collect();
        self.skip_rule = (0..self.prog.rules.len()).map(|ri| lowered.skip.get(ri).copied().unwrap_or(false)).collect();
        self.shared_windows = lowered.shared_windows.iter().map(|(k, v)| (*k, *v)).collect();
        // The numerics setting of the plan is the executor configuration's.
        self.cfg.running_sums = lowered.numerics == crate::lower::Numerics::Running;
        // The plans over columns follow the literal orders and the rules skipped.
        self.compile_col_plans();
    }

    /// The plan this kernel evaluates under (`written` when none was applied).
    /// Record the summary state of every windowed aggregation group at
    /// every bar it serves (section 7.2's `summary` table).
    pub fn record_summaries(&mut self, on: bool) {
        self.recording = on;
        if !on {
            self.summary_rows.clear();
        }
    }
    pub fn summary_rows(&self) -> &[SummaryRow] {
        &self.summary_rows
    }
    /// The aggregate literals the data layer's pass answers (K-4.5), by
    /// (rule, literal): they hold no window state here.
    pub fn pushed_literals(&self) -> Vec<(usize, usize)> {
        let mut out: Vec<(usize, usize)> = self.pushed.keys().copied().collect();
        out.sort_unstable();
        out
    }
    pub fn plan_label(&self) -> &str {
        &self.plan_label
    }

    fn build(prog: &'p Program, dataset: &bind::Bound, cfg: ExecConfig) -> Result<Kernel<'p>, RunError> {
        // Resolve string overrides by their parameter's type, as the checker
        // did for the program's own literals.
        let mut cfg = cfg;
        for (name, value) in cfg.param_overrides.iter_mut() {
            if let Lit::Str(s) = value {
                let (unit, pname) = name.split_once("::").unwrap_or((prog.strategy.as_str(), name.as_str()));
                if let Some(p) = prog.param(unit, pname) {
                    *value = if p.ty == Ty::Label { Lit::Label(s.clone()) } else { Lit::Entity(s.clone()) };
                }
            }
        }
        // Resolve every equity literal of the program (a ticker, as of the
        // bundle date, through the security table; the ticker is the id
        // without one), intern every label literal, then order ids by
        // identifier.
        let as_of = cfg.as_of.or_else(|| dataset.bundle_date());
        let mut symbols = dataset.symbols.clone();
        let mut labels = dataset.labels.clone();
        let mut literal_equities: HashMap<String, Sym> = HashMap::new();
        let mut unresolved: Vec<String> = Vec::new();
        // A label the data never carries makes every literal naming it false
        // (the Oct 9 study: `member(A, T, "SP500")` on data whose index is
        // `SPX` decided nothing, silently); the run warns, naming the labels
        // the data holds. A warning and not a refusal: a vocabulary member
        // the data happens not to carry (`"acquisition"` on data whose
        // delistings are all bankruptcies) is a legitimate literal that is
        // simply false here.
        let mut unknown_labels: Vec<String> = Vec::new();
        let mut intern = |l: &Lit| match l {
            Lit::Entity(s) => {
                if literal_equities.contains_key(s) {
                    return;
                }
                if dataset.securities.is_empty() {
                    let sym = symbols.intern(s);
                    literal_equities.insert(s.clone(), sym);
                } else {
                    match dataset.resolve_ticker(s, as_of) {
                        Ok(sym) => {
                            literal_equities.insert(s.clone(), sym);
                        }
                        Err(m) => unresolved.push(m),
                    }
                }
            }
            Lit::Label(s) => {
                if dataset.labels.get(s).is_none() {
                    unknown_labels.push(s.clone());
                }
                labels.intern(s);
            }
            _ => {}
        };
        for unit in prog.params.values() {
            for p in unit.values() {
                intern(&p.value);
            }
        }
        for (_, l) in &cfg.param_overrides {
            intern(l);
        }
        for rule in &prog.rules {
            for_each_lit(rule, &mut intern);
        }
        // A chain's underlying is named by its ticker, as a literal is.
        for c in &prog.demand.chains {
            intern(&Lit::Entity(c.underlying.clone()));
        }
        if let Some(m) = unresolved.first() {
            return Err(RunError::Config(m.clone()));
        }
        // An observation's `where A = "…"` (ERRATA E-191): an id of the
        // binding names that instrument, as `lit_value` always read it; any
        // other string is a ticker and names the security carrying it at the
        // bundle date, resolved once here as a rule's literal is. One that
        // names neither leaves the ledger without a row (`outputs::
        // where_pattern`, which does not intern it), and the run says so:
        // an observation decides nothing (V-8.4), so it warns where a rule's
        // literal refuses. Once per relation as written and literal: `observe
        // R` of a relation declared on several calendars observes each
        // instance `R@cal` with the same `where` (E-57).
        let mut unknown_observed: Vec<(String, String, String)> = Vec::new();
        for o in &prog.observes {
            let written = o.rel.split_once('@').map_or(o.rel.as_str(), |(r, _)| r);
            for (v, l) in &o.wheres {
                let Lit::Entity(s) = l else { continue };
                if literal_equities.contains_key(s) {
                    continue;
                }
                let sym = dataset
                    .symbols
                    .get(s)
                    .or_else(|| if dataset.securities.is_empty() { None } else { dataset.resolve_ticker(s, as_of).ok() });
                match sym {
                    Some(sym) => {
                        literal_equities.insert(s.clone(), sym);
                    }
                    None if unknown_observed.iter().any(|(r, _, u)| r == written && u == s) => {}
                    None => unknown_observed.push((written.to_string(), v.clone(), s.clone())),
                }
            }
        }
        let mut run_warnings: Vec<RunWarning> = dataset.warnings.clone();
        for (rel, v, s) in &unknown_observed {
            run_warnings.push(RunWarning {
                bias: "observation".into(),
                message: format!("`observe {} where {} = \"{}\"`: {}", rel, v, s, unobserved_why(dataset, v, s, as_of)),
            });
        }
        if !unknown_labels.is_empty() {
            unknown_labels.sort();
            unknown_labels.dedup();
            let mut present: Vec<&str> = dataset.labels.names().iter().map(|x| x.as_str()).collect();
            present.sort_unstable();
            let shown = if present.is_empty() {
                "none".to_string()
            } else if present.len() > 24 {
                format!("{}, ... ({} labels in all)", present[..24].join(", "), present.len())
            } else {
                present.join(", ")
            };
            let named: Vec<String> = unknown_labels.iter().map(|l| format!("`{}`", l)).collect();
            run_warnings.push(RunWarning {
                bias: "vocabulary".into(),
                message: format!(
                    "the label{} {} occur{} in no relation of the data, so every literal naming {} is false; the labels the data holds are: {}",
                    if named.len() > 1 { "s" } else { "" },
                    named.join(", "),
                    if named.len() > 1 { "" } else { "s" },
                    if named.len() > 1 { "them" } else { "it" },
                    shown
                ),
            });
        }
        // Corporate actions the data carries and the program does not load
        // (no `need actions`): the executor cannot apply what it never sees,
        // so the run says so rather than booking a split as a price move.
        let carried: Vec<&str> = if cfg.actions_in_prices { vec!["delisted"] } else { vec!["split", "dividend", "delisted"] };
        // Judged on the relations the data has, not on their tuples, so that
        // a truncated sample and a fold stopped early warn as the whole run.
        let ignored: Vec<&str> = carried.into_iter().filter(|r| dataset.has_relation(r) && !prog.relations.contains_key(*r)).collect();
        if !ignored.is_empty() {
            run_warnings.push(RunWarning {
                bias: "corporate actions".into(),
                message: format!(
                    "the data has {} and the program does not load {} (its data block has no `need actions`), so the executor applies none: {}",
                    ignored.join(", "),
                    if ignored.len() > 1 { "them" } else { "it" },
                    if ignored.contains(&"split") {
                        "a split moves the price and not the position, and a delisted name is never closed"
                    } else {
                        "a delisted name is never closed"
                    }
                ),
            });
        }
        // The vocabularies the executor writes `spec` and `margin_by` in
        // (K-2.4, E-4).
        if prog.class == "option" {
            for w in ["call", "put", "american", "european", "physical", "cash"] {
                labels.intern(w);
            }
        }
        if !cfg.margin_models.is_empty() {
            for w in ["published", "reg_t", "portfolio", "span", "approx"] {
                labels.intern(w);
            }
        }
        let (symbols, remap) = symbols.sorted();
        let (labels, _) = labels.sorted();
        let literal_equities: HashMap<String, Sym> = literal_equities.into_iter().map(|(k, s)| (k, remap[s as usize])).collect();
        let securities: Vec<Security> = dataset
            .securities
            .iter()
            .map(|s| Security {
                id: remap[s.id as usize],
                ..s.clone()
            })
            .collect();
        let contracts: FxHashMap<Sym, Contract> = dataset
            .contracts
            .iter()
            .map(|(s, c)| {
                let mut c = c.clone();
                if let Some(o) = c.option.as_mut() {
                    o.underlying = remap[o.underlying as usize];
                }
                (remap[*s as usize], c)
            })
            .collect();
        let chains: FxHashMap<Sym, BTreeMap<i64, Vec<(Sym, i64)>>> = dataset
            .chains
            .iter()
            .map(|(u, snaps)| (remap[*u as usize], snaps.iter().map(|(t, v)| (*t, v.iter().map(|(s, r)| (remap[*s as usize], *r)).collect())).collect()))
            .collect();
        let rolls: FxHashMap<Sym, Vec<bind::Roll>> = dataset
            .rolls
            .iter()
            .map(|(root, v)| {
                (
                    remap[*root as usize],
                    v.iter()
                        .map(|r| bind::Roll {
                            contract: remap[r.contract as usize],
                            ..r.clone()
                        })
                        .collect(),
                )
            })
            .collect();
        let point_values: FxHashMap<Sym, Vec<(i64, i64, f64)>> = dataset.point_values.iter().map(|(s, v)| (remap[*s as usize], v.clone())).collect();
        let greeks_rows: FxHashMap<Sym, Vec<(i64, i64, [f64; 6])>> = dataset.greeks.iter().map(|(s, v)| (remap[*s as usize], v.clone())).collect();
        let chain_needs: Vec<ChainNeed> = prog
            .demand
            .chains
            .iter()
            .filter_map(|c| {
                let underlying = *literal_equities.get(&c.underlying)?;
                Some(ChainNeed {
                    underlying,
                    filters: bind::chain_filters(c),
                    spot: c.spot.clone(),
                })
            })
            .collect();
        // Relation table.
        let mut rels = Vec::new();
        let mut rel_ids = HashMap::new();
        for (name, sig) in &prog.relations {
            let key_pos = sig.key_pos().ok_or_else(|| RunError::Internal(format!("relation `{}` has no temporal key", name)))?;
            let stored = matches!(sig.kind, Kind::Primitive { .. } | Kind::Executor | Kind::KernelState);
            rel_ids.insert(name.clone(), rels.len());
            rels.push(Arc::new(RelInfo {
                name: name.clone(),
                key_pos,
                inputs: vec![],
                stored,
                cal: sig.cal.clone(),
                rules: prog.rules_for(name),
                entity_positions: sig.args.iter().enumerate().filter(|(_, a)| a.ty.is_entity()).map(|(i, _)| i).collect(),
                identity: sig
                    .args
                    .iter()
                    .enumerate()
                    .filter(|(i, a)| *i != key_pos && a.ty.is_entity())
                    .chain(sig.args.iter().enumerate().filter(|(i, a)| *i != key_pos && a.ty == Ty::Label))
                    .map(|(i, _)| i)
                    .collect(),
            }));
        }
        // The kernel's own stored relations (ERRATA E-157): one for each
        // aggregate literal the stream can deliver, holding its answers by
        // label, after the program's relations and outside its signatures,
        // so that the program's hash, the run's id and the stores a
        // checkpoint holds depend on the program alone.
        for ((ri, li), cal) in pushdown::deliverable_literals(prog) {
            rels.push(Arc::new(RelInfo {
                name: pushdown::delivered_name(prog, ri, li),
                key_pos: 1,
                inputs: vec![],
                stored: true,
                cal,
                rules: vec![],
                entity_positions: vec![0],
                identity: vec![0],
            }));
        }
        // And one for each bar relation the executor may read over a
        // decision bucket (08-levels, L-5; ERRATA E-222), holding the
        // bucket's summary by label.
        let mut level_stores = Vec::new();
        for (role, name) in levels::candidates(prog, cfg.price_relation.as_deref(), cfg.volume_relation.as_deref()) {
            level_stores.push((role, rel_ids[&name], rels.len()));
            rels.push(Arc::new(RelInfo {
                name: levels::level_name(&name, role),
                key_pos: 1,
                inputs: vec![],
                stored: true,
                cal: prog.decision_cal.clone(),
                rules: vec![],
                entity_positions: vec![0],
                identity: vec![0],
            }));
        }
        // Stores and time domains.
        let mut stores: Vec<Store> = rels
            .iter()
            .map(|r| {
                let mut st = Store::default();
                st.index_by(r.entity_positions.first().copied());
                st
            })
            .collect();
        // The base domain: the keys of the stored relations at the base
        // calendar that are read at their own bars (bars and session
        // labels); a catalog relation or a series read as of the bar
        // contributes no bar.
        let own_bar: Vec<bool> = rels
            .iter()
            .map(|r| prog.relations.get(&r.name).map(|s| s.cal == Cal::Base && s.native.is_none()).unwrap_or(false))
            .collect();
        // The calendars' sources, as Bind read them: the keys of the
        // relations read at their own bars, the sessions, and the prints a
        // session-offset clock is placed on (in the kernel's symbol order).
        let _ = &own_bar;
        let base_bars: BTreeSet<i64> = dataset.base_bars.clone();
        let session_rows: Vec<(Sym, i64, i64)> = dataset.sessions.iter().map(|(s, open, label)| (remap[*s as usize], *open, *label)).collect();
        let prints: FxHashMap<Sym, BTreeSet<i64>> = dataset.prints.iter().map(|(s, ts)| (remap[*s as usize], ts.clone())).collect();
        // The sessions by instrument, and the calendars' domains (3.1, 3.5):
        // a civil calendar's labels are the last base bar of each period;
        // the sessions calendar's labels are the session labels.
        let mut sessions: FxHashMap<Sym, Arc<Vec<(i64, i64)>>> = FxHashMap::default();
        {
            let mut by_sym: BTreeMap<Sym, Vec<(i64, i64)>> = BTreeMap::new();
            for (sym, open, label) in session_rows {
                by_sym.entry(sym).or_default().push((open, label));
            }
            for (sym, mut v) in by_sym {
                v.sort_by_key(|(_, l)| *l);
                v.dedup_by_key(|(_, l)| *l);
                sessions.insert(sym, Arc::new(v));
            }
        }
        let mut domains: HashMap<Cal, BTreeSet<i64>> = HashMap::new();
        let mut wanted: BTreeSet<Cal> = prog.calendars.values().cloned().collect();
        wanted.extend(prog.relations.values().map(|s| s.cal.clone()));
        wanted.insert(prog.decision_cal.clone());
        wanted.insert(Cal::Base);
        for cal in wanted {
            let dom: BTreeSet<i64> = match &cal {
                Cal::Base => base_bars.clone(),
                Cal::Sessions => sessions.values().flat_map(|v| v.iter().map(|(_, l)| *l)).collect(),
                Cal::SessionsOf(root) => {
                    let sym = sessions_root(&securities, &symbols, root, as_of.unwrap_or(0));
                    sym.and_then(|s| sessions.get(&s)).map(|v| v.iter().map(|(_, l)| *l).collect()).unwrap_or_default()
                }
                // On a class that trades in sessions a civil period is one
                // of trade dates (ERRATA E-219). The key is monotone in the
                // bar, so a period is the bars after the label before its
                // own, the bucket the kernel and the data layer's pass read
                // at the label (`decision_bucket`, `bucket(C)`).
                civil => {
                    let mut last: BTreeMap<i64, i64> = BTreeMap::new();
                    for &t in &base_bars {
                        let k = time::period_key_on(civil, t, prog.trade_dates);
                        let e = last.entry(k).or_insert(t);
                        if t > *e {
                            *e = t;
                        }
                    }
                    last.into_values().collect()
                }
            };
            domains.insert(cal, dom);
        }
        // The schedule is every calendar's labels over the binding; the
        // domains start empty and grow as the stream's barriers open their
        // buckets.
        let schedule = domains.clone();
        for d in domains.values_mut() {
            d.clear();
        }
        // Compiled rules: variable slots.
        // The universe's views read at their buckets' last bars (08-levels
        // L-9.3): where the rules show the universe to hold on in a bucket,
        // and, for a rule that reads `session_of`, where each instrument's
        // sessions are apart (guard G6: a session opens before its label
        // and no earlier than the label of the one before it), so that
        // every bar of an instrument's session bucket is a bar of that
        // session.
        let sessions_apart = sessions.values().all(|v| v.iter().all(|(open, label)| open < label) && v.windows(2).all(|w| w[0].1 <= w[1].0));
        let last_bars: FxHashSet<usize> = crate::analysis::levels::last_bars(prog).into_iter().filter(|l| !l.sessions || sessions_apart).map(|l| l.rule).collect();
        let mut compiled = Vec::new();
        for (i, rule) in prog.rules.iter().enumerate() {
            let mut slots: FxHashMap<String, usize> = FxHashMap::default();
            collect_vars(rule, &mut |v| {
                let n = slots.len();
                slots.entry(v.to_string()).or_insert(n);
            });
            let nslots = slots.len();
            let entity_slot = prog.relations.get(&rule.head.name).and_then(|sig| {
                sig.args.iter().zip(&rule.head.terms).find_map(|(a, t)| match t {
                    Term::Var(v, _) if a.ty.is_entity() => slots.get(v).copied(),
                    _ => None,
                })
            });
            compiled.push(CompiledRule {
                idx: i,
                slots,
                nslots,
                label: prog.rule_label(i),
                entity_slot,
                last_bar: last_bars.contains(&i),
                params: FxHashMap::default(),
            });
        }
        // A window that ends before it starts holds no bar, and the run
        // ended on "the data has no bars on the decision calendar": the
        // data was blamed for the request (ERRATA E-201).
        if let (Some(start), Some(end)) = (cfg.start, cfg.end) {
            if end < start {
                return Err(RunError::Request(format!(
                    "the run's window ends before it starts: it runs from {} to {}",
                    time::format_timestamp(start),
                    time::format_timestamp(end)
                )));
            }
        }
        // Parameters.
        let mut params = FxHashMap::default();
        let mut sym_tmp = symbols.clone();
        let mut lab_tmp = labels.clone();
        for (unit, ps) in &prog.params {
            for (name, p) in ps {
                params.insert((unit.clone(), name.clone()), lit_value(&p.value, &mut sym_tmp, &mut lab_tmp, &literal_equities));
            }
        }
        for (name, value) in &cfg.param_overrides {
            let (unit, pname) = name.split_once("::").unwrap_or((prog.strategy.as_str(), name.as_str()));
            let Some(p) = prog.param(unit, pname) else {
                let known: Vec<String> = prog
                    .params
                    .iter()
                    .flat_map(|(u, ps)| ps.keys().map(move |n| if *u == prog.strategy { n.clone() } else { format!("{}::{}", u, n) }))
                    .collect();
                return Err(RunError::Request(format!(
                    "no parameter `{}` in `{}`; the parameters are {}",
                    name,
                    unit,
                    if known.is_empty() { "none".to_string() } else { known.join(", ") }
                )));
            };
            if !crate::check::types::compat(&p.ty, &value.ty()) {
                return Err(RunError::Request(format!("parameter `{}` of `{}` is {}, and `{}` is {}", pname, unit, p.ty, value, value.ty())));
            }
            if let Some((lo, hi)) = &p.range {
                let within = match (lit_magnitude(value), lit_magnitude(lo), lit_magnitude(hi)) {
                    (Some(v), Some(l), Some(h)) => l <= v && v <= h,
                    _ => true,
                };
                if !within {
                    return Err(RunError::Request(format!("parameter `{}` of `{}` = {} is outside its range {}..{}", pname, unit, value, lo, hi)));
                }
            }
            // WF-4 was judged on the default: `lag` by a zero duration is
            // causal, not strict (section 5), so an override may not change
            // whether a lag duration is zero.
            if let (Lit::Duration(d), Lit::Duration(v)) = (&p.value, value) {
                if d.is_zero() != v.is_zero() && lag_uses_param(prog, unit, pname) {
                    return Err(RunError::Request(format!(
                        "parameter `{}` of `{}` is a lag duration and the checker judged WF-4 with its default {}; an override may not change whether it is zero (got {})",
                        pname, unit, d, v
                    )));
                }
            }
            // The strategy's parameters are in scope of every unit it links
            // (a library instance reads them by its own unit): the override
            // applies wherever the parameter is.
            let v = lit_value(value, &mut sym_tmp, &mut lab_tmp, &literal_equities);
            let qualified = name.contains("::");
            for (u, ps) in &prog.params {
                if (u == unit || !qualified) && ps.contains_key(pname) {
                    params.insert((u.clone(), pname.to_string()), v.clone());
                }
            }
        }
        // Each rule's own table of its unit's parameters, now that the
        // overrides are applied: `param_value` reads it by name.
        let compiled: Vec<Arc<CompiledRule>> = compiled
            .into_iter()
            .map(|mut cr| {
                let unit = &prog.rules[cr.idx].unit;
                cr.params = params.iter().filter(|((u, _), _)| u == unit).map(|((_, name), v)| (name.clone(), v.clone())).collect();
                Arc::new(cr)
            })
            .collect();
        // W7 on the values the run uses: the checker judged a calendar
        // window's `min K` against its duration on the parameters' defaults,
        // and an override may make the window unable to hold K bars, which
        // leaves its rule deriving nothing, silently.
        if !cfg.param_overrides.is_empty() {
            let effective = |unit: &str, name: &str| -> Option<Lit> {
                cfg.param_overrides
                    .iter()
                    .rev()
                    .find(|(n, _)| match n.split_once("::") {
                        Some((u, pn)) => u == unit && pn == name,
                        None => n == name,
                    })
                    .map(|(_, v)| v.clone())
                    .or_else(|| prog.param(unit, name).map(|p| p.value.clone()))
            };
            let value = |e: &Expr, unit: &str, overridden: bool| -> Option<Lit> {
                match e {
                    Expr::Lit(l, _) => Some(l.clone()),
                    Expr::Param(p, _) if overridden => effective(unit, p),
                    Expr::Param(p, _) => prog.param(unit, p).map(|p| p.value.clone()),
                    _ => None,
                }
            };
            fn windows<'a>(lits: &'a [Literal], out: &mut Vec<(&'a Expr, &'a Expr)>) {
                for l in lits {
                    match l {
                        Literal::Window {
                            kind: WindowKind::Window | WindowKind::Prior,
                            dur,
                            min,
                            ..
                        } => out.push((dur, min)),
                        Literal::Agg { conj, .. } => windows(conj, out),
                        Literal::Case { branches, .. } => branches.iter().for_each(|b| windows(&b.guard, out)),
                        _ => {}
                    }
                }
            }
            for (ri, rule) in prog.rules.iter().enumerate() {
                let mut ws = Vec::new();
                windows(&rule.body, &mut ws);
                for (dur, min) in ws {
                    let (Some(Lit::Duration(d)), Some(Lit::Int(k))) = (value(dur, &rule.unit, true), value(min, &rule.unit, true)) else {
                        continue;
                    };
                    let defaults = (value(dur, &rule.unit, false), value(min, &rule.unit, false));
                    if defaults == (Some(Lit::Duration(d)), Some(Lit::Int(k))) {
                        continue;
                    }
                    let cal = &prog.infos[ri].cal;
                    let bars = crate::check::rule::window_capacity(cal, prog.base, &d);
                    if k > bars {
                        run_warnings.push(RunWarning {
                            bias: "window sanity".into(),
                            message: format!(
                                "with the parameter overrides, rule {} reads a window of {} with `min {}`, and such a window holds at most {} bars on calendar `{}`: the aggregate never has enough rows, so the rule derives nothing (W7)",
                                prog.rule_label(ri),
                                d,
                                k,
                                bars,
                                prog.cal_name(cal)
                            ),
                        });
                    }
                }
            }
        }
        // The price relation the execution block names: a primitive or a
        // derived Price relation the executor fills and marks at (4.3).
        let price_rel = match &cfg.price_relation {
            Some(name) => {
                let id = *rel_ids.get(name).ok_or_else(|| RunError::Config(format!("price relation `{}` is not in the program", name)))?;
                let sig = prog.relations.get(name).unwrap();
                if price_column(sig).is_none() || !sig.args.iter().any(|a| a.ty.is_entity()) {
                    return Err(RunError::Config(format!("price relation `{}` must have an entity argument and a Price<...> output", name)));
                }
                Some(id)
            }
            None => rel_ids.get("close").copied(),
        };
        let price_col = price_rel.and_then(|id| price_column(prog.relations.get(&rels[id].name).unwrap())).unwrap_or(0);
        // The base volume for the participation cap and impact.
        let volume_rel = match &cfg.volume_relation {
            Some(name) => {
                let id = *rel_ids.get(name).ok_or_else(|| RunError::Config(format!("volume relation `{}` is not in the program", name)))?;
                let sig = prog.relations.get(name).unwrap();
                if shares_column(sig).is_none() || !sig.args.iter().any(|a| a.ty.is_entity()) {
                    return Err(RunError::Config(format!("volume relation `{}` must have an entity argument and a quantity output", name)));
                }
                Some(id)
            }
            None => rel_ids.get("volume").copied(),
        };
        let volume_col = volume_rel.and_then(|id| shares_column(prog.relations.get(&rels[id].name).unwrap())).unwrap_or(0);
        // The base bar primitives market-on-open, limit and stop orders execute against.
        let companion = |which: &str| -> Option<(usize, usize)> {
            let sig = prog.relations.get(which)?;
            if !matches!(sig.kind, Kind::Primitive { .. }) {
                return None;
            }
            Some((*rel_ids.get(which)?, price_column(sig)?))
        };
        let (open_rel, high_rel, low_rel) = (companion("open"), companion("high"), companion("low"));
        // An order that executes away from the close needs the price
        // relation's companions (section 6, order types): without them every
        // such order waits for a print that never comes and is dropped, which
        // the Oct 9 study found silent. Refused before the run instead.
        for (ri, rule) in prog.rules.iter().enumerate().filter(|(_, r)| r.head.name == "decide") {
            let Some(Term::Ctor(_, subs, _)) = rule.head.terms.get(1) else { continue };
            let Some(order) = subs.get(2) else { continue };
            let (kind, needs): (&str, Vec<(&str, bool)>) = match order {
                Term::Param(p, _) if p == "moo" || p == "moo_moc" => (p.as_str(), vec![("open", open_rel.is_some())]),
                Term::Ctor(c, _, _) if c == "limit" || c == "stop" => (c.as_str(), vec![("open", open_rel.is_some()), ("high", high_rel.is_some()), ("low", low_rel.is_some())]),
                _ => continue,
            };
            let missing: Vec<&str> = needs.iter().filter(|(_, have)| !have).map(|(n, _)| *n).collect();
            if missing.is_empty() {
                continue;
            }
            let price_name = price_rel.map(|id| rels[id].name.clone()).unwrap_or_else(|| "(none)".to_string());
            let expected: Vec<String> = missing
                .iter()
                .map(|m| {
                    if price_name.contains("close") {
                        format!("`{}`", price_name.replace("close", m))
                    } else {
                        format!("a `{}` relation named like the price relation", m)
                    }
                })
                .collect();
            let _ = price_name;
            return Err(RunError::Config(format!(
                "rule {} places a `{}` order, but the data has no {} bars ({}): every such order would wait for a print that never comes and be dropped; add `need bars` for a class with {}, or use `market` or `moc`",
                crate::check::rule_label(&prog.rules, ri),
                kind,
                missing.join(", "),
                expected.join(", "),
                missing.join(", ")
            )));
        }
        // The catalog's actions, by name (data-bundle doc, section 3).
        let primitive = |name: &str| -> Option<usize> {
            let id = *rel_ids.get(name)?;
            matches!(prog.relations.get(name)?.kind, Kind::Primitive { .. }).then_some(id)
        };
        let split_rel = primitive("split");
        let dividend_rel = primitive("dividend");
        let delisted_rel = primitive("delisted");
        let special_dividend_rel = primitive("special_dividend");
        let quote_cols = crate::sim::option::QuoteCols::of(prog, &rel_ids);
        let has_options = contracts.values().any(|c| c.option.is_some());
        // What the memo must keep: the relations read through `asof`, and the
        // longest calendar lookback (windows and lags) of any rule.
        let mut asof_read: FxHashSet<usize> = FxHashSet::default();
        let mut horizon: Option<i64> = Some(0);
        let mut rows_lookback: Vec<(Cal, usize)> = Vec::new();
        // A bucket, a session and a `prev` step as far back as their
        // calendar's longest one over the schedule (ERRATA E-183); a year
        // stands in for a calendar the schedule does not hold.
        let cals = reach::Calendars {
            schedule: &schedule,
            sessions: &sessions,
        };
        let span = |known: Option<i64>| known.unwrap_or(366 * time::DAY);
        for (ri, rule) in prog.rules.iter().enumerate() {
            let rule_res = prog.relations.get(&rule.head.name).map(|s| s.cal.clone()).unwrap_or(prog.decision_cal.clone());
            let count = |e: &Expr| -> Option<usize> {
                match e {
                    Expr::Lit(Lit::Int(n), _) => Some(*n as usize),
                    Expr::Param(p, _) => match params.get(&(rule.unit.clone(), p.clone())) {
                        Some(Value::Count(n)) => Some(*n as usize),
                        _ => None,
                    },
                    _ => None,
                }
            };
            let dur_secs = |e: &Expr| -> Option<i64> {
                let d = match e {
                    Expr::Lit(Lit::Duration(d), _) => *d,
                    Expr::Param(p, _) => match params.get(&(rule.unit.clone(), p.clone())) {
                        Some(Value::Dur(d)) => **d,
                        _ => return None,
                    },
                    _ => return None,
                };
                Some((d.months * 31 + d.days) * time::DAY + d.nanos)
            };
            let mut stack: Vec<&Literal> = rule.body.iter().collect();
            while let Some(lit) = stack.pop() {
                match lit {
                    Literal::AsOf { atom, within_bucket, .. } => {
                        if let Some(&id) = rel_ids.get(&atom.name) {
                            asof_read.insert(id);
                        }
                        // Within a bucket the read finds a key back to the
                        // bar after the calendar's label before.
                        if let Some(c) = within_bucket {
                            let back = if c.per_entity() { cals.longest_step(c) } else { cals.longest_bucket(c) };
                            horizon = horizon.map(|h| h.max(span(back)));
                        }
                    }
                    Literal::Builtin(Builtin::Prev { t, .. }, _) => {
                        // The label before, on the argument's calendar: a
                        // month back on a monthly one, which the week of
                        // slack below does not cover.
                        let c = match t {
                            Term::Var(v, _) => prog.var_cals.get(ri).and_then(|m| m.get(v)).cloned(),
                            _ => None,
                        }
                        .unwrap_or_else(|| prog.infos.get(ri).map(|i| i.cal.clone()).unwrap_or(rule_res.clone()));
                        if let Some(step) = cals.longest_step(&c) {
                            horizon = horizon.map(|h| h.max(step));
                        }
                    }
                    Literal::Agg { conj, .. } => stack.extend(conj.iter()),
                    Literal::Case { branches, .. } => stack.extend(branches.iter().flat_map(|b| b.guard.iter())),
                    Literal::Window {
                        kind: WindowKind::Rows | WindowKind::PriorRows,
                        dur,
                        ..
                    } => match count(dur) {
                        Some(n) => match rows_lookback.iter_mut().find(|(r, _)| *r == rule_res) {
                            Some(slot) => slot.1 = slot.1.max(n),
                            None => rows_lookback.push((rule_res.clone(), n)),
                        },
                        None => horizon = None,
                    },
                    Literal::Window { kind: WindowKind::Bucket(c), .. } => {
                        // The longest bucket of its calendar, not a year.
                        horizon = horizon.map(|h| h.max(span(cals.longest_bucket(c))));
                    }
                    Literal::Window { kind: WindowKind::Session, .. } => {
                        horizon = horizon.map(|h| h.max(span(cals.longest_session())));
                    }
                    Literal::Window {
                        kind: WindowKind::Window | WindowKind::Prior,
                        dur,
                        ..
                    }
                    | Literal::Builtin(Builtin::Lag { n: dur, .. }, _) => {
                        horizon = match (horizon, dur_secs(dur)) {
                            (Some(h), Some(d)) => Some(h.max(d)),
                            _ => None,
                        };
                    }
                    _ => {}
                }
            }
        }
        // The decision clock of a session offset (3.5): per instrument and
        // session, the base bar labelled open + offset, or the first bar it
        // traded after it within the session.
        if let (Some(offset), Some(&cid)) = (prog.clock.offset, rel_ids.get("clock")) {
            let print_rel = rel_ids.get("close").copied();
            let mut facts: Vec<(Sym, i64)> = Vec::new();
            for (sym, v) in &sessions {
                for &(open, label) in v.iter() {
                    let target = time::add_duration(open, offset);
                    if target > label {
                        continue;
                    }
                    let bar = match print_rel {
                        Some(_) => prints.get(sym).and_then(|ts| ts.range(target..=label).next().copied()),
                        None => base_bars.range(target..=label).next().copied(),
                    };
                    if let Some(b) = bar {
                        facts.push((*sym, b));
                    }
                }
            }
            for (sym, b) in facts {
                stores[cid].insert(b, smallvec::smallvec![Value::Equity(sym), Value::Time(b)]);
            }
        }
        // The longest single lookback: a chain of them (a relation read at
        // a lagged or a window's bar, which reads its own lookback back
        // from there) is followed at every trim and eviction on the
        // calendars' own labels (`chain_floor`, ERRATA E-180, E-183).
        // A week of slack covers `prev` across weekends and holidays at any resolution.
        let memo_horizon = horizon.map(|h| h + LINK_GAP);
        let n_rels = rels.len();
        let literal_counts: Vec<Vec<(u64, u64, u64)>> = prog.rules.iter().map(|r| vec![(0, 0, 0); r.body.len()]).collect();
        let memo_min = cfg.memo_min;
        let mut k = Kernel {
            prog,
            source: prog,
            plan_order: vec![None; prog.rules.len()],
            written_order: false,
            data_ids: Default::default(),
            identity: Default::default(),
            skip_rule: vec![false; prog.rules.len()],
            shared_windows: Default::default(),
            plan_label: "written".into(),
            literal_counts,
            symbols,
            stores: Shared::new(stores),
            rels,
            clock_rel: rel_ids.get("clock").copied().filter(|_| prog.clock.offset.is_some()),
            rel_ids,
            compiled,
            memo: Default::default(),
            overlay: Default::default(),
            worker: None,
            workers: Vec::new(),
            parallel_ok: (0..prog.rules.len()).map(|ri| !crate::plan::planner::cross_sectional(prog, ri)).collect(),
            rule_has_window: prog.rules.iter().map(|r| r.body.iter().any(|l| matches!(l, crate::ir::Literal::Agg { .. }))).collect(),
            warm_rels: Vec::new(),
            warm_next: None,
            read_rels: Vec::new(),
            recursive_rels: Vec::new(),
            cyclic: Vec::new(),
            chain_depth: 0,
            chain_base: 0,
            fresh_scratch: Vec::new(),
            prefetch: None,
            prefetch_bucket: None,
            prefetch_row: 0,
            asof_memo: Default::default(),
            in_progress: Default::default(),
            memo_errors: Default::default(),
            memo_stuck: Default::default(),
            domains,
            schedule,
            session_domains: sessions.iter().map(|(s, v)| (*s, v.iter().map(|(_, l)| *l).collect())).collect(),
            sessions,
            cfg,
            pushed: Default::default(),
            level_stores,
            bar_levels: [None; 5],
            level_objects: Vec::new(),
            session_levels: false,
            covered: Vec::new(),
            covered_stored: Vec::new(),
            rows_objects: Vec::new(),
            level_gone: FxHashSet::default(),
            session_extra: 0,
            left: Vec::new(),
            off_level: Default::default(),
            now: i64::MIN,
            received_r: i64::MIN,
            received: Vec::new(),
            pushed_read_r: i64::MIN,
            price_rel,
            price_col,
            volume_rel,
            volume_col,
            open_rel,
            high_rel,
            low_rel,
            labels,
            securities,
            as_of,
            split_rel,
            dividend_rel,
            delisted_rel,
            special_dividend_rel,
            quote_cols,
            has_options,
            literal_equities,
            contracts,
            chains,
            rolls,
            point_values,
            greeks_rows,
            chain_needs,
            last_price: Default::default(),
            params,
            remap_syms: remap,
            windows: Default::default(),
            rows_floor: Default::default(),
            rows_anchor: Default::default(),
            time_ordered_memo: Default::default(),
            rows_plans: Default::default(),
            agg_plans: Default::default(),
            rows_state: Default::default(),
            rows_behind: Default::default(),
            ent_rows: Vec::new(),
            rows_replay: Vec::new(),
            row_steps: vec![0; prog.rules.len()],
            domain_vecs: Default::default(),
            recording: false,
            summary_rows: Vec::new(),
            memo_horizon,
            asof_read,
            memo_pinned: FxHashSet::default(),
            rows_lookback,
            asof_memo_next: memo_min.max(1),
            memo_min,
            stats: KernelStats::default(),
            coverage: vec![(0, 0, 0); n_rels],
            derive_secs: vec![0.0; n_rels],
            derive_stack: Vec::new(),
            stuck_bars: vec![0; n_rels],
            small_bars: vec![0; n_rels],
            col_plans: vec![None; n_rels],
            plan_bars: vec![0; n_rels],
            plan_declined_bars: vec![0; n_rels],
            row_views: vec![0; n_rels],
            closed_rels: vec![true; n_rels],
            horizon_floor: i64::MIN,
            evict_cutoff: i64::MIN,
            trim_cutoff: i64::MIN,
            redo: Vec::new(),
            late_from: i64::MAX,
            floors: Vec::new(),
            behind: Default::default(),
            rows_back: Vec::new(),
            rows_back_trim: Vec::new(),
            chain_back: (i64::MIN, i64::MIN),
            chain_from: Vec::new(),
            reach_seen: Vec::new(),
            entity_kept: vec![false; n_rels],
            warm_kept: Vec::new(),
            warmed_to: vec![i64::MIN; n_rels],
            checked_to: vec![i64::MAX; n_rels],
            known_from: vec![i64::MAX; n_rels],
            stored_kept: vec![false; n_rels],
            walked: Vec::new(),
            anchors: Default::default(),
            run_warnings,
        };
        let read = k.relations_read();
        k.read_rels = (0..n_rels).map(|r| read.contains(&r)).collect();
        k.recursive_rels = (0..n_rels)
            .filter(|&r| {
                !k.rels[r].stored
                    && k.rels[r].rules.iter().any(|&ri| {
                        prog.infos
                            .get(ri)
                            .is_some_and(|info| info.refs.iter().any(|a| a.name == k.rels[r].name && a.key_prov == crate::check::TimeProv::Strict))
                    })
            })
            .collect();
        k.cyclic = k.cyclic_relations();
        k.check_rows_windows()?;
        k.keep_what_entities_reach();
        if !k.cfg.trim_stores {
            let observed = prog.observes.iter().filter_map(|o| k.rel_ids.get(&o.rel).copied());
            let pinned: FxHashSet<usize> = k
                .asof_read
                .iter()
                .copied()
                .chain(k.recursive_rels.iter().copied())
                .chain(observed)
                .filter(|&r| !k.rels[r].stored)
                .collect();
            k.memo_pinned = pinned;
        }
        k.compile_col_plans();
        Ok(k)
    }

    /// Per relation, whether its rules read it again through some chain of
    /// atoms (ERRATA E-194): itself at an earlier bar (`recursive_rels`), or
    /// another derived relation whose rules lead back to it. The checker
    /// allows such a chain only when a step of it is strictly earlier
    /// (WF-4), so a relation on one is derived at a bar from what it was at
    /// earlier ones.
    fn cyclic_relations(&self) -> Vec<bool> {
        let n = self.rels.len();
        let reads: Vec<Vec<usize>> = (0..n)
            .map(|r| {
                let mut to: Vec<usize> = Vec::new();
                if !self.rels[r].stored {
                    for &ri in &self.rels[r].rules {
                        for a in self.prog.infos.get(ri).map(|i| i.refs.as_slice()).unwrap_or(&[]) {
                            match self.rel_ids.get(&a.name) {
                                Some(&q) if !self.rels[q].stored && !to.contains(&q) => to.push(q),
                                _ => {}
                            }
                        }
                    }
                }
                to
            })
            .collect();
        (0..n)
            .map(|r| {
                let mut seen = vec![false; n];
                let mut todo: Vec<usize> = reads[r].clone();
                while let Some(q) = todo.pop() {
                    if q == r {
                        return true;
                    }
                    if !std::mem::replace(&mut seen[q], true) {
                        todo.extend(reads[q].iter().copied());
                    }
                }
                false
            })
            .collect()
    }

    /// The relations kept per entity behind the horizon (ERRATA E-184):
    /// `entity_kept`, `warm_kept`, `stored_kept` and `walked`, from the
    /// program's reads (`reach::reads_behind`).
    fn keep_what_entities_reach(&mut self) {
        let (behind, walked) = self.reads_behind();
        let closed = crate::plan::planner::closed_loop(self.prog);
        let n = self.rels.len();
        let recursive: FxHashSet<usize> = self.recursive_rels.iter().copied().collect();
        self.entity_kept = (0..n)
            .map(|r| {
                let i = &self.rels[r];
                !i.stored && i.inputs.is_empty() && !i.entity_positions.is_empty() && (recursive.contains(&r) || (behind[r] && !closed.contains(&i.name)))
            })
            .collect();
        self.stored_kept = (0..n).map(|r| self.rels[r].stored && !self.rels[r].entity_positions.is_empty() && behind[r]).collect();
        self.walked = (0..n).filter(|&r| walked[r] && self.entity_kept[r]).collect();
        let mut warm = Vec::new();
        for stratum in &self.prog.strata {
            for name in stratum {
                if let Some(&r) = self.rel_ids.get(name) {
                    if self.entity_kept[r] && !closed.contains(name) && !self.rels[r].rules.is_empty() && !warm.contains(&r) {
                        warm.push(r);
                    }
                }
            }
        }
        self.warm_kept = warm;
    }

    /// Whether an entity with no tuple of `rel` kept at the bar `key`,
    /// behind the horizon, had none there: `rel` was derived at every label
    /// of its calendar from a label at or before `key` up to the eviction's
    /// cutoff (ERRATA E-184).
    #[inline]
    pub(crate) fn knows_absent(&self, rel: usize, key: i64) -> bool {
        self.known_from.get(rel).is_some_and(|&f| f <= key)
    }

    /// The relations kept per entity derived at every label of their
    /// calendar up to the decision bar `t` (ERRATA E-184), in stratum order
    /// and each in the order of its labels, while the stores hold what each
    /// reads: what the eviction keeps of an entity is then its latest tuples,
    /// so that an entity back after an absence finds them, and finds none
    /// where it had none. The first warm-up starts at the data's first label
    /// of the calendar, or, for a run with a `start`, at the window's first
    /// decision bar, from which every read is within what the window's reach
    /// kept (E-183); a run resumed from a checkpoint of trimmed stores
    /// starts after the checkpoint's bar (`Fold::restore`). A halt met here
    /// is memoised and raised where a decision demands it.
    pub fn keep_entities(&mut self, t: i64) {
        if !self.cfg.trim_stores || self.warm_kept.is_empty() {
            return;
        }
        let started = std::time::Instant::now();
        // A run with a `start` derives nothing before its window's first
        // decision bar (the window's reach is read from that bar, E-183),
        // whether or not it keeps the whole stream: what it knows of the
        // entities is from there on.
        let first_bar = match self.cfg.start {
            Some(s) => self.schedule.get(&self.prog.decision_cal).and_then(|d| d.range(s..).next().copied()).unwrap_or(s),
            None => i64::MIN,
        };
        for rel in self.warm_kept.clone() {
            let (cal, key_pos, arity) = {
                let info = &self.rels[rel];
                (info.cal.clone(), info.key_pos, self.prog.relations.get(&info.name).map(|s| s.args.len()).unwrap_or(0))
            };
            if arity == 0 {
                continue;
            }
            // A resumed run's from the checkpoint's bar on (`Fold::restore`).
            let lo = match self.warmed_to[rel] {
                i64::MIN => first_bar,
                after => after.saturating_add(1).max(first_bar),
            };
            if lo > t {
                continue;
            }
            let labels: Vec<i64> = match self.domains.get(&cal) {
                Some(d) => d.range(lo..=t).copied().collect(),
                None => continue,
            };
            let (Some(&first), Some(&last)) = (labels.first(), labels.last()) else { continue };
            if self.checked_to[rel] == i64::MAX {
                self.checked_to[rel] = first;
            }
            let mut pattern = vec![None; arity];
            for l in labels {
                pattern[key_pos] = Some(Value::Time(l));
                let _ = self.call(rel, &pattern);
            }
            self.warmed_to[rel] = last;
        }
        self.stats.warm_secs += started.elapsed().as_secs_f64();
    }

    /// Before the eviction drops the memo's buckets before `cutoff` (ERRATA
    /// E-184): each relation kept per entity is checked to have been derived
    /// at every label of its calendar there, and not left an instance stuck,
    /// which moves where its absence is known from (`known_from`); and the
    /// latest key of each entity's tuples of a relation walked as of a bar
    /// becomes its anchor.
    fn keep_before_eviction(&mut self, cutoff: i64) {
        let kept: Vec<usize> = (0..self.entity_kept.len()).filter(|&r| self.entity_kept[r]).collect();
        for rel in kept {
            let from = self.checked_to[rel];
            if from == i64::MAX || cutoff <= from {
                continue;
            }
            let mut known = self.known_from[rel];
            if let Some(d) = self.domains.get(&self.rels[rel].cal) {
                let mut key: MemoKey = (rel, vec![Value::Time(from)]);
                for &l in d.range(from..cutoff) {
                    key.1[0] = Value::Time(l);
                    let held = self.memo.by_time.get(&l).is_some_and(|b| b.contains_key(&key)) && !self.memo_stuck.contains_key(&key);
                    if !held {
                        known = i64::MAX;
                    } else if known == i64::MAX {
                        known = l;
                    }
                }
            }
            self.known_from[rel] = known;
            self.checked_to[rel] = cutoff;
        }
        if self.walked.is_empty() {
            return;
        }
        let mut found: Vec<((usize, Value), i64)> = Vec::new();
        for (&t, bucket) in self.memo.by_time.range(..cutoff) {
            for &w in &self.walked {
                let e = self.rels[w].entity_positions[0];
                if let Some(d) = bucket.get(&(w, vec![Value::Time(t)])) {
                    found.extend(d.iter().map(|(tu, _)| ((w, tu[e].clone()), t)));
                }
            }
        }
        if !found.is_empty() {
            let anchors = Arc::make_mut(&mut self.anchors);
            for (k, t) in found {
                let slot = anchors.entry(k).or_insert(t);
                *slot = (*slot).max(t);
            }
        }
    }

    /// What a run whose memo was cleared (a resumed run) knows of the
    /// entities behind its horizon: nothing (ERRATA E-184).
    pub(crate) fn forget_kept(&mut self) {
        self.known_from.iter_mut().for_each(|f| *f = i64::MAX);
        self.checked_to.iter_mut().for_each(|f| *f = i64::MAX);
        self.warmed_to.iter_mut().for_each(|f| *f = i64::MIN);
        self.anchors = Default::default();
    }

    /// The rows of the stored relation `rel` at `key` for the entity
    /// `entity`, when the read is behind the trim of a relation read at keys
    /// no chain of reads keeps (ERRATA E-184): those kept at the entity's
    /// anchors where `key` is one, else none when every identity of the
    /// entity has its latest dropped row no later than `key` (the rows at
    /// `key` were among them), and otherwise a read behind the horizon
    /// answered with nothing (`missed_behind`). `None` for any other read.
    pub(crate) fn stored_behind(&mut self, rel: usize, key: i64, entity: Option<&Value>) -> Option<Result<Vec<Tuple>, RunError>> {
        if !self.behind_trim(rel, key) {
            return None;
        }
        let v = entity?;
        self.stats.horizon_reads += 1;
        let (kp, e) = (self.rels[rel].key_pos, self.rels[rel].entity_positions[0]);
        let at_anchor = self.walked.iter().any(|&w| self.anchors.get(&(w, v.clone())) == Some(&key));
        let found: Option<Vec<Tuple>> = {
            let (anchored, latest) = self.store(rel).kept_of(e, v);
            if at_anchor {
                Some(anchored.map(|rows| rows.iter().filter(|(k, _)| *k == key).map(|(_, tu)| tu.clone()).collect()).unwrap_or_default())
            } else if latest.iter().all(|tu| tu[kp].as_time().is_some_and(|t| t <= key)) {
                Some(latest.into_iter().filter(|tu| tu[kp] == Value::Time(key)).cloned().collect())
            } else {
                None
            }
        };
        match found {
            Some(rows) => Some(Ok(rows)),
            None => {
                let name = self.rels[rel].name.clone();
                Some(self.missed_behind(&name, key).map(|_| Vec::new()))
            }
        }
    }

    /// What an as-of read of the stored relation `rel` at `t` with no floor
    /// finds behind the stores' trim, no key held at or before `t` having a
    /// row `pat` admits (ERRATA E-184): the entity's rows kept at `t` that
    /// `pat` admits, `t` being one of its anchors (the key its previous row
    /// is read at, `Store::anchored`); else the latest row kept of each
    /// identity `pat` admits (`Store::kept`), those at the latest of their
    /// keys, when every one of them is keyed at or before `t` (there is then
    /// no row of them between it and `t`) and one there matches `pat`
    /// whole, or none when no identity has a row kept (of a relation whose
    /// trim keeps them); and otherwise a read behind the horizon answered
    /// with nothing (`missed_behind`). `None` when `t` is not behind the
    /// trim. Taken whatever its key, the latest row kept answered a read at
    /// a name's previous row with a later row, the name having traded since.
    pub(crate) fn asof_behind(&mut self, rel: usize, t: i64, pat: &[Option<Value>]) -> Option<Result<Vec<Tuple>, RunError>> {
        if !self.asof_behind_trim(t) {
            return None;
        }
        self.stats.horizon_reads += 1;
        let info = self.rels[rel].clone();
        let keeps_latest = self.asof_read.contains(&rel) || self.stored_kept.get(rel).copied().unwrap_or(false);
        let kp = info.key_pos;
        let matches = |tu: &[Value]| pat.iter().zip(tu.iter()).all(|(p, v)| p.as_ref().is_none_or(|p| p == v));
        let admitted = |tu: &[Value]| info.identity.iter().all(|&i| pat[i].as_ref().is_none_or(|p| *p == tu[i]));
        let found: Option<Vec<Tuple>> = {
            let st = self.store(rel);
            let (anchored, latest): (Option<&AnchorRows>, Vec<&Tuple>) = match info.entity_positions.first().and_then(|&e| pat[e].as_ref().map(|v| (e, v))) {
                Some((e, v)) => st.kept_of(e, v),
                None => (None, st.kept.iter().collect()),
            };
            let at_anchor: Vec<Tuple> = anchored
                .map(|rows| rows.iter().filter(|(k, tu)| *k == t && matches(tu)).map(|(_, tu)| tu.clone()).collect())
                .unwrap_or_default();
            let latest: Vec<&Tuple> = latest.into_iter().filter(|tu| admitted(tu)).collect();
            let keys: Option<Vec<i64>> = latest.iter().map(|tu| tu[kp].as_time()).collect();
            if !at_anchor.is_empty() {
                Some(at_anchor)
            } else {
                match keys.as_deref().map(|k| k.iter().copied().max()) {
                    Some(None) if keeps_latest => Some(Vec::new()),
                    Some(Some(last)) if last <= t => {
                        let rows: Vec<Tuple> = latest.iter().filter(|tu| tu[kp] == Value::Time(last) && matches(tu)).map(|tu| (*tu).clone()).collect();
                        (!rows.is_empty()).then_some(rows)
                    }
                    _ => None,
                }
            }
        };
        match found {
            Some(rows) => Some(Ok(rows)),
            None => Some(self.missed_behind(&info.name, t).map(|_| Vec::new())),
        }
    }

    /// Whether an as-of read with no floor at `t` is behind the stores'
    /// trim: the rows before it were dropped (`asof_behind`).
    #[inline]
    pub(crate) fn asof_behind_trim(&self, t: i64) -> bool {
        self.cfg.trim_stores && self.trim_cutoff != i64::MIN && t < self.trim_cutoff
    }

    /// Whether a read of the stored relation `rel` at `key` is behind the
    /// trim of a relation `stored_behind` answers (ERRATA E-184).
    #[inline]
    pub(crate) fn behind_trim(&self, rel: usize, key: i64) -> bool {
        self.cfg.trim_stores && self.trim_cutoff != i64::MIN && key < self.trim_cutoff && self.stored_kept.get(rel).copied().unwrap_or(false)
    }

    /// The bar `n` rows of the calendar `res` back from `t`, as the rows of a
    /// `rows` window are counted: the `n`-th label before the latest at or
    /// before `t`. On a calendar each instrument has of its own (the
    /// sessions) the rows are an instrument's own sessions, so it is the
    /// earliest over the instruments trading since the union's `n`-th label
    /// of each one's own `n`-th, or its first (ERRATA E-184: counted in the
    /// union's labels, the rows of `k` instruments whose sessions end at `k`
    /// instants a day were a `k`-th of what each window reads). `None` when
    /// the calendar has no `n` labels yet.
    pub(crate) fn rows_back_from(&self, res: &Cal, t: i64, n: usize) -> Option<i64> {
        let union = *self.domains.get(res)?.range(..=t).rev().nth(n)?;
        if !res.per_entity() {
            return Some(union);
        }
        let mut back = union;
        for labels in self.session_domains.values() {
            if labels.range(union..=t).next().is_none() {
                continue;
            }
            if let Some(&b) = labels.range(..=t).rev().nth(n).or_else(|| labels.first()) {
                back = back.min(b);
            }
        }
        Some(back)
    }

    /// The first bar after `t` from which `rows_back_from` may walk other
    /// bars than from `t`, the calendar's labels staying what they are: the
    /// next label of the calendar, and on a calendar each instrument has of
    /// its own the next label of any of them. Between `t` and that bar the
    /// labels at or before the bar walked from are the same labels, the
    /// calendar's and every instrument's, so the walk is the same walk.
    pub(crate) fn rows_back_until(&self, res: &Cal, t: i64) -> i64 {
        let after = |labels: &BTreeSet<i64>| labels.range((std::ops::Bound::Excluded(t), std::ops::Bound::Unbounded)).next().copied().unwrap_or(i64::MAX);
        let mut until = self.domains.get(res).map_or(i64::MAX, after);
        if res.per_entity() {
            for labels in self.session_domains.values() {
                until = until.min(after(labels));
            }
        }
        until
    }

    /// What every relation derived so far (section 7, diagnostics): the
    /// counts behind the coverage report, in relation id order.
    pub fn coverage(&self) -> Vec<RelationCoverage> {
        self.rels
            .iter()
            .take(self.prog.relations.len())
            .enumerate()
            .zip(&self.coverage)
            .map(|((rel, info), &(calls, nonempty, tuples))| {
                // A stored relation's tuples are what the data (or the
                // executor) holds, whichever way the rules read them.
                let tuples = if info.stored { self.stores[rel].inserted() } else { tuples };
                RelationCoverage {
                    name: info.name.clone(),
                    derived: !info.stored,
                    calls,
                    nonempty,
                    tuples,
                    on_levels: info.stored && self.left.get(rel).copied().unwrap_or(false),
                }
            })
            .collect()
    }

    /// The evaluator's counters, with the cache's current size.
    pub fn stats(&self) -> KernelStats {
        KernelStats {
            window_groups: self.windows.len(),
            window_rows_cached: self.windows.values().map(|m| m.len()).sum(),
            memo_entries: self.memo.len(),
            rows_state_groups: self.rows_state_groups() + self.workers.iter().map(|w| w.rows_state_groups()).sum::<usize>(),
            kept_entity_rows: self.memo.kept_rows(),
            kept_anchor_rows: self.stores.iter().map(|s| s.anchored.values().map(Vec::len).sum::<usize>()).sum(),
            ..self.stats.clone()
        }
    }

    /// The rows window groups this kernel holds a state for.
    fn rows_state_groups(&self) -> usize {
        self.rows_state.len() + self.ent_rows.iter().map(|e| e.live()).sum::<usize>()
    }

    /// Every rows window group's state forgotten, the dense tables kept
    /// (the plans name them).
    pub(crate) fn clear_rows_states(&mut self) {
        self.rows_state.clear();
        self.ent_rows.iter_mut().for_each(eval::EntRows::clear);
        self.rows_behind.clear();
    }

    /// Insert one primitive fact (already in the kernel's symbol order) and
    /// return its temporal key.
    /// A tuple of the stream, received at instant `r`; a revision (a later
    /// receipt of the same fact) replaces the row it revises (K-4.2,
    /// `Store::insert_received`).
    pub fn insert_fact(&mut self, rel: usize, tuple: Tuple, r: i64) -> Result<i64, RunError> {
        let info = &self.rels[rel];
        let key = tuple[info.key_pos].as_time().ok_or_else(|| RunError::Internal(format!("non-timestamp key in `{}`", info.name)))?;
        self.stores[rel].insert_received(key, tuple, &info.identity, r);
        Ok(key)
    }

    /// Whether a read of `rel` at `key` lies before what the run's window
    /// kept of it (ERRATA E-183).
    #[inline]
    pub(crate) fn before_reach(&self, rel: usize, key: i64) -> bool {
        self.floors.get(rel).is_some_and(|&floor| key < floor)
    }

    /// Notes a read behind the window's reach for the fold to halt on, and
    /// names it: the relation, the bar, and the bar its tuples are kept
    /// from. Such a read would answer as if the tuples before did not
    /// exist: the run halts, whoever made it, in the words the query layer
    /// reads (`abt_wire::BEHIND_WINDOW`), and the run that keeps its
    /// history (`--history all`), which leaves no tuple out, answers.
    pub(crate) fn note_behind(&self, rel: usize, key: i64) -> RunError {
        if let Ok(mut first) = self.behind.lock() {
            first.get_or_insert((rel, key));
        }
        self.behind_error(rel, key)
    }

    /// A read of `rel` over the keys from `lo` on (a bucket's bars, an as-of
    /// read's walk): noted when the window kept nothing that early. A range
    /// meets only the keys that were kept, so such a read would answer
    /// short without a word; the fold halts on the note at the bar's end.
    #[inline]
    pub(crate) fn reads_from(&self, rel: usize, lo: i64) {
        if self.before_reach(rel, lo) {
            let _ = self.note_behind(rel, lo);
        }
    }

    fn behind_error(&self, rel: usize, key: i64) -> RunError {
        let floor = self.floors.get(rel).copied().unwrap_or(i64::MIN);
        RunError::BehindWindow(format!(
            "`{}` was read at {}, {}: of the tuples before its window opens the run kept those from {} on ({}reaches no earlier bar of the relation), and the read would have answered as if the ones before did not exist (ERRATA E-183){}",
            self.rels[rel].name,
            time::format_timestamp(key),
            abt_wire::BEHIND_WINDOW,
            time::format_timestamp(floor),
            self.cfg
                .start
                .map(|s| format!("the window opens at {} and ", time::format_timestamp(s)))
                .unwrap_or_else(|| "the window ".into()),
            MAKE_IT_WHOLE
        ))
    }

    /// The read behind the window's reach noted since the last call, as the
    /// error that halts the run; none is left noted.
    pub(crate) fn behind_reach(&self) -> Option<RunError> {
        let noted = self.behind.lock().ok().and_then(|mut first| first.take());
        noted.map(|(rel, key)| self.behind_error(rel, key))
    }

    /// Forgets a read behind the reach that a reader between two barriers
    /// made (a query of a bar before the window): the refusal was its
    /// answer, and the run goes on.
    pub(crate) fn forgive_behind(&self) {
        if let Ok(mut first) = self.behind.lock() {
            *first = None;
        }
    }

    /// The tuples the window's reach leaves out, per relation with one: the
    /// earliest key kept (what `--timing` and the tests read).
    pub fn window_floors_named(&self) -> Vec<(String, i64)> {
        self.floors
            .iter()
            .enumerate()
            .filter(|(rel, f)| **f != reach::WHOLE && *rel < self.prog.relations.len())
            .map(|(rel, f)| (self.rels[rel].name.clone(), *f))
            .collect()
    }

    /// A bucket of a calendar exists from now on.
    pub fn open_bucket(&mut self, cal: &Cal, label: i64) {
        if self.domains.entry(cal.clone()).or_default().insert(label) {
            // The running sums' walk reads the domain as a vector.
            self.domain_vecs.retain(|(c, _), _| c != cal);
        }
    }

    /// The label of the bucket of a calendar holding `t`: the first label at
    /// or after it in the schedule.
    pub fn label_on(&self, cal: &Cal, t: i64) -> Option<i64> {
        self.schedule.get(cal)?.range(t..).next().copied()
    }

    /// Whether `label` is a label of the decision calendar's schedule.
    pub(crate) fn decides_at(&self, label: i64) -> bool {
        self.schedule.get(&self.prog.decision_cal).is_some_and(|labels| labels.contains(&label))
    }

    /// Under a session-offset clock, the instruments whose clock strikes at
    /// the bar `t`: its decision bars are the clock's, an instrument's own
    /// (language-v2 3.5), and a bar at which none strikes decides nothing.
    /// `None` for a program without one, whose every bar of the decision
    /// calendar is a decision bar.
    pub(crate) fn clock_syms_at(&self, t: i64) -> Option<Vec<Sym>> {
        self.clock_rel.map(|cid| {
            let epos = self.rels[cid].entity_positions.first().copied().unwrap_or(0);
            self.store(cid)
                .by_time
                .get(&t)
                .map(|tus| tus.iter().filter_map(|tu| tu[epos].as_equity()).collect())
                .unwrap_or_default()
        })
    }

    /// A tuple keyed at `key` arrived after its bar closed: everything
    /// derived at or after `key` may have read its absence. Derived values
    /// are recomputed on demand; the windowed groups forget the bars from
    /// `key` on, and keep what they solved before it: the rows of those
    /// bars and, since E-181, which of them their anchor holds at (they
    /// were forgotten whole, so a bar before `key` whose anchor holds and
    /// whose conjunction does not stopped counting among a window's rows
    /// while its cached, empty solution stood). Decisions already emitted
    /// stand (`decided` is a log).
    ///
    /// A run that keeps its whole history forgets every derived value and
    /// derives again what it is asked, from stores that hold every row. A
    /// run whose stores are trimmed cannot (E-135): what it derived before
    /// `key` it may no longer be able to derive, and what the eviction kept
    /// for the entities behind the horizon is all it has of them. It keeps
    /// both, which read nothing at `key`; it drops what was derived at
    /// `key` or after, and derives that again at the next decision barrier,
    /// in the order of the bars, before the bar reads any of it
    /// (`rederive_late`); its rows window groups forget the bars from `key`
    /// on and are fed them again. That is the whole run's recomputation
    /// wherever the rows the bars from `key` on read are still held
    /// (`recomputable`); where they are not the run halts, saying so
    /// (E-181).
    pub fn invalidate_from(&mut self, key: i64) -> Result<(), RunError> {
        self.stats.late_tuples += 1;
        if !self.cfg.trim_stores {
            self.memo.clear();
            self.memo_cleared();
            self.asof_memo.clear();
            self.memo_errors.clear();
            self.memo_stuck.clear();
            for cache in self.windows.values_mut() {
                let keep = std::mem::take(cache);
                *cache = keep.into_iter().filter(|(t, _)| *t < key).collect();
            }
            self.rows_floor.clear();
            for anchored in self.rows_anchor.values_mut() {
                anchored.retain(|t| *t < key);
            }
            self.clear_rows_states();
            // The worker kernels hold the same caches for the rows they are cut
            // (parallel.rs): what the late tuple contradicts here it contradicts
            // there.
            for w in &mut self.workers {
                w.asof_memo.clear();
                w.memo_errors.clear();
                w.memo_stuck.clear();
                for cache in w.windows.values_mut() {
                    let keep = std::mem::take(cache);
                    *cache = keep.into_iter().filter(|(t, _)| *t < key).collect();
                }
                w.rows_floor.clear();
                for anchored in w.rows_anchor.values_mut() {
                    anchored.retain(|t| *t < key);
                }
                w.clear_rows_states();
            }
            return Ok(());
        }
        if let Err(why) = self.recomputable(key) {
            return Err(Self::late_behind(key, &why));
        }
        let dropped = self.memo.drop_from(key);
        self.redo.extend(dropped);
        self.late_from = self.late_from.min(key);
        self.forget_from(key);
        for w in &mut self.workers {
            w.forget_from(key);
        }
        Ok(())
    }

    /// The halt of a run that keeps only its window on a tuple at `key`
    /// received too long after its bar (E-181), in the words the query
    /// layer reads (`abt_wire::LATE_BEHIND_WINDOW`).
    pub(crate) fn late_behind(key: i64, why: &str) -> RunError {
        RunError::BehindWindow(format!("a tuple at {} was {}: {}{}", time::format_timestamp(key), abt_wire::LATE_BEHIND_WINDOW, why, MAKE_IT_WHOLE))
    }

    /// A read behind the horizon the run cannot answer as its whole history
    /// would (E-134, E-180): `what` at `key`, where its results were
    /// evicted and no tuple of that bar was kept, or where the rows it
    /// would be derived from were dropped. Counted
    /// (`KernelStats::horizon_misses`); a run asked to halt on it
    /// (`ExecConfig::halt_behind_window`: one made through the kernel
    /// service or by `abt run`, E-184) halts before the answer is used, in
    /// the words the query layer reads (`abt_wire::BEHIND_WINDOW`), so that
    /// what it wrote are the whole run's first rows. Off, the library's
    /// default, the read is counted and the run goes on.
    pub(crate) fn missed_behind(&mut self, what: &str, key: i64) -> Result<(), RunError> {
        self.stats.horizon_misses += 1;
        if !self.cfg.halt_behind_window {
            return Ok(());
        }
        Err(RunError::BehindWindow(format!(
            "`{}` was read at {}, {}: the rows and results before {} are no longer held{}",
            what,
            time::format_timestamp(key),
            abt_wire::BEHIND_WINDOW,
            time::format_timestamp(self.evict_cutoff.max(self.trim_cutoff)),
            MAKE_IT_WHOLE
        )))
    }

    /// Whether a derivation of `rel` at `key` would read stored rows the
    /// trim dropped (E-180): the chains of its reads, followed from `key` on
    /// the calendars' own labels (`reach_from`, ERRATA E-183), start before
    /// the trim's cutoff. The horizon holds what every relation asked for
    /// at the bar decided reaches and what its lookbacks reach from there
    /// (`chain_floor`), so a derivation at or after the bar those chains
    /// ask the relation at reads held rows, and this is a derivation they
    /// do not lead to: a relation first asked for at a key a rule took from
    /// a tuple (a walk back, an entity's previous row). A step back is
    /// never later from an earlier bar, so one bar found to read held rows
    /// answers for every later one, and one found to read dropped rows for
    /// every earlier one. A chain with no earliest bar (`reach::WHOLE`)
    /// reads dropped rows: once a row was dropped every chain from the bar
    /// decided has one, so only the data gives none here (a bucket asked
    /// for in its calendar's first bucket reads from the data's first bar).
    pub(crate) fn reads_dropped(&mut self, rel: usize, key: i64) -> bool {
        if !self.cfg.trim_stores || self.trim_cutoff == i64::MIN {
            return false;
        }
        if self.chain_from.get(rel).is_some_and(|from| key >= *from) {
            return false;
        }
        if self.reach_seen.len() <= rel {
            self.reach_seen.resize(rel + 1, (i64::MAX, i64::MIN, i64::MIN));
        }
        let (held_from, reached, dropped_to) = self.reach_seen[rel];
        if key <= dropped_to {
            return true;
        }
        if key >= held_from && reached >= self.trim_cutoff {
            return false;
        }
        let reached = self.reach_from(rel, key);
        if reached < self.trim_cutoff {
            self.reach_seen[rel].2 = key;
            true
        } else {
            self.reach_seen[rel] = (key, reached, dropped_to);
            false
        }
    }

    /// The caches beside the memo cut back to the bars before `key` (a late
    /// tuple there, with the stores trimmed): the as-of shortcuts walked
    /// from `key` or after, the halts and stuck instances memoised there,
    /// the window caches' bars with the bars their anchors hold at, each
    /// rows window group's bars, which its next call feeds again, and the
    /// floors of the walks that stopped after `key` (a floor at or before
    /// it stands: no bar before it holds a row, and the tuple is not
    /// before it).
    fn forget_from(&mut self, key: i64) {
        self.asof_memo.retain(|(_, _, k), _| *k < key);
        self.memo_errors.retain(|k, _| Memo::time_of(k) < key);
        self.memo_stuck.retain(|k, _| Memo::time_of(k) < key);
        for cache in self.windows.values_mut() {
            let keep = std::mem::take(cache);
            *cache = keep.into_iter().filter(|(t, _)| *t < key).collect();
        }
        self.rows_floor.retain(|_, floor| *floor <= key);
        for anchored in self.rows_anchor.values_mut() {
            anchored.retain(|t| *t < key);
        }
        self.rows_state.retain(|_, st| st.forget_from(key));
        self.rows_behind.clear();
        for group in &mut self.ent_rows {
            group.forget_from(key);
        }
    }

    /// Whether a run whose stores are trimmed can derive again what a tuple
    /// received late at `key` contradicts, or why not (E-181). It can when
    /// `key` is not behind the memo's eviction (what the eviction kept is
    /// then of bars before `key`, and stands) and, once rows were dropped,
    /// when the run still holds what a bar at `key` reads: the stored rows
    /// over the memo's horizon back from it and over its decision bucket,
    /// the derived results over the lookback, both back to the bar the
    /// chains of reads reach from `key` (`held_reach`, ERRATA E-183), and,
    /// for a calendar with a `rows` window, when no more than
    /// `LATE_ROWS_BARS` of its bars follow `key`.
    fn recomputable(&self, key: i64) -> Result<(), String> {
        let at = |t: i64| time::format_timestamp(t);
        if key < self.evict_cutoff {
            return Err(format!("what was derived before {} is no longer held", at(self.evict_cutoff)));
        }
        if self.trim_cutoff == i64::MIN {
            return Ok(());
        }
        let Some(h) = self.memo_horizon else { return Ok(()) };
        let chain = self.held_reach(key);
        if key.saturating_sub(h) < self.trim_cutoff || chain < self.trim_cutoff || self.decision_bucket(key).0 < self.trim_cutoff {
            return Err(format!("the rows before {} are no longer held", at(self.trim_cutoff)));
        }
        if key.saturating_sub(h - LINK_GAP) < self.evict_cutoff || chain < self.evict_cutoff {
            return Err(format!("what was derived before {} is no longer held", at(self.evict_cutoff)));
        }
        for (res, _) in &self.rows_lookback {
            let after = (std::ops::Bound::Excluded(key), std::ops::Bound::Unbounded);
            if self.domains.get(res).is_some_and(|d| d.range(after).nth(LATE_ROWS_BARS).is_some()) {
                return Err(format!("more than {} bars of a calendar the program reads a `rows` window over have closed since", LATE_ROWS_BARS));
            }
        }
        Ok(())
    }

    /// The results a late tuple dropped (`invalidate_from`, with the stores
    /// trimmed), derived again in the order of their bars, and the earliest
    /// bar such a tuple was received at; `None` when none was. At the next
    /// decision barrier before anything else, and before the run ends: each
    /// result is derived while the stores hold what its bar reads, a rows
    /// window group is fed its bars forward, and the eviction keeps of them
    /// what it kept before. A result is the function of the stored rows it
    /// was (now with the late tuple), so the run that keeps its history,
    /// deriving each again when it is next asked, derives the same. A halt
    /// met here is memoised and raised where a decision demands it.
    pub(crate) fn rederive_late(&mut self) -> Option<(i64, bool)> {
        if self.late_from == i64::MAX {
            return None;
        }
        let mut behind = false;
        let from = std::mem::replace(&mut self.late_from, i64::MAX);
        let started = std::time::Instant::now();
        let mut keys = std::mem::take(&mut self.redo);
        keys.sort_by(|a, b| Memo::time_of(a).cmp(&Memo::time_of(b)).then_with(|| a.cmp(b)));
        keys.dedup();
        for (rel, vals) in keys {
            let Some(Value::Time(t)) = vals.first().cloned() else { continue };
            let (key_pos, inputs, arity) = {
                let info = &self.rels[rel];
                (info.key_pos, info.inputs.clone(), self.prog.relations.get(&info.name).map(|s| s.args.len()).unwrap_or(0))
            };
            if arity == 0 || inputs.len() + 1 != vals.len() || self.memo.get(&(rel, vals.clone())).is_some() {
                continue;
            }
            let mut pattern = vec![None; arity];
            pattern[key_pos] = Some(Value::Time(t));
            for (&i, v) in inputs.iter().zip(&vals[1..]) {
                pattern[i] = Some(v.clone());
            }
            behind |= matches!(self.call(rel, &pattern), Err(RunError::BehindWindow(_)));
        }
        self.stats.warm_secs += started.elapsed().as_secs_f64();
        Some((from, behind))
    }

    /// Whether bar `t` is behind the horizon of a run whose stores are
    /// trimmed: before the eviction's last cutoff, once a stored row was
    /// dropped. A derivation there would read rows the horizon dropped, so
    /// nothing is derived there (`eval.rs`, `colplan.rs`). The cutoffs are
    /// the kernel's own, so the answer does not move when the memo is cut
    /// back (E-135, E-181); while the stores hold every row a derivation
    /// reads what the whole history holds, and nothing is behind anything.
    #[inline]
    pub(crate) fn behind_horizon(&self, t: i64) -> bool {
        self.cfg.trim_stores && self.trim_cutoff != i64::MIN && t < self.evict_cutoff
    }

    /// The earliest bar a read made from the bar `t` on can land at over
    /// every chain of the program's reads (`held_floors`, ERRATA E-183):
    /// the memo's horizon is the longest single lookback, and a relation
    /// derived at an earlier bar for another rule's `lag` reads its own
    /// lookback from there. Each step is taken on its calendar's own
    /// labels, so a chain across a closure reaches the bar before it,
    /// however long (a week a step, E-180's `chain_reach`, did not).
    /// Followed again once the bars have moved a day: the bar an older one
    /// reached is earlier, never later. `chain_from` keeps the bar each
    /// relation is asked for at along the chains (`reads_dropped`).
    fn chain_floor(&mut self, t: i64) -> i64 {
        let (at, floor) = self.chain_back;
        if at != i64::MIN && t >= at && t - at < time::DAY {
            return floor;
        }
        let floors = self.held_floors(t);
        let n = self.prog.relations.len().min(floors.len());
        let floor = floors[..n].iter().copied().min().unwrap_or(t);
        self.chain_from = floors;
        self.chain_back = (t, floor);
        floor
    }

    /// Drop memo entries no later bar needs (see `memo_horizon`): those keyed
    /// before both `t - horizon` and `keep_from`, except the latest entry of
    /// each relation read through `asof` for its inputs and, in a run that
    /// keeps its whole history, every result of the relations later bars
    /// read at old keys (`memo_pinned`) and every result derived behind the
    /// last cutoff (`keeps_behind`, E-190). A dropped entry is recomputed if
    /// asked for, so this bounds memory, never changes results.
    pub fn evict_memo(&mut self, t: i64, keep_from: i64) {
        let Some(h) = self.memo_horizon else { return };
        let started = std::time::Instant::now();
        // A small memo is not worth a pass -- unless the stores are trimmed:
        // then the memo is evicted at every barrier, since what it would
        // keep is unreachable and it would be the run's unbounded holder
        // otherwise (its entries are keys, a few per bar). With the whole
        // history kept, the derived results and the as-of shortcuts are
        // weighed apart (E-190): shortcuts past the threshold (one per entity
        // and bar walked since E-132) drop shortcuts only, and the derived
        // results are evicted only when they are past it themselves.
        let memo_min = self.memo_min;
        let derived = self.cfg.trim_stores || self.memo.evictable() >= memo_min;
        if !derived && self.asof_memo.len() < memo_min && self.workers.iter().all(|w| w.asof_memo.len() < memo_min) {
            return;
        }
        let mut cutoff = (t - h).min(keep_from);
        // With the stores trimmed a read behind the cutoff is answered from
        // what the eviction kept (`behind_horizon`): no further forward
        // than the chains of reads reach back, less the week of slack the
        // single lookback has (a tuple received a few days late finds what
        // its bar reads, `recomputable`).
        if self.cfg.trim_stores {
            cutoff = cutoff.min(self.chain_floor(t).saturating_sub(LINK_GAP));
        }
        for (i, (res, n)) in self.rows_lookback.iter().enumerate() {
            // The walk back over a window's bars, once per bar of its
            // calendar: a barrier between two of them (a minute of a
            // session calendar) finds the same bar. The rows are counted
            // per instrument on a calendar each has of its own (E-184).
            let Some(d) = self.domains.get(res) else { return };
            let Some(&latest) = d.range(..=t).next_back() else { return };
            let back = match self.rows_back.get(i) {
                Some(&(at, back)) if at == latest => back,
                _ => {
                    let Some(back) = self.rows_back_from(res, t, *n + 3) else { return };
                    self.rows_back.resize(self.rows_lookback.len(), (i64::MIN, i64::MIN));
                    self.rows_back[i] = (latest, back);
                    back
                }
            };
            cutoff = cutoff.min(back);
        }
        // A cutoff that has not moved drops nothing the last pass kept
        // (what was memoised behind it since is dropped when it moves):
        // under a rows window of another calendar it moves once a bar of
        // that calendar, not once a barrier.
        if (!derived || cutoff == self.evict_cutoff) && self.asof_memo.len() < self.asof_memo_next && self.workers.iter().all(|w| w.asof_memo.len() < w.asof_memo_next) {
            self.stats.evict_secs += started.elapsed().as_secs_f64();
            return;
        }
        // With the stores trimmed `derived` always holds, `memo_pinned` is
        // empty and nothing is kept for the run (`keeps_behind`): the pass is
        // the trimmed run's own (E-180, E-183, E-184). With the whole history
        // kept the temporal recursions are pinned (E-190), so no entity's
        // latest tuples are kept apart.
        if derived {
            let entity_pos: Vec<Option<usize>> = self.rels.iter().map(|r| if r.stored { None } else { r.entity_positions.first().copied() }).collect();
            // Each entity's latest tuples are kept of the temporal recursions
            // and, with the stores trimmed, of every relation a read can reach
            // behind the horizon (ERRATA E-184).
            let mut chained: FxHashSet<usize> = self.recursive_rels.iter().copied().collect();
            if self.cfg.trim_stores {
                chained.extend((0..self.entity_kept.len()).filter(|&r| self.entity_kept[r]));
                self.keep_before_eviction(cutoff);
            }
            self.memo.evict_before(cutoff, &self.asof_read, &entity_pos, &chained, &self.memo_pinned);
            self.evict_cutoff = cutoff;
            if self.horizon_floor != i64::MAX {
                self.horizon_floor = self.horizon_floor.max(cutoff);
            }
            // A kept result keeps its stuck instances: a later call whose
            // pattern meets one halts there as it did.
            let memo = &self.memo;
            self.memo_stuck.retain(|k, _| Memo::time_of(k) >= cutoff || memo.is_kept(k));
        }
        // The as-of shortcuts are not bucketed: scanned only once they double.
        if self.asof_memo.len() >= self.asof_memo_next {
            self.asof_memo.retain(|(_, _, k), _| *k >= cutoff);
            self.asof_memo_next = (2 * self.asof_memo.len()).max(self.memo_min);
        }
        // The workers' shortcuts, one entry per entity and bar walked since
        // E-132: evicted with this kernel's, or they are held for the run.
        for w in &mut self.workers {
            if w.asof_memo.len() >= w.asof_memo_next {
                w.asof_memo.retain(|(_, _, k), _| *k >= cutoff);
                w.asof_memo_next = (2 * w.asof_memo.len()).max(memo_min);
            }
        }
        self.stats.evict_secs += started.elapsed().as_secs_f64();
    }

    /// Evict at every bar however small the memo (what tests use to prove
    /// that eviction never changes a result).
    /// Drop the stored rows behind the retention horizon: before the oldest
    /// bar any reader reaches from `t` -- the memo's horizon, the chains of
    /// reads (`chain_floor`), every `rows`
    /// window's count plus the slack a cold group walks back, the executor's
    /// volume and volatility windows over its own bars (`executor_floor`),
    /// the decision bucket's own bars -- less a week. A relation read `asof` keeps the latest row of each identity.
    /// A program whose lookback is unbounded trims nothing.
    pub fn trim_stores(&mut self, t: i64, executor_floor: i64) {
        let Some(h) = self.memo_horizon else { return };
        if executor_floor == i64::MIN {
            return;
        }
        let started = std::time::Instant::now();
        // A temporally recursive relation reaches back to each entity's
        // first row: its chain is extended at this bar for every entity
        // present, while the rows it reads are still held, so that no
        // later demand has to walk behind the horizon. A halt met here is
        // memoised and raised where a decision demands it.
        for rel in self.recursive_rels.clone() {
            let (key_pos, arity) = {
                let info = &self.rels[rel];
                (info.key_pos, self.prog.relations.get(&info.name).map(|s| s.args.len()).unwrap_or(0))
            };
            if arity == 0 {
                continue;
            }
            let mut pattern = vec![None; arity];
            pattern[key_pos] = Some(Value::Time(t));
            let _ = self.call(rel, &pattern);
        }
        self.stats.warm_secs += started.elapsed().as_secs_f64();
        let started = std::time::Instant::now();
        let mut cutoff = (t - h).min(executor_floor).min(self.chain_floor(t).saturating_sub(LINK_GAP));
        for (i, (res, n)) in self.rows_lookback.iter().enumerate() {
            // The walk back over a window's bars, once per bar of its
            // calendar as the eviction's is: a barrier between two of them
            // (a minute of a session calendar) finds the same bar. The
            // walk reads the labels at or before the bar, the calendar's
            // and each instrument's: it is the walk kept while the
            // calendar has the labels it had (it only gains them, as its
            // barriers come) and none already held lies between the two
            // bars (an instrument's sessions, and every label of a kernel
            // loaded whole, are held ahead of the bar).
            let labels = self.domains.get(res).map_or(0, |d| d.len());
            let back = match self.rows_back_trim.get(i) {
                Some(w) if w.labels == labels && w.from <= t && t < w.until => {
                    // Debug builds (the tests) walk it too: the walk kept
                    // is the walk from this bar.
                    debug_assert_eq!(
                        w.back,
                        self.rows_back_from(res, t, n + eval::ROWS_SLACK + 3),
                        "the trim's walk kept from {} is not the walk from {}",
                        w.from,
                        t
                    );
                    w.back
                }
                _ => {
                    let back = self.rows_back_from(res, t, n + eval::ROWS_SLACK + 3);
                    let until = self.rows_back_until(res, t);
                    self.rows_back_trim.resize(self.rows_lookback.len(), RowsBack::default());
                    self.rows_back_trim[i] = RowsBack { labels, from: t, until, back };
                    back
                }
            };
            match back {
                Some(b) => cutoff = cutoff.min(b),
                None => return,
            }
        }
        cutoff = cutoff.min(self.decision_bucket(t).0).saturating_sub(LINK_GAP);
        // A relation read at an entity's previous row keeps the rows at its
        // anchors (ERRATA E-184): no row is dropped before the eviction has
        // told where each entity's anchors are.
        let anchored = self.stored_kept.iter().any(|&k| k);
        if anchored {
            cutoff = cutoff.min(self.evict_cutoff);
        }
        let mut anchors: FxHashMap<Value, smallvec::SmallVec<[i64; 2]>> = FxHashMap::default();
        if anchored {
            for ((_, e), &k) in self.anchors.iter() {
                let keys = anchors.entry(e.clone()).or_default();
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        let rels = &self.rels;
        let asof_read = &self.asof_read;
        let stored_kept = &self.stored_kept;
        let mut dropped = 0;
        for (rel, st) in self.stores.iter_mut().enumerate() {
            dropped += match (stored_kept.get(rel).copied().unwrap_or(false), rels[rel].entity_positions.first()) {
                (true, Some(&e)) => st.trim_keeping(cutoff, &rels[rel].identity, e, &anchors),
                _ => st.trim_before(cutoff, &rels[rel].identity, asof_read.contains(&rel)),
            };
        }
        self.horizon_floor = match self.horizon_floor {
            i64::MAX => self.evict_cutoff.max(cutoff),
            h => h.max(cutoff),
        };
        if dropped > 0 || self.trim_cutoff != i64::MIN {
            self.trim_cutoff = self.trim_cutoff.max(cutoff);
        }
        self.stats.trimmed_rows += dropped;
        self.stats.trim_secs += started.elapsed().as_secs_f64();
    }

    /// The stored relations this run keeps (`relations_read`, or every one
    /// after `keep_unread_relations`): what the stream carries
    /// (`bind::stream_spec`) and what the fold lets in at its door.
    pub fn read_relations(&self) -> FxHashSet<usize> {
        self.read_rels.iter().enumerate().filter(|(_, read)| **read).map(|(id, _)| id).collect()
    }

    /// The labels this kernel holds of a calendar the program names (tests).
    pub fn labels_of(&self, calendar: &str) -> Vec<i64> {
        self.prog
            .calendars
            .get(calendar)
            .and_then(|c| self.domains.get(c))
            .map(|d| d.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The universe's views this kernel reads at their buckets' last bars
    /// (08-levels L-9.3, rewrite R10), by name: those the rules admit, on
    /// the sessions the kernel was given (guard G6).
    pub fn last_bar_views(&self) -> Vec<String> {
        let mut names: Vec<String> = self.compiled.iter().filter(|c| c.last_bar).map(|c| self.prog.rules[c.idx].head.name.clone()).collect();
        names.sort();
        names.dedup();
        names
    }

    /// The relations this run reads through their levels and delivered
    /// answers alone, whose rows the stream counts and does not carry
    /// (`unread_after_delivery`; 08-levels, L-7.1), by name.
    pub fn left_relations(&self) -> Vec<String> {
        let mut names: Vec<String> = self.left.iter().enumerate().filter(|(_, left)| **left).map(|(id, _)| self.rels[id].name.clone()).collect();
        names.sort();
        names
    }

    /// Keep every relation, read or not (tests that prove the projection
    /// changes nothing).
    pub fn keep_unread_relations(&mut self) {
        self.read_rels.fill(true);
    }

    /// Keep the listing when a command reads it after the run
    /// (`Replay::read_after`): E-141 leaves it out only for want of a
    /// reader. The companions, the tickers and the classification stay as
    /// E-127 projects them, read after the run or not (E-142).
    pub(crate) fn keep_read_after(&mut self, names: &[String]) {
        if let Some(id) = self.rel_ids.get("listed").copied().filter(|_| names.iter().any(|n| n == "listed")) {
            self.read_rels[id] = true;
        }
    }

    /// The stored relations a run reads: every one but the pure data a
    /// run can prove it never reads -- the bar companions `open`, `high` and
    /// `low` when no rule names them and no decision fills at the open or on
    /// a limit or stop, the identity relations `ticker` and
    /// `classification` when no rule names them, and the listing `listed`
    /// when no rule names it and no observation reads it (E-141; a command
    /// that reads it after the run keeps it, `keep_read_after`). The
    /// executor and the kernel read other relations by name (the
    /// settlements, the margins, the quotes), so nothing else is projected
    /// (06-performance 3.3, E-127: the first step of the stream projection).
    fn relations_read(&self) -> FxHashSet<usize> {
        let mut named: FxHashSet<usize> = FxHashSet::default();
        for rule in &self.prog.rules {
            let mut stack: Vec<&Literal> = rule.body.iter().collect();
            while let Some(lit) = stack.pop() {
                let atom = match lit {
                    Literal::Atom(a) | Literal::Neg(a) => Some(a),
                    Literal::AsOf { atom, .. } | Literal::Top { atom, .. } => Some(atom),
                    Literal::Agg { conj, .. } => {
                        stack.extend(conj.iter());
                        None
                    }
                    Literal::Case { branches, .. } => {
                        stack.extend(branches.iter().flat_map(|b| b.guard.iter()));
                        None
                    }
                    _ => None,
                };
                if let Some(&id) = atom.and_then(|a| self.rel_ids.get(&a.name)) {
                    named.insert(id);
                }
            }
        }
        // Contracts settle and exercise on prints the companions carry (an
        // index option at the AM print): a class with contracts keeps them.
        let companions = self.orders_read_companions() || self.has_options || !self.contracts.is_empty();
        // A delivery store is read once its literal is delivered (`bind::push_down`).
        (0..self.prog.relations.len())
            .filter(|&id| {
                let name = self.rels[id].name.as_str();
                match name {
                    "open" | "high" | "low" => companions || named.contains(&id),
                    "ticker" | "classification" => named.contains(&id),
                    // An observation reads its relation's rows at every bar
                    // (`outputs::observe_bar`), whatever the rules name.
                    "listed" => named.contains(&id) || self.prog.observes.iter().any(|o| o.rel == name),
                    _ => true,
                }
            })
            .collect()
    }

    /// The stored relations the kernel need not keep once the pushed
    /// literals are delivered (ERRATA E-158), dropped at the fold's door: a delivered literal's own
    /// relation, which its pass read whole and proved received in time (a
    /// product's second relation is read only at the first's instruments),
    /// that every rule reads only inside the window of a delivered literal,
    /// directly or through the one rule of a product that only such windows
    /// read, and that nothing reads by name: not an observation, not the
    /// invariants (the price relation the book is marked at), not the clock
    /// of a session-offset decision, and none of `keep`, the relations the
    /// executor reads (`Executor::reads_stores`), or every relation when a
    /// command reads the kernel after the run (`Replay::read_after`,
    /// `Replay::read_after_any`).
    ///
    /// The executor's own reads no longer keep a bar relation it reads
    /// through the accessors alone (`bars`, `Executor::reads_bars`) when
    /// every role it reads of the relation has its level delivered
    /// (08-levels, L-5; ERRATA E-222): the accessors then read the level,
    /// and the price relation is dropped as any other. A relation no rule
    /// reads is dropped on its levels alone.
    pub(crate) fn unread_after_delivery(&self, keep: &[String], bars: &[String]) -> Vec<usize> {
        let delivered: FxHashSet<(usize, usize)> = self.pushed.iter().filter(|(_, p)| p.delivered.is_some()).map(|(&at, _)| at).collect();
        // The roles the accessors read of each relation, and whether each
        // is read from a level in this run.
        let roles: [(levels::Role, Option<usize>); 5] = [
            (levels::Role::Price, self.price_rel.filter(|&id| self.rels[id].stored)),
            (levels::Role::Volume, self.volume_rel),
            (levels::Role::Open, self.open_rel.map(|(id, _)| id)),
            (levels::Role::High, self.high_rel.map(|(id, _)| id)),
            (levels::Role::Low, self.low_rel.map(|(id, _)| id)),
        ];
        let served = |id: usize| roles.iter().filter(|(_, rel)| *rel == Some(id)).all(|(role, _)| self.bar_levels[role.index()].is_some());
        let levelled: Vec<usize> = roles.iter().filter(|(role, _)| self.bar_levels[role.index()].is_some()).filter_map(|(_, rel)| *rel).collect();
        if delivered.is_empty() && levelled.is_empty() {
            return Vec::new();
        }
        // Every relation each rule reads, and whether inside a delivered
        // literal's window (walked as `relations_read` walks them).
        let mut reads: Vec<(usize, &str, bool)> = Vec::new();
        for (ri, rule) in self.prog.rules.iter().enumerate() {
            let mut stack: Vec<(&Literal, bool)> = rule.body.iter().enumerate().map(|(li, l)| (l, delivered.contains(&(ri, li)))).collect();
            while let Some((lit, inside)) = stack.pop() {
                let atom = match lit {
                    Literal::Atom(a) | Literal::Neg(a) => Some(a),
                    Literal::AsOf { atom, .. } | Literal::Top { atom, .. } => Some(atom),
                    Literal::Agg { conj, .. } => {
                        stack.extend(conj.iter().map(|c| (c, inside)));
                        None
                    }
                    Literal::Case { branches, .. } => {
                        stack.extend(branches.iter().flat_map(|b| b.guard.iter()).map(|c| (c, inside)));
                        None
                    }
                    _ => None,
                };
                if let Some(a) = atom {
                    reads.push((ri, a.name.as_str(), inside));
                }
            }
        }
        // A product's reads are inside when every read of the product is.
        let products: FxHashSet<&str> = self
            .pushed
            .values()
            .filter(|p| p.delivered.is_some())
            .filter_map(|p| p.shape.factor.as_ref().map(|f| f.product.as_str()))
            .filter(|&q| reads.iter().all(|&(_, name, inside)| name != q || inside))
            .collect();
        let only_inside = |name: &str| reads.iter().all(|&(ri, n, inside)| n != name || inside || products.contains(self.prog.rules[ri].head.name.as_str()));
        let mut left: Vec<usize> = self
            .pushed
            .values()
            .filter(|p| p.delivered.is_some())
            .filter_map(|p| self.rel_ids.get(&p.shape.relation).copied())
            .chain(levelled)
            .filter(|&id| {
                let name = self.rels[id].name.as_str();
                // The executor's reads of it, all through levels.
                let through_levels = bars.iter().any(|n| n == name) && served(id);
                self.read_rels[id]
                    && only_inside(name)
                    && (through_levels || !keep.iter().any(|n| n == name))
                    && !self.prog.observes.iter().any(|o| o.rel == name)
                    && (through_levels || self.price_rel != Some(id))
                    && self.clock_rel != Some(id)
            })
            .collect();
        left.sort_unstable();
        left.dedup();
        left
    }

    /// Whether a stored relation is dropped at the fold's door for the
    /// delivered literals that read it (`unread_after_delivery`, ERRATA
    /// E-158): the fold does not keep it, and it is a delivered literal's
    /// relation.
    pub(crate) fn left_for_delivery(&self, rel: usize) -> bool {
        self.left.get(rel).copied().unwrap_or(false)
    }

    /// A stored relation's rows, for a reader. A relation dropped for its
    /// delivered literals holds no row, and nothing but
    /// them was found to read it (ERRATA E-158): in a debug build a read of
    /// it stops here, so that a reader the rule missed fails loudly
    /// instead of reading nothing.
    pub(crate) fn store(&self, rel: usize) -> &Store {
        debug_assert!(!self.left_for_delivery(rel), "`{}` is dropped for its delivered literals and is read (E-158)", self.rels[rel].name);
        &self.stores[rel]
    }

    /// `store`, for a read that sorts a block first.
    pub(crate) fn store_mut(&mut self, rel: usize) -> &mut Store {
        debug_assert!(!self.left_for_delivery(rel), "`{}` is dropped for its delivered literals and is read (E-158)", self.rels[rel].name);
        &mut self.stores[rel]
    }

    /// Whether a decision of this program can fill at the open or on a
    /// limit or stop: the default order kind, or an order named in a
    /// decide rule's head.
    pub(crate) fn orders_read_companions(&self) -> bool {
        levels::orders_fill_in_the_bar(self.prog)
    }

    /// The relations by the seconds spent deriving them (callees excluded),
    /// with their derivations: all of them, those that left a stuck
    /// instance or a halt, and those of at most `eval::SORTED_MIN` tuples.
    pub fn derive_times(&self) -> Vec<(String, f64, usize, u64, u64)> {
        let mut v: Vec<(String, f64, usize, u64, u64)> = self
            .rels
            .iter()
            .zip(&self.derive_secs)
            .zip(&self.coverage)
            .zip(self.stuck_bars.iter().zip(&self.small_bars))
            .filter(|(((_, s), _), _)| **s > 0.0)
            .map(|(((r, s), c), (stuck, small))| (r.name.clone(), *s, c.0, *stuck, *small))
            .collect();
        v.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        v
    }

    /// The relations by the tuples the stream delivered of each, with the
    /// rows its store holds now (what the retention horizon left, and
    /// nothing for a relation the run does not read): the count the stream
    /// projection is judged by (06-performance 3.3).
    pub fn store_counts(&self) -> Vec<(String, u64, usize)> {
        let mut v: Vec<(String, u64, usize)> = self
            .received
            .iter()
            .enumerate()
            .filter(|(_, n)| **n > 0)
            .map(|(rel, n)| (self.rels[rel].name.clone(), *n, self.stores.get(rel).map(|s| s.len()).unwrap_or(0)))
            .collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        v
    }

    /// How far back of a bar the memo is kept, in nanoseconds: the longest
    /// single lookback of any rule and a week; `None` when one is unbounded.
    pub fn memo_horizon(&self) -> Option<i64> {
        self.memo_horizon
    }

    /// Stored rows held now, every relation together.
    pub fn store_rows(&self) -> usize {
        self.stores.iter().map(|s| s.len()).sum()
    }

    pub fn force_memo_eviction(&mut self) {
        self.memo_min = 0;
        self.asof_memo_next = 0;
    }

    /// Entries in the memo now (reported by `--timing`).
    pub fn memo_len(&self) -> usize {
        self.memo.len()
    }

    /// The most as-of shortcuts one table holds now, this kernel's or a
    /// worker's: what `evict_memo` weighs against `memo_min` beside the
    /// derived results (E-190).
    pub fn asof_memo_len(&self) -> usize {
        self.workers.iter().map(|w| w.asof_memo.len()).fold(self.asof_memo.len(), usize::max)
    }

    /// The results kept for the run now (`Memo::kept`, E-190): in a run that
    /// keeps its whole history, the pinned relations' results the cutoff
    /// passed and every result derived behind it. None in a run whose
    /// stores are trimmed, which reads behind its horizon from what the
    /// eviction keeps of each entity (`KernelStats::kept_entity_rows`,
    /// E-184).
    pub fn memo_kept_for_run(&self) -> usize {
        self.memo.kept_for_run()
    }

    /// The kernel's symbol names, by symbol id (identifier order).
    pub fn symbol_names(&self) -> &[String] {
        self.symbols.names()
    }

    /// A relation's name, by id.
    pub fn relation_name(&self, rel: usize) -> &str {
        &self.rels[rel].name
    }

    pub fn relation_id(&self, name: &str) -> Option<usize> {
        self.rel_ids.get(name).copied()
    }

    pub fn relation_cal(&self, rel: usize) -> Cal {
        self.rels[rel].cal.clone()
    }

    /// The native resolution a stored relation's keys are read at: a catalog
    /// relation's or a series', else the base.
    pub fn relation_native(&self, rel: usize) -> Resolution {
        self.prog.relations.get(&self.rels[rel].name).and_then(|s| s.native).unwrap_or(self.prog.base)
    }

    pub fn is_primitive(&self, rel: usize) -> bool {
        matches!(self.prog.relations.get(&self.rels[rel].name).map(|s| &s.kind), Some(Kind::Primitive { .. }))
    }

    /// Whether a stored relation is the kernel's own, a delivered literal's
    /// answers (ERRATA E-157), not one of the program's.
    pub(crate) fn is_delivery_store(&self, rel: usize) -> bool {
        rel >= self.prog.relations.len()
    }

    pub fn program(&self) -> &'p Program {
        self.prog
    }

    /// Why a run decided at no bar: its window (`--start`, `--end`, the
    /// report block's) holds none of the decision calendar's labels, said
    /// with the window and the labels the data has (ERRATA E-201); else the
    /// data has none.
    pub(crate) fn no_bars(&self) -> RunError {
        let (lo, hi) = (self.cfg.start, self.cfg.end);
        let Some(labels) = self.schedule.get(&self.prog.decision_cal) else { return RunError::NoBars };
        let (Some(first), Some(last)) = (labels.first(), labels.last()) else { return RunError::NoBars };
        let (from, to) = (lo.unwrap_or(i64::MIN), hi.unwrap_or(i64::MAX));
        if (lo.is_none() && hi.is_none()) || (from <= to && labels.range(from..=to).next().is_some()) {
            return RunError::NoBars;
        }
        let side = |t: Option<i64>, open: &str| t.map(time::format_timestamp).unwrap_or_else(|| open.to_string());
        RunError::Request(format!(
            "the run's window, from {} to {}, holds no bar of the decision calendar: the data's bars run from {} to {}",
            side(lo, "the first bar"),
            side(hi, "the last bar"),
            time::format_timestamp(*first),
            time::format_timestamp(*last)
        ))
    }

    /// The decision bars of the run: the decision calendar's domain within
    /// the configured window.
    pub fn decision_bars(&self) -> Vec<i64> {
        let lo = self.cfg.start.unwrap_or(i64::MIN);
        let hi = self.cfg.end.unwrap_or(i64::MAX);
        self.domains.get(&self.prog.decision_cal).map(|d| d.range(lo..=hi).copied().collect()).unwrap_or_default()
    }

    /// The base bars of decision bar `t`'s bucket: `(t, t)` on the base
    /// calendar, else from the bar after the previous label to `t`.
    pub(crate) fn decision_bucket(&self, t: i64) -> (i64, i64) {
        if self.prog.decision_cal == Cal::Base {
            return (t, t);
        }
        let prev = self.domains.get(&self.prog.decision_cal).and_then(|d| d.range(..t).next_back().copied());
        (prev.map(|p| p + 1).unwrap_or(i64::MIN), t)
    }

    /// The session of `sym` holding base bar `t`: its open and label.
    pub fn session_at(&self, sym: Sym, t: i64) -> Option<(i64, i64)> {
        let v = self.sessions.get(&sym)?;
        let i = v.partition_point(|(_, l)| *l < t);
        let (open, label) = *v.get(i)?;
        (open < t && t <= label).then_some((open, label))
    }

    /// The trading day of `sym` at base bar `t`, as a key that changes when
    /// the day does: the label of the session holding `t`, or of the next
    /// one where `t` falls between two (an order sent in the break works in
    /// the session that follows); the UTC day for a symbol with no sessions.
    /// A `day` order lives for the day of the first bar it could fill at
    /// (E-207): a Globex session runs through UTC midnight.
    pub fn trading_day(&self, sym: Sym, t: i64) -> i64 {
        match self.sessions.get(&sym) {
            Some(v) if !v.is_empty() => v.get(v.partition_point(|(_, l)| *l < t)).map_or(i64::MAX, |(_, l)| *l),
            _ => time::day_key(t),
        }
    }

    fn rel(&self, name: &str) -> Result<usize, RunError> {
        self.rel_ids.get(name).copied().ok_or_else(|| RunError::Internal(format!("unknown relation `{}`", name)))
    }

    /// The per-literal counters so far (see `RunResult::literal_counts`).
    pub fn literal_counts(&self) -> &[Vec<(u64, u64, u64)>] {
        &self.literal_counts
    }

    /// The bars of the time domain of a calendar: what a relation on it can
    /// be queried at.
    pub fn bars_at(&self, cal: &Cal) -> Vec<i64> {
        self.domains.get(cal).map(|d| d.iter().copied().collect()).unwrap_or_default()
    }

    /// The calendar's bars after `after` and up to `upto`; with no `after`,
    /// `upto` alone when it is one of them.
    pub fn bars_between(&self, cal: &Cal, after: Option<i64>, upto: i64) -> Vec<i64> {
        let Some(d) = self.domains.get(cal) else { return Vec::new() };
        match after {
            Some(a) if a < upto => d.range((std::ops::Bound::Excluded(a), std::ops::Bound::Included(upto))).copied().collect(),
            Some(_) => Vec::new(),
            None => d.range(upto..=upto).copied().collect(),
        }
    }

    /// `t` is a bar of the calendar's domain, or the error naming the
    /// nearest bars (what `explain` and `query` refuse: a label between two
    /// bars would read a phantom bucket).
    pub fn check_bar(&self, cal: &Cal, t: i64) -> Result<(), RunError> {
        let domain = self.domains.get(cal).ok_or_else(|| RunError::Internal(format!("no time domain at {}", cal)))?;
        if domain.contains(&t) {
            Ok(())
        } else {
            Err(RunError::NotABar {
                t,
                cal: self.prog.cal_name(cal),
                before: domain.range(..t).next_back().copied(),
                after: domain.range(t..).next().copied(),
            })
        }
    }

    /// The id of a kernel relation that every program has.
    pub(crate) fn rel_id(&self, name: &str) -> usize {
        self.rel_ids[name]
    }

    /// The tuples of `relation` at bar `t` for the given `+` inputs (in
    /// signature order), after a run: what a study reads back from a run
    /// (data-bundle doc, section 7, "per-run relations on request").
    pub fn query(&mut self, relation: &str, t: i64, inputs: &[Value]) -> Result<Vec<Tuple>, RunError> {
        let rel = self
            .rel_ids
            .get(relation)
            .copied()
            .ok_or_else(|| RunError::Config(format!("`{}` is not a relation of this program", relation)))?;
        let info = self.rels[rel].clone();
        if inputs.len() != info.inputs.len() {
            return Err(RunError::Config(format!("`{}` takes {} input(s), {} given", relation, info.inputs.len(), inputs.len())));
        }
        let width = self.prog.relations[relation].args.len();
        let mut pattern: Vec<Option<Value>> = vec![None; width];
        pattern[info.key_pos] = Some(Value::Time(t));
        for (&i, v) in info.inputs.iter().zip(inputs) {
            pattern[i] = Some(v.clone());
        }
        // What an earlier reader left noted is not this query's.
        self.forgive_behind();
        let found = self.call(rel, &pattern);
        // A bar before what the run's window kept (E-183): refused, whether
        // the read met it in a rule or in a store's block.
        if let Some(e) = self.behind_reach() {
            return Err(e);
        }
        Ok(found?.iter().map(|(tu, _)| tu.clone()).collect())
    }

    /// Price of `sym` for marking at decision bar `t`: the bar's price, or
    /// the last price seen when the bar has none.
    pub fn price_at(&mut self, sym: Sym, t: i64) -> Option<f64> {
        match self.bar_price(sym, t) {
            Some(p) => Some(p),
            None => self.last_price.get(&sym).copied(),
        }
    }

    /// A field of `sym`'s bar at decision bar `t` from a companion of the
    /// price relation: the tuple at `t`, or over the fine tuples of its
    /// bucket the first (`open`), the largest (`high`) or the smallest (`low`).
    fn bar_field(&self, role: levels::Role, rel: Option<(usize, usize)>, sym: Sym, t: i64, pick: fn(Option<f64>, f64) -> f64) -> Option<f64> {
        let (id, col) = rel?;
        match self.bar_level(role, sym, t) {
            // A session's bucket without a level is on rows: the stream
            // sent them, and the fold below reads them (L-10.3).
            Some(None) if self.session_levels => {}
            Some(level) => return level,
            None => {}
        }
        let info = &self.rels[id];
        let entity_pos = *info.entity_positions.first()?;
        if info.cal == self.prog.decision_cal {
            return self
                .store(id)
                .by_time
                .get(&t)
                .and_then(|tus| tus.iter().find(|tu| tu[entity_pos] == Value::Equity(sym)))
                .and_then(|tu| tu[col].as_f64());
        }
        let (lo, hi) = self.decision_bucket(t);
        self.reads_from(id, lo);
        let mut acc = None;
        for (_, tus) in self.store(id).by_time.range(lo..=hi) {
            for tu in tus.iter().filter(|tu| tu[entity_pos] == Value::Equity(sym)) {
                if let Some(v) = tu[col].as_f64() {
                    acc = Some(pick(acc, v));
                }
            }
        }
        acc
    }

    /// A role's level of `sym` at decision bar `t`, where the stream
    /// delivers the role's level (08-levels, L-5; ERRATA E-222): the
    /// bucket's summary, none where the bucket holds no bar of the
    /// instrument. `None` when this run reads the role from its base bars.
    /// A level answers at its labels alone: a read at another instant is
    /// noted, and the fold halts on it at the bar's end.
    fn bar_level(&self, role: levels::Role, sym: Sym, t: i64) -> Option<Option<f64>> {
        let store = self.bar_levels[role.index()]?;
        if !self.domains.get(&self.prog.decision_cal).is_some_and(|d| d.contains(&t)) {
            if let Ok(mut first) = self.off_level.lock() {
                first.get_or_insert((store, t));
            }
            return Some(None);
        }
        // A level the session's stream withdrew answers nothing (L-10.3).
        if !self.level_gone.is_empty() && self.level_gone.contains(&(store, t, sym)) {
            return Some(None);
        }
        let key = Value::Equity(sym);
        Some(self.stores[store].by_time.get(&t).and_then(|tus| tus.iter().find(|tu| tu[0] == key)).and_then(|tu| tu[2].as_f64()))
    }

    /// What a tuple of a session's stream is besides a relation's own
    /// (08-levels, L-10): a covered relation's row, which the stream sends
    /// only late, or a row of a bucket the stream sent as rows.
    pub(crate) fn session_kind(&self, stored_rel: &str) -> Option<bind::SessionTuple> {
        if self.covered_stored.iter().any(|c| c == stored_rel) {
            Some(bind::SessionTuple::Late)
        } else if self.rows_objects.iter().any(|(object, _)| object == stored_rel) {
            Some(bind::SessionTuple::Row)
        } else {
            None
        }
    }

    /// The read of a bar level off its labels noted since the last call,
    /// as the error that halts the run (the fold asks at each bar's end).
    pub fn off_level_read(&self) -> Option<RunError> {
        let noted = self.off_level.lock().ok().and_then(|mut first| first.take());
        noted.map(|(store, t)| {
            RunError::Internal(format!(
                "`{}` was read at {}, which is no bar of the decision calendar: a level answers at its labels alone (ERRATA E-222)",
                self.rels[store].name,
                time::format_timestamp(t)
            ))
        })
    }

    /// The open of `sym`'s bar at `t` (the first fine open of its bucket).
    pub fn bar_open(&self, sym: Sym, t: i64) -> Option<f64> {
        self.bar_field(levels::Role::Open, self.open_rel, sym, t, |acc, v| acc.unwrap_or(v))
    }

    pub fn bar_high(&self, sym: Sym, t: i64) -> Option<f64> {
        self.bar_field(levels::Role::High, self.high_rel, sym, t, |acc, v| acc.map(|a| a.max(v)).unwrap_or(v))
    }

    pub fn bar_low(&self, sym: Sym, t: i64) -> Option<f64> {
        self.bar_field(levels::Role::Low, self.low_rel, sym, t, |acc, v| acc.map(|a| a.min(v)).unwrap_or(v))
    }

    /// The last decision bar at or after `t` within `t`'s session (the
    /// instrument's own, or its calendar day) at which `sym` has a price:
    /// the close a market-on-close order decided at `t` executes at (the
    /// session's last print; on a daily or coarser calendar, `t` itself).
    pub fn session_last_bar(&self, sym: Sym, t: i64) -> Option<i64> {
        let Some(end) = self.session_close(sym, t) else { return Some(t) };
        let domain = self.domains.get(&Cal::Base)?;
        let bars: Vec<i64> = domain.range(t..=end).rev().copied().collect();
        bars.into_iter().find(|&b| self.has_price(sym, b))
    }

    /// The instant a market-on-close order decided at `t` waits for: the
    /// end of `sym`'s session holding `t` (its label), or, on a base without
    /// sessions, the last base bar of `t`'s day in the schedule (the
    /// calendar is known before the bars are, the prints are not). `None`
    /// where `moc` executes at `t` itself: a daily or coarser base, or a
    /// decision calendar coarser than the base. The session's last print is
    /// known only once the stream has passed this instant (K-4.2: the
    /// session close drives `moc`).
    pub fn session_close(&self, sym: Sym, t: i64) -> Option<i64> {
        if !self.prog.base.is_sub_daily() || self.prog.decision_cal != Cal::Base {
            return None;
        }
        match self.session_at(sym, t) {
            Some((_, label)) => Some(label),
            None => {
                let day_end = time::floor_div(t, time::DAY) * time::DAY + time::DAY - 1;
                Some(self.schedule.get(&Cal::Base).and_then(|d| d.range(t..=day_end).next_back().copied()).unwrap_or(day_end))
            }
        }
    }

    /// Whether `sym` has a print at base bar `t`: a tuple of the price
    /// relation when it is stored, else of the base `close`.
    fn has_price(&self, sym: Sym, t: i64) -> bool {
        let stored = self.price_rel.filter(|&id| self.rels[id].stored).or_else(|| self.rel_ids.get("close").copied());
        let Some(id) = stored else { return false };
        let Some(&entity_pos) = self.rels[id].entity_positions.first() else { return false };
        self.store(id).by_time.get(&t).map(|tus| tus.iter().any(|tu| tu[entity_pos] == Value::Equity(sym))).unwrap_or(false)
    }

    /// Currency per point per unit held: a future's multiplier, 1 for a share.
    pub fn multiplier(&self, sym: Sym) -> f64 {
        self.contracts.get(&sym).map(|c| c.multiplier).unwrap_or(1.0)
    }

    /// Currency per point per unit held at bar `t`, what the simulator
    /// values a position and a fill at (ERRATA E-240): a futures root's
    /// `point_value` in force at the bar (of its rows keyed at or before
    /// `t`, the last received by `t`), else `multiplier`. A root whose
    /// rows state its multiplier at every bar is valued as before.
    pub fn multiplier_at(&self, sym: Sym, t: i64) -> f64 {
        if let Some(v) = self.point_values.get(&sym) {
            let end = v.partition_point(|x| x.0 <= t);
            if let Some(x) = v[..end].iter().rev().find(|x| x.1 <= t) {
                return x.2;
            }
        }
        self.multiplier(sym)
    }

    /// A future: sold short without a borrow, priced back-adjusted.
    pub fn is_future(&self, sym: Sym) -> bool {
        self.contracts.get(&sym).map(|c| c.future).unwrap_or(false)
    }

    /// An option: an instrument with terms (K-5.5.1).
    pub fn is_option(&self, sym: Sym) -> bool {
        self.contracts.get(&sym).is_some_and(|c| c.option.is_some())
    }

    /// A contract (a future or an option): sold short without a borrow,
    /// charged `commission per_contract`.
    pub fn is_contract(&self, sym: Sym) -> bool {
        self.contracts.get(&sym).is_some_and(|c| c.future || c.option.is_some())
    }

    /// A future's commission per contract per side, when it has one.
    pub fn commission_per_contract(&self, sym: Sym) -> Option<f64> {
        self.contracts.get(&sym).and_then(|c| c.commission_per_contract)
    }

    /// Volume of `sym` over decision bar `t` from the configured volume
    /// relation: the tuple at `t`, or the sum of the fine tuples in its bucket.
    pub fn bar_volume(&self, sym: Sym, t: i64) -> Option<f64> {
        // An option's volume is its quote's (K-5.5.3).
        if self.has_options && self.is_option(sym) {
            return self.quote_scan(sym, t).and_then(|q| q.volume);
        }
        let id = self.volume_rel?;
        // The bucket's summed volume as its level gives it. The fold below
        // starts at `0.0` and the pass's at the first value, and the two
        // differ only where every value is the negative zero: adding the
        // level to `0.0` is the fold's sum for every bucket (L-6.1).
        match self.bar_level(levels::Role::Volume, sym, t) {
            Some(None) if self.session_levels => {}
            Some(level) => return level.map(|v| 0.0 + v),
            None => {}
        }
        let info = &self.rels[id];
        let entity_pos = *info.entity_positions.first()?;
        let col = self.volume_col;
        if info.cal == self.prog.decision_cal {
            self.store(id)
                .by_time
                .get(&t)
                .and_then(|tus| tus.iter().find(|tu| tu[entity_pos] == Value::Equity(sym)))
                .and_then(|tu| tu[col].as_f64())
        } else {
            let (lo, hi) = self.decision_bucket(t);
            self.reads_from(id, lo);
            let mut sum = None;
            for (_, tus) in self.store(id).by_time.range(lo..=hi) {
                for tu in tus.iter().filter(|tu| tu[entity_pos] == Value::Equity(sym)) {
                    if let Some(v) = tu[col].as_f64() {
                        sum = Some(sum.unwrap_or(0.0) + v);
                    }
                }
            }
            sum
        }
    }

    /// Average daily volume of `sym` at `bars[end]`: at a daily resolution the
    /// mean bar volume over the `adv_window` bars ending there (inclusive);
    /// at a finer resolution the mean over the `adv_window` days before the
    /// bar's day of each day's summed volume (the current, partial day is
    /// left out; on the first day its volume so far stands in). `None`
    /// without any volume.
    pub fn adv(&self, sym: Sym, bars: &[i64], end: usize) -> Option<f64> {
        let end = end.min(bars.len().saturating_sub(1));
        let n = self.cfg.adv_window.max(1);
        if self.prog.base.is_sub_daily() && self.prog.decision_cal == Cal::Base {
            let today = time::day_key(bars[end]);
            let mut days: Vec<(i64, Option<f64>)> = Vec::new();
            for &t in bars[..=end].iter().rev() {
                let d = time::day_key(t);
                if d == today {
                    continue;
                }
                if days.last().map(|(k, _)| *k != d).unwrap_or(true) {
                    if days.iter().filter(|(_, v)| v.is_some()).count() == n {
                        break;
                    }
                    days.push((d, None));
                }
                if let Some(v) = self.bar_volume(sym, t) {
                    let last = days.last_mut().unwrap();
                    last.1 = Some(last.1.unwrap_or(0.0) + v);
                }
            }
            let sums: Vec<f64> = days.iter().filter_map(|(_, v)| *v).collect();
            if sums.is_empty() {
                let so_far: f64 = bars[..=end].iter().rev().take_while(|&&t| time::day_key(t) == today).filter_map(|&t| self.bar_volume(sym, t)).sum();
                return (so_far > 0.0).then_some(so_far);
            }
            return Some(sums.iter().sum::<f64>() / sums.len() as f64);
        }
        let lo = end.saturating_sub(n - 1);
        let vols: Vec<f64> = bars[lo..=end].iter().filter_map(|&t| self.bar_volume(sym, t)).collect();
        if vols.is_empty() {
            None
        } else {
            Some(vols.iter().sum::<f64>() / vols.len() as f64)
        }
    }

    /// Realized volatility of `sym` at `bars[end]`: the sample standard
    /// deviation of its log returns over the `vol_window` bars ending there
    /// (inclusive), from the price relation; `None` with fewer than
    /// `vol_min_obs` returns (a bar without a price yields no return).
    pub fn realized_vol(&mut self, sym: Sym, bars: &[i64], end: usize) -> Option<f64> {
        if self.cfg.slippage_vol_mult == 0.0 {
            return None;
        }
        let lo = end.saturating_sub(self.cfg.vol_window);
        let mut rets = Vec::new();
        let mut prev: Option<f64> = None;
        for &t in &bars[lo..=end.min(bars.len() - 1)] {
            let p = self.bar_price(sym, t);
            if let (Some(a), Some(b)) = (prev, p) {
                // A back-adjusted future may cross zero: no log return there.
                if a > 0.0 && b > 0.0 {
                    rets.push((b / a).ln());
                }
            }
            if p.is_some() {
                prev = p;
            }
        }
        if rets.len() < self.cfg.vol_min_obs.max(2) {
            return None;
        }
        let n = rets.len() as f64;
        let mean = rets.iter().sum::<f64>() / n;
        Some((rets.iter().map(|r| (r - mean).powi(2)).sum::<f64>() / (n - 1.0)).sqrt())
    }

    /// Price of `sym` at decision bar `t` from the configured price relation:
    /// the tuple at `t`, or the last fine tuple in its bucket; `None` when the
    /// bar has no price, so that the executor drops rather than fills.
    pub fn bar_price(&mut self, sym: Sym, t: i64) -> Option<f64> {
        // An option is marked at its quote (K-5.5.2).
        let found = if self.has_options && self.is_option(sym) {
            self.option_mark(sym, t).map(|(p, _)| p)
        } else {
            self.bar_price_quiet(sym, t)
        };
        if let Some(p) = found {
            self.last_price.insert(sym, p);
        }
        found
    }

    /// Whether the price relation is derived (a view at the decision
    /// calendar, a total-return index): the executor then reads it by
    /// evaluation at its own earlier bars (`realized_vol`), and the memo is
    /// kept back to them when the stores are trimmed (`Fold::barrier`).
    pub(crate) fn price_is_derived(&self) -> bool {
        self.price_rel.is_some_and(|id| !self.rels[id].stored)
    }

    /// `bar_price` without remembering the price as the last one seen.
    pub(crate) fn bar_price_quiet(&mut self, sym: Sym, t: i64) -> Option<f64> {
        let id = self.price_rel?;
        let info = self.rels[id].clone();
        let entity_pos = *info.entity_positions.first()?;
        let col = self.price_col;
        let level = match self.bar_level(levels::Role::Price, sym, t) {
            Some(None) if self.session_levels => None,
            level => level,
        };
        let found = if let Some(level) = level {
            level
        } else if !info.stored {
            // A derived price relation (a total-return index): its tuple at
            // the decision bar, evaluated on demand.
            let width = self.prog.relations[&info.name].args.len();
            let mut pattern: Vec<Option<Value>> = vec![None; width];
            pattern[info.key_pos] = Some(Value::Time(t));
            pattern[entity_pos] = Some(Value::Equity(sym));
            match self.call_first(id, &pattern) {
                Ok(tu) => tu.and_then(|tu| tu[col].as_f64()),
                Err(_) => None,
            }
        } else if info.cal == self.prog.decision_cal {
            let key = Value::Equity(sym);
            self.store_mut(id).lookup(t, Some(&key)).iter().find(|tu| tu[entity_pos] == key).and_then(|tu| tu[col].as_f64())
        } else {
            let (lo, hi) = self.decision_bucket(t);
            self.reads_from(id, lo);
            self.store(id)
                .by_time
                .range(lo..=hi)
                .rev()
                .find_map(|(_, tus)| tus.iter().find(|tu| tu[entity_pos] == Value::Equity(sym)).and_then(|tu| tu[col].as_f64()))
        };
        found
    }

    /// The bracketed inputs of a rule: none in the linked program, where
    /// every template is instantiated.
    /// Parse a command-line value as an input of type `ty`: an equity by
    /// identifier, a timestamp, or a literal in the DSL's own grammar.
    pub fn parse_input(&self, ty: &Ty, raw: &str) -> Result<Value, String> {
        let raw = raw.trim();
        match ty {
            Ty::Entity => self.equity(raw.trim_matches('"')),
            Ty::Label => {
                let name = raw.trim_matches('"');
                self.labels.get(name).map(Value::Label).ok_or_else(|| format!("`{}` is not a label of the dataset", name))
            }
            Ty::Timestamp => time::parse_timestamp(raw)
                .map(Value::Time)
                .ok_or_else(|| format!("`{}` is not a Timestamp (YYYY-MM-DD[THH:MM[:SS]])", raw)),
            Ty::Count => raw.parse().map(Value::Count).map_err(|_| format!("`{}` is not a Count", raw)),
            Ty::Duration => match crate::syntax::parse_lit(raw) {
                Ok(Lit::Duration(d)) => Ok(Value::Dur(Box::new(d))),
                _ => Err(format!("`{}` is not a Duration (such as 20d, 3mo or 1y)", raw)),
            },
            Ty::Quantity(_) => match crate::syntax::parse_lit(raw) {
                Ok(l @ (Lit::Int(_) | Lit::Float(_))) => Ok(Value::Num(l_num(&l))),
                Ok(l @ (Lit::Quantity(..) | Lit::Money(..) | Lit::Price(..))) if crate::check::types::compat(ty, &l.ty()) => Ok(Value::Num(l_num(&l))),
                Ok(l) => Err(format!("`{}` is {}, not {}", raw, l.ty(), ty)),
                Err(_) => Err(format!("`{}` is not a {}", raw, ty)),
            },
            Ty::Decision | Ty::IntLit | Ty::StrLit | Ty::DimVar(_) => Err(format!("a {} cannot be given on the command line", ty)),
        }
    }

    /// Parse a command-line value for a body variable, whose type is not
    /// declared: an equity of the dataset, a timestamp, or a literal (a bare
    /// integer is a Count; write a quantity with a decimal point or a unit).
    pub fn parse_binding(&self, raw: &str) -> Result<Value, String> {
        let raw = raw.trim();
        if let Ok(v) = self.equity(raw) {
            return Ok(v);
        }
        if let Some(t) = time::parse_timestamp(raw) {
            return Ok(Value::Time(t));
        }
        match crate::syntax::parse_lit(raw) {
            Ok(Lit::Str(name) | Lit::Entity(name)) => self.equity(&name),
            Ok(Lit::Time(t)) => Ok(Value::Time(t)),
            Ok(Lit::Label(name)) => self.labels.get(&name).map(Value::Label).ok_or_else(|| format!("`{}` is not a label of the dataset", name)),
            Ok(Lit::Int(i)) => Ok(Value::Count(i)),
            Ok(Lit::Duration(d)) => Ok(Value::Dur(Box::new(d))),
            Ok(l) => Ok(Value::Num(l_num(&l))),
            Err(_) => Err(format!("`{}` is not an equity of the dataset, a timestamp or a literal", raw)),
        }
    }

    /// A security by id, or by the ticker it carries at the bundle date.
    fn equity(&self, name: &str) -> Result<Value, String> {
        if let Some(s) = self.symbols.get(name) {
            return Ok(Value::Equity(s));
        }
        if self.securities.is_empty() {
            return Err(format!("`{}` is not an equity of the dataset", name));
        }
        resolve_ticker(&self.securities, name, self.as_of.unwrap_or(0)).map(Value::Equity)
    }

    /// Why rule `rule_idx` did or did not fire at `t` (section 7): the first
    /// body literal with no solution. `inputs` supplies the rule's `+` head
    /// arguments, in signature order (empty for a decide rule).
    pub fn explain(&mut self, rule_idx: usize, t: i64, inputs: &[Value]) -> Result<Explanation, RunError> {
        self.explain_with(rule_idx, t, inputs, &[])
    }

    /// `explain` with body variables pre-bound: the explanation is then about
    /// the bindings that agree with them (one instrument, say) rather than
    /// about the union of every binding.
    /// A rule's instance at a bar as evaluation enters its body: the head's
    /// key and inputs bound, and the variables pre-bound (with their shown
    /// values). Only bars of the rule's time domain are evaluated.
    #[allow(clippy::type_complexity)]
    fn entry(&mut self, rule_idx: usize, t: i64, inputs: &[Value], bindings: &[(String, Value)]) -> Result<(Arc<CompiledRule>, Env, Vec<(String, String)>), RunError> {
        let rule = &self.prog.rules[rule_idx];
        let cr = self.compiled[rule_idx].clone();
        let rel = self.rel(&rule.head.name)?;
        let info = self.rels[rel].clone();
        // Only bars of the rule's time domain are ever evaluated (section 6);
        // a label between two bars would read a phantom bucket.
        let cal = self.prog.infos[rule_idx].cal.clone();
        let domain = self.domains.get(&cal).ok_or_else(|| RunError::Internal(format!("no time domain at {}", cal)))?;
        if !domain.contains(&t) && !cal.per_entity() {
            return Err(RunError::NotABar {
                t,
                cal: self.prog.cal_name(&cal),
                before: domain.range(..t).next_back().copied(),
                after: domain.range(t..).next().copied(),
            });
        }
        let mut env: Env = vec![None; cr.nslots];
        if let Term::Var(v, _) = &rule.head.terms[info.key_pos] {
            env[cr.slots[v]] = Some(Value::Time(t));
        }
        if inputs.len() != info.inputs.len() {
            return Err(RunError::Request(format!("rule {} takes {} inputs, {} given", cr.label, info.inputs.len(), inputs.len())));
        }
        for (pos, val) in info.inputs.iter().zip(inputs) {
            if let Term::Var(v, _) = &rule.head.terms[*pos] {
                env[cr.slots[v]] = Some(val.clone());
            }
        }
        let mut shown = Vec::with_capacity(bindings.len());
        for (var, val) in bindings {
            let Some(&slot) = cr.slots.get(var) else {
                let mut vars: Vec<&String> = cr.slots.keys().collect();
                vars.sort();
                return Err(RunError::Request(format!(
                    "rule {} has no variable `{}`; its variables are {}",
                    cr.label,
                    var,
                    vars.iter().map(|v| v.as_str()).collect::<Vec<_>>().join(", ")
                )));
            };
            if let Some(x) = &env[slot] {
                if x != val {
                    return Err(RunError::Request(format!(
                        "`{}` is already {} in rule {} and cannot also be {}",
                        var,
                        self.show(x),
                        cr.label,
                        self.show(val)
                    )));
                }
            }
            env[slot] = Some(val.clone());
            shown.push((var.clone(), self.show(val)));
        }
        Ok((cr, env, shown))
    }

    /// Every solution of a rule's body at a bar, its variables by name, with
    /// the instances left stuck on a partial operation (a query's rows,
    /// V-8.3).
    #[allow(clippy::type_complexity)]
    pub fn solutions(&mut self, rule_idx: usize, t: i64, bindings: &[(String, Value)]) -> Result<(Vec<Vec<(String, Value)>>, Vec<RunError>), RunError> {
        let (cr, env, _) = self.entry(rule_idx, t, &[], bindings)?;
        let order = self.plan_order(rule_idx);
        let body = &self.prog.rules[rule_idx].body;
        let (sols, stuck) = self.solve_kleene(&cr, body, &order, vec![env], Some(rule_idx))?;
        let mut names: Vec<(&String, usize)> = cr.slots.iter().map(|(n, &s)| (n, s)).collect();
        names.sort();
        let rows = sols
            .iter()
            .map(|e| names.iter().filter_map(|(n, s)| e[*s].as_ref().map(|v| ((*n).clone(), v.clone()))).collect())
            .collect();
        Ok((rows, stuck.into_iter().map(|s| s.error).collect()))
    }

    /// Evaluate in every rule's written order rather than the plan's.
    pub fn set_written_order(&mut self, on: bool) {
        self.written_order = on;
    }

    /// The kernel's calendars, finer first and the decision calendar last.
    pub fn calendars(&self) -> Vec<Cal> {
        bind::calendars(self).into_iter().map(|(c, _)| c).collect()
    }

    pub fn explain_with(&mut self, rule_idx: usize, t: i64, inputs: &[Value], bindings: &[(String, Value)]) -> Result<Explanation, RunError> {
        let (cr, env, shown) = self.entry(rule_idx, t, inputs, bindings)?;
        let rule = &self.prog.rules[rule_idx];
        // Literal by literal in the written order, under Kleene conjunction
        // (`solve_kleene`): the literal reported is the one at which the last
        // instance was excluded, stuck instances included; an instance stuck
        // to the end is the halt the run would have met.
        let mut envs = vec![env];
        let mut stuck: Vec<eval::Stuck> = Vec::new();
        let order = self.plan_order(rule_idx);
        for &i in order.iter() {
            let lit = &rule.body[i];
            let before = envs.len() + stuck.len();
            let entering: Option<Env> = envs.first().cloned().or_else(|| stuck.first().map(|s| s.env.clone()));
            let (next, still) = self.solve_kleene_from(&cr, &rule.body, &[i], envs, stuck, None)?;
            if next.is_empty() && still.is_empty() && before > 0 {
                let shown_lit = self.source.rules.get(rule_idx).and_then(|r| r.body.get(i)).unwrap_or(lit);
                let mut at_failure: Vec<(String, String)> = entering
                    .map(|e| {
                        cr.slots
                            .iter()
                            .filter_map(|(name, &slot)| e.get(slot).and_then(|v| v.as_ref()).map(|v| (name.clone(), self.show(v))))
                            .collect()
                    })
                    .unwrap_or_default();
                at_failure.sort();
                return Ok(Explanation {
                    rule: cr.label.clone(),
                    t,
                    bindings: shown,
                    solutions: 0,
                    failed_at: Some((i, shown_lit.describe())),
                    solution: Vec::new(),
                    at_failure,
                });
            }
            envs = next;
            stuck = still;
        }
        if envs.is_empty() {
            if let Some(s) = stuck.into_iter().next() {
                return Err(s.error);
            }
        }
        let mut solution: Vec<(String, String)> = cr.slots.iter().filter_map(|(name, &slot)| envs[0][slot].as_ref().map(|v| (name.clone(), self.show(v)))).collect();
        solution.sort();
        Ok(Explanation {
            rule: cr.label.clone(),
            t,
            bindings: shown,
            solutions: envs.len(),
            failed_at: None,
            solution,
            at_failure: Vec::new(),
        })
    }
}

/// Whether any `lag` in `unit`'s rules takes parameter `name` as its length.
fn lag_uses_param(prog: &Program, unit: &str, name: &str) -> bool {
    fn lit(l: &Literal, name: &str) -> bool {
        match l {
            Literal::Builtin(Builtin::Lag { n: Expr::Param(p, _), .. }, _) => p == name,
            Literal::Agg { conj, .. } => conj.iter().any(|c| lit(c, name)),
            Literal::Case { branches, .. } => branches.iter().any(|b| b.guard.iter().any(|g| lit(g, name))),
            _ => false,
        }
    }
    prog.rules.iter().filter(|r| r.unit == unit).any(|r| r.body.iter().any(|l| lit(l, name)))
}

fn l_num(l: &Lit) -> f64 {
    match l {
        Lit::Int(i) => *i as f64,
        Lit::Float(x) | Lit::Quantity(x, _) | Lit::Money(x, _) | Lit::Price(x, _) => *x,
        Lit::Time(t) => *t as f64,
        Lit::Duration(_) | Lit::Str(_) | Lit::Entity(_) | Lit::Label(_) => f64::NAN,
    }
}

/// The magnitude a literal is ranged by: its number, or a duration's
/// approximate length in days; an entity has none.
fn lit_magnitude(l: &Lit) -> Option<f64> {
    match l {
        Lit::Duration(d) => Some(d.approx_days()),
        Lit::Str(_) | Lit::Entity(_) | Lit::Label(_) => None,
        _ => Some(l_num(l)),
    }
}

fn shares_column(sig: &Signature) -> Option<usize> {
    sig.args
        .iter()
        .position(|a| a.mode == Mode::Out && matches!(&a.ty, Ty::Quantity(d) if d.c2 == 0 && d.s2 == 2 && d.t2 == 0))
}

fn price_column(sig: &Signature) -> Option<usize> {
    sig.args
        .iter()
        .position(|a| a.mode == Mode::Out && matches!(&a.ty, Ty::Quantity(d) if d.c2 == 2 && d.s2 == -2 && d.t2 == 0))
}

/// Why an observation's `where V = "S"` names no instrument (ERRATA E-191):
/// no id of the binding and, with a security table, no security carrying
/// the ticker at the bundle date `as_of`. A ticker whose carriers all gave
/// it up before that date (a name delisted, a ticker changed) names them,
/// the latest first, and the ways to observe it: by its id, or with the
/// bundle date moved, which moves every ticker literal of the run.
fn unobserved_why(dataset: &bind::Bound, v: &str, s: &str, as_of: Option<i64>) -> String {
    if dataset.securities.is_empty() {
        return format!("`{}` is no instrument of the binding, so its ledger holds no row", s);
    }
    let mut carried: Vec<(&str, i64)> = dataset.securities.iter().filter(|c| c.ticker == s).filter_map(|c| Some((dataset.symbols.name(c.id), c.to?))).collect();
    if carried.is_empty() {
        return format!("`{}` is no id of the binding and no ticker of the bundle, so its ledger holds no row", s);
    }
    carried.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    carried.dedup();
    let mut by: Vec<String> = carried.iter().take(3).map(|(id, to)| format!("{} before {}", id, time::format_timestamp(*to))).collect();
    if carried.len() > 3 {
        by.push(format!("and {} more", carried.len() - 3));
    }
    format!(
        "`{}` is no id of the binding, and no security carries that ticker at the bundle date {} (it was carried by {}), so its ledger holds no row: observe it by its id (`where {} = \"{}\"`), or run with `--as-of` a date it was carried (which moves every ticker literal of the run)",
        s,
        time::format_timestamp(as_of.unwrap_or(0)),
        by.join(", "),
        v,
        carried[0].0
    )
}

pub(crate) fn lit_value(l: &Lit, symbols: &mut Symbols, labels: &mut Symbols, equities: &HashMap<String, Sym>) -> Value {
    match l {
        Lit::Int(i) => Value::Count(*i),
        Lit::Float(x) | Lit::Quantity(x, _) | Lit::Money(x, _) | Lit::Price(x, _) => Value::Num(*x),
        Lit::Duration(d) => Value::Dur(Box::new(*d)),
        Lit::Time(t) => Value::Time(*t),
        // A ticker literal is what `Kernel::build` resolved it to (a rule's,
        // a parameter's, an observation's, E-191); one it did not see (an
        // unchecked program, a query's) reads as its own id.
        Lit::Str(s) | Lit::Entity(s) => Value::Equity(equities.get(s).copied().unwrap_or_else(|| symbols.intern(s))),
        Lit::Label(s) => Value::Label(labels.intern(s)),
    }
}

pub(crate) fn for_each_lit(rule: &Rule, f: &mut dyn FnMut(&Lit)) {
    fn term(t: &Term, f: &mut dyn FnMut(&Lit)) {
        match t {
            Term::Lit(l, _) => f(l),
            Term::Ctor(_, subs, _) => subs.iter().for_each(|s| term(s, f)),
            _ => {}
        }
    }
    fn expr(e: &Expr, f: &mut dyn FnMut(&Lit)) {
        match e {
            Expr::Lit(l, _) => f(l),
            Expr::Neg(x, _) => expr(x, f),
            Expr::Bin(_, a, b, _) => {
                expr(a, f);
                expr(b, f);
            }
            Expr::Call(_, args, _) => args.iter().for_each(|a| expr(a, f)),
            _ => {}
        }
    }
    fn lit(l: &Literal, f: &mut dyn FnMut(&Lit)) {
        match l {
            Literal::Atom(a) | Literal::Neg(a) => a.terms.iter().for_each(|t| term(t, f)),
            Literal::Builtin(b, _) => match b {
                Builtin::Prev { t, t1 } => {
                    term(t, f);
                    term(t1, f);
                }
                Builtin::Lag { t, n, t1 } => {
                    term(t, f);
                    expr(n, f);
                    term(t1, f);
                }
                Builtin::MonthStart { t } | Builtin::DayStart { t } => term(t, f),
                Builtin::SessionOf { a, t, s } => {
                    term(a, f);
                    term(t, f);
                    term(s, f);
                }
            },
            Literal::Window { dur, min, lo, .. } => {
                expr(dur, f);
                expr(min, f);
                if let Some(lo) = lo {
                    expr(lo, f);
                }
            }
            Literal::Cmp { lhs, rhs, .. } => {
                expr(lhs, f);
                expr(rhs, f);
            }
            Literal::Assign { expr: e, .. } => expr(e, f),
            Literal::Agg { args, conj, .. } => {
                args.iter().for_each(|a| expr(a, f));
                conj.iter().for_each(|c| lit(c, f));
            }
            Literal::Top { n, atom, .. } => {
                if let Some(n) = n {
                    expr(n, f);
                }
                atom.terms.iter().for_each(|t| term(t, f));
            }
            Literal::AsOf { atom, at, .. } => {
                atom.terms.iter().for_each(|t| term(t, f));
                term(at, f);
            }
            Literal::Case { branches, otherwise, .. } => {
                for b in branches {
                    b.guard.iter().for_each(|c| lit(c, f));
                    expr(&b.value, f);
                }
                if let Some(e) = otherwise {
                    expr(e, f);
                }
            }
        }
    }
    rule.head.terms.iter().for_each(|t| term(t, f));
    rule.body.iter().for_each(|l| lit(l, f));
}

fn collect_vars(rule: &Rule, f: &mut dyn FnMut(&str)) {
    fn term(t: &Term, f: &mut dyn FnMut(&str)) {
        match t {
            Term::Var(v, _) => f(v),
            Term::Ctor(_, subs, _) => subs.iter().for_each(|s| term(s, f)),
            _ => {}
        }
    }
    fn expr(e: &Expr, f: &mut dyn FnMut(&str)) {
        let mut vs = Vec::new();
        e.vars(&mut vs);
        for (v, _) in vs {
            f(&v);
        }
    }
    fn lit(l: &Literal, f: &mut dyn FnMut(&str)) {
        match l {
            Literal::Atom(a) | Literal::Neg(a) => a.terms.iter().for_each(|t| term(t, f)),
            Literal::Builtin(b, _) => match b {
                Builtin::Prev { t, t1 } => {
                    term(t, f);
                    term(t1, f);
                }
                Builtin::Lag { t, n, t1 } => {
                    term(t, f);
                    expr(n, f);
                    term(t1, f);
                }
                Builtin::MonthStart { t } | Builtin::DayStart { t } => term(t, f),
                Builtin::SessionOf { a, t, s } => {
                    term(a, f);
                    term(t, f);
                    term(s, f);
                }
            },
            Literal::Window { var, base, dur, min, lo, .. } => {
                term(var, f);
                term(base, f);
                expr(dur, f);
                expr(min, f);
                if let Some(lo) = lo {
                    expr(lo, f);
                }
            }
            Literal::Cmp { lhs, rhs, .. } => {
                expr(lhs, f);
                expr(rhs, f);
            }
            Literal::Assign { var, expr: e, .. } => {
                f(var);
                expr(e, f);
            }
            Literal::Agg { var, args, conj, .. } => {
                f(var);
                args.iter().for_each(|a| expr(a, f));
                conj.iter().for_each(|c| lit(c, f));
            }
            Literal::Top { n, atom, by, rank, .. } => {
                if let Some(n) = n {
                    expr(n, f);
                }
                atom.terms.iter().for_each(|t| term(t, f));
                if let Some(by) = by {
                    by.iter().for_each(|(k, _, _)| f(k));
                }
                if let Some((k, _, _)) = rank {
                    f(k);
                }
            }
            Literal::AsOf { atom, at, .. } => {
                atom.terms.iter().for_each(|t| term(t, f));
                term(at, f);
            }
            Literal::Case { var, branches, otherwise, .. } => {
                f(var);
                for b in branches {
                    b.guard.iter().for_each(|c| lit(c, f));
                    expr(&b.value, f);
                }
                if let Some(e) = otherwise {
                    expr(e, f);
                }
            }
        }
    }
    rule.head.terms.iter().for_each(|t| term(t, f));
    rule.body.iter().for_each(|l| lit(l, f));
}

/// A live run's deadline when none is given (K-6.3): one bar of its
/// decision calendar (a day for a civil calendar or a session).
pub fn deadline_of(prog: &Program) -> i64 {
    match (&prog.decision_cal, prog.base.nanos()) {
        (Cal::Base, Some(n)) => n,
        (Cal::Minutes(m), _) => *m as i64 * time::MIN,
        (Cal::Weeks(w), _) => *w as i64 * 7 * time::DAY,
        (Cal::Months(m), _) => *m as i64 * 30 * time::DAY,
        (Cal::Years(y), _) => *y as i64 * 365 * time::DAY,
        _ => time::DAY,
    }
}

/// The clock a live run measures its lag against (K-6.3): the data layer's,
/// the wall clock unless a test shares another.
#[derive(Clone)]
pub struct LiveClock(pub Arc<dyn Fn() -> i64 + Send + Sync>);

impl LiveClock {
    pub fn wall() -> LiveClock {
        LiveClock(Arc::new(|| {
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
        }))
    }

    pub fn now(&self) -> i64 {
        (self.0)()
    }
}

impl std::fmt::Debug for LiveClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LiveClock")
    }
}

/// The executor mode of a run (K-6.2): the stream it reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum RunMode {
    /// The data layer's replay of what it holds (D-5.5).
    #[default]
    ReplaySim,
    /// A live session's stream (D-5.2 live), recorded as it is read.
    LiveSim { session: String },
    /// The executor is a broker's (K-6.4, `live::BrokerExecutor`): over a
    /// live session's stream, or with none over the stream a replay-sim run
    /// would read (a recorded run's with `replay_of`), a rehearsal against
    /// recorded data (ERRATA E-82). Its deployment document is required.
    LiveBroker { session: Option<String> },
}

impl RunMode {
    /// The mode's name (A-5), part of a run's identity (A-4.1).
    pub fn name(&self) -> &'static str {
        match self {
            RunMode::ReplaySim => "replay-sim",
            RunMode::LiveSim { .. } => "live-sim",
            RunMode::LiveBroker { .. } => "live-broker",
        }
    }

    /// The live session the run reads, if any.
    pub fn session(&self) -> Option<&str> {
        match self {
            RunMode::LiveSim { session } => Some(session),
            RunMode::LiveBroker { session } => session.as_deref(),
            RunMode::ReplaySim => None,
        }
    }
}

/// How a run reads its stream (K-4.2, K-4.7): where it stops, whether it
/// takes checkpoints, and the checkpoint it resumes from.
#[derive(Clone, Debug, Default)]
pub struct Replay {
    /// The executor mode (K-6.2).
    pub mode: RunMode,
    /// A live-sim run whose recorded stream this run replays (D-5.5): its
    /// session's versions with the barriers that run's stream emitted.
    pub replay_of: Option<String>,
    /// Replay at the data layer's clock's pace (`--paced`, D-5.5).
    pub paced: bool,
    /// The clock a live run measures its lag against (the wall clock when
    /// none).
    pub clock: Option<LiveClock>,
    /// How long after its barrier a decision bar may be evaluated (K-6.3);
    /// one bar of the decision calendar when none.
    pub deadline: Option<i64>,
    /// Stop after the event with this seq (a truncated stream, G5).
    pub to_seq: Option<u64>,
    /// Stop after the decision at this bar: what the data received by its
    /// barrier decides (the stream truncated at that barrier's seq).
    pub horizon: Option<i64>,
    /// Stop after the last decision barrier whose instant is at or before
    /// this receipt time (`holdout after TIME`, Q-2.3): the run reads
    /// nothing received after it.
    pub received_by: Option<i64>,
    pub checkpoint_every: Option<CheckpointEvery>,
    pub from: Option<Checkpoint>,
    /// Record the windowed groups' summaries (the `summary` state table).
    pub record_summaries: bool,
    /// Evict the memo at every bar however small (tests that prove eviction
    /// changes nothing).
    pub force_memo_eviction: bool,
    /// Stream and keep the relations nothing in the run reads (tests that
    /// prove the stream projection changes nothing).
    pub keep_unread: bool,
    /// The relations a command reads after the run and names before it
    /// (`abt run --ledger`, the relation of an `abt query` form or of `abt
    /// table --rel`): a listing among them is kept as every run kept it
    /// before E-141 (`Kernel::keep_read_after`).
    pub read_after: Vec<String>,
    /// A command reads the kernel after the run by names it learns only
    /// then: the kernel service's queries, `abt query`'s coverage (every
    /// relation) and `--tables` (every derived relation's extension).
    /// Delivery then leaves no stored relation out of the stream (ERRATA
    /// E-158), as it leaves none when `read_after` names any.
    pub read_after_any: bool,
    /// Write the run's outputs through the data layer at every checkpoint
    /// (the rows the run gained since the last) and when it ends or halts
    /// (K-7.1).
    pub write_outputs: bool,
    /// π, the plan step that asked for the run (Q-2.5): part of its id.
    pub plan_step: Option<serde_json::Value>,
    /// The deployment document of a live run (K-6.5): required in
    /// `live-broker`, its kill switch read in `live-sim` too. Outside the
    /// run's id; its hash is logged with the run.
    pub deployment: Option<crate::live::Deployment>,
    /// The run's kill switch (K-6.5): what a control request, or the
    /// deployment's file, sets; checked at every decision barrier.
    pub control: Option<crate::live::LiveControl>,
    /// Read the stream to its end and keep every tuple of it, whatever the
    /// run's window and the history it keeps (tests that prove the window's
    /// bounds change nothing, ERRATA E-183). Outside the run's id.
    pub whole_stream: bool,
    /// Take the reach of every relation of the stream this many
    /// nanoseconds short, no later than the window's first decision bar,
    /// in a run that keeps only its window (the tests that the run halts
    /// on a read behind what it kept, and that a plan makes it again
    /// whole, E-183).
    pub shorten_reach: Option<i64>,
    /// The halt of the run asked to keep only its window that this run,
    /// made again with its whole history under the same id, follows (`abt
    /// run`, ERRATA E-180, E-184): the result's `made_whole`, a row of the
    /// run's report. Outside the run's id.
    pub made_whole: Option<String>,
}

/// The fold over a data service (K-4.1, K-4.2): Bind, the calendars put
/// under the run's namespace, the subscription, and every event folded with
/// `exec`; returns the run and the kernel at the end of the stream, and
/// hands each checkpoint taken to `on_checkpoint`.
pub fn replay<'p>(
    prog: &'p Program,
    lowered: Option<&'p crate::lower::Lowered>,
    client: &DataClient,
    cfg: ExecConfig,
    exec: &mut dyn Executor,
    opts: &Replay,
    on_checkpoint: &mut dyn FnMut(Checkpoint),
) -> Result<(RunResult, Kernel<'p>), RunError> {
    replay_observed(prog, lowered, client, cfg, exec, opts, on_checkpoint, &mut |_, _, _| Ok(Next::Continue))
}

/// What a run reports as it goes (the kernel service's progress frames and
/// its queries between barriers, K-7.3): its identity once it is bound,
/// then every decision barrier it closes.
#[derive(Clone, Debug)]
pub enum Progress {
    Started { run_id: String },
    Barrier { t: i64 },
}

/// What the run does after a progress report: go on, or take a checkpoint
/// at the end of the current decision bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Next {
    Continue,
    Checkpoint,
}

/// What a run of the program would read now, without a run (P-3.4's `show
/// binding`, E-59): the binding, its relations' versions, and the decision
/// calendar's bars, the sample a plan places its hold-out and its
/// walk-forward folds in (Q-2.3). With `received_by`, the first decision
/// bar whose barrier closes after that receipt time (`embargo_from`, where
/// a `holdout after TIME` begins; E-97), null when none does.
pub fn sample(prog: &Program, client: &DataClient, cfg: &ExecConfig, received_by: Option<i64>) -> Result<serde_json::Value, RunError> {
    let bound = bind::bind_at(prog, client, &bind::point_of(prog, &cfg.param_overrides), None)?;
    let probe = Kernel::build(prog, &bound, cfg.clone())?;
    let labels: Vec<i64> = bind::calendars(&probe).pop().map(|(_, l)| l).unwrap_or_default();
    let embargo_from = received_by.and_then(|rb| labels.iter().copied().find(|&l| bind::barrier_at(prog, l) > rb));
    let relations: Vec<serde_json::Value> = bound
        .binding
        .pairs
        .clone()
        .unwrap_or_default()
        .into_iter()
        .map(|p| serde_json::json!({"relation": p.relation, "version": p.version}))
        .collect();
    Ok(serde_json::json!({
        "program_hash": crate::compiler::normalise(prog).hash,
        "binding": bound.binding.id,
        "relations": relations,
        "calendar": prog.cal_name(&prog.decision_cal),
        "bars": labels.len(),
        "first": labels.first(),
        "last": labels.last(),
        "embargo_from": embargo_from,
    }))
}

/// `replay`, handing `on_progress` the kernel and the run so far when the
/// run is bound and after every decision barrier; an error it returns halts
/// the run there.
#[allow(clippy::too_many_arguments)]
pub fn replay_observed<'p>(
    prog: &'p Program,
    lowered: Option<&'p crate::lower::Lowered>,
    client: &DataClient,
    mut cfg: ExecConfig,
    exec: &mut dyn Executor,
    opts: &Replay,
    on_checkpoint: &mut dyn FnMut(Checkpoint),
    on_progress: &mut dyn FnMut(Progress, &mut Kernel<'p>, &RunResult) -> Result<Next, RunError>,
) -> Result<(RunResult, Kernel<'p>), RunError> {
    // The versions a live run binds first are its session's, and a replay's
    // those of the session its recording read (A-D56).
    let preferred: Option<String> = match (&opts.replay_of, opts.mode.session()) {
        (Some(run), _) => bind::recorded_session(client, run)?,
        (None, Some(s)) => Some(s.to_string()),
        (None, None) => None,
    };
    let binding = std::time::Instant::now();
    let mut bound = bind::bind_at(prog, client, &bind::point_of(prog, &cfg.param_overrides), preferred.as_deref())?;
    let bind_secs = binding.elapsed().as_secs_f64();
    // A live-sim run's bars are its session's plan, which its data does not
    // hold yet; a replay of one reads the bars its stream recorded (K-6.2,
    // D-5.5). The data layer would answer a pushed aggregate at the bucket's
    // end, not at the instant a live barrier was emitted: both evaluate
    // every aggregate (E-69).
    let mut recorded = None;
    // A recorded run is replayed by a replay-sim run, or rehearsed by a
    // broker's run without a session (E-82).
    if opts.replay_of.is_some() && !matches!(opts.mode, RunMode::ReplaySim | RunMode::LiveBroker { session: None }) {
        return Err(RunError::Config("a replay of a recorded run is a replay-sim run, or a live-broker rehearsal without a session".into()));
    }
    if matches!(opts.mode, RunMode::LiveBroker { .. }) && opts.deployment.is_none() {
        return Err(RunError::Config("a live-broker run takes its deployment document (K-6.5)".into()));
    }
    if let Some(session) = opts.mode.session() {
        if opts.horizon.is_some() || opts.received_by.is_some() || opts.to_seq.is_some() || opts.from.is_some() {
            return Err(RunError::Config(format!(
                "a {} run reads its session from now on: no horizon, truncation or resumption",
                opts.mode.name()
            )));
        }
        bound.base_bars = bind::session_bars(client, session)?;
        cfg.session_levels = cfg.pushdown && cfg.deliver;
        cfg.pushdown = false;
        cfg.deliver = false;
    }
    if let Some(run) = &opts.replay_of {
        let (clock, bars) = bind::recorded_clock(client, run)?;
        bound.base_bars = bars;
        recorded = Some(clock);
        cfg.session_levels = cfg.pushdown && cfg.deliver;
        cfg.pushdown = false;
        cfg.deliver = false;
    }
    // The preconditions, before the first barrier (K-3.2), on a thread of
    // their own while this one builds the kernel and asks the pushed
    // aggregates of the data layer, which answers each request on a thread
    // (ERRATA E-168). Both end before the stream opens, and a refusal is the
    // run's error whatever the other thread met, as when they ran in turn.
    let check_cfg = cfg.clone();
    let checked_bound = &bound;
    // Whether the run's window bounds what it reads (ERRATA E-183): a
    // replay of the store's stream, not a live session's, a recording's or
    // one a request truncated at a seq. A function of the run's identity:
    // every such run stops at its window's last decision bar. What it
    // keeps of the stream before its window opens follows the history it
    // was asked to keep: a run that keeps only its window
    // (`ExecConfig::trim_stores`) keeps there what the window can reach,
    // and the run that keeps its history (`--history all`) receives and
    // keeps every tuple, so that no read of it is behind anything.
    let bounded = !opts.whole_stream && opts.mode.session().is_none() && opts.replay_of.is_none() && opts.to_seq.is_none();
    let keeps_reach = bounded && cfg.trim_stores;
    let (checked, prepared) = std::thread::scope(|s| {
        let checks = s.spawn(move || {
            let checking = std::time::Instant::now();
            let mut contract = crate::contract::contract(prog);
            let pre_warnings = crate::contract::check::preconditions(&mut contract, prog, checked_bound, client, &check_cfg)?;
            let periods = report_periods(prog, checked_bound, client)?;
            Ok::<_, RunError>((contract, pre_warnings, periods, checking.elapsed().as_secs_f64()))
        });
        let prepared = (|| -> Result<_, RunError> {
            // A truncated stream resolves ticker literals where it ends.
            let building = std::time::Instant::now();
            let mut probe = Kernel::build(lowered.map(|l| l.program_for(prog)).unwrap_or(prog), &bound, cfg.clone())?;
            if opts.keep_unread {
                probe.keep_unread_relations();
            }
            probe.keep_read_after(&opts.read_after);
            let mut build_secs = building.elapsed().as_secs_f64();
            let identity = Identity {
                program_hash: crate::compiler::normalise(prog).hash,
                binding_id: bound.binding.id.clone().unwrap_or_default(),
                mode: opts.mode.name().into(),
                run_id: String::new(),
                // Through a JSON value: a field that is infinite (no leverage
                // limit) is null there, and canonical JSON has no infinity.
                config: abt_wire::Hash::of(
                    abt_wire::to_canonical_json(&serde_json::to_value(&cfg).map_err(|e| RunError::Internal(e.to_string()))?)
                        .map_err(|e| RunError::Internal(e.to_string()))?
                        .as_bytes(),
                )
                .hex(),
                deployment: opts.deployment.as_ref().map(|d| d.hash()),
            };
            let run = bind::run_id(
                &identity.program_hash,
                &identity.binding_id,
                &bind::plan_step(
                    opts.plan_step.as_ref(),
                    &cfg,
                    opts.to_seq,
                    opts.horizon,
                    opts.received_by,
                    opts.mode.session(),
                    opts.replay_of.as_deref(),
                ),
                &identity.mode,
            );
            let identity = Identity { run_id: run.clone(), ..identity };
            let specifying = std::time::Instant::now();
            let (mut spec, cal_of) = bind::stream_spec(&probe, &bound, client, &run)?;
            let spec_secs = specifying.elapsed().as_secs_f64();
            if let Some(session) = opts.mode.session() {
                spec.clock = abt_wire::generated::abt::wire::ClockSource::Live;
                spec.session = Some(session.to_string());
            }
            if let Some(clock) = recorded {
                bind::with_recorded_clock(&mut spec, clock);
            }
            let mut to_seq = opts.to_seq;
            let mut end_label: Option<i64> = None;
            // The decision barrier a hold-out or a horizon cuts the stream
            // at, when this run finds the cut itself.
            let mut cut_label: Option<i64> = None;
            if opts.horizon.is_some() || opts.received_by.is_some() || opts.to_seq.is_some() {
                // A cut the caller gives is a seq of this stream, which a
                // delivered answer would move: such a run reads every answer
                // as a table (E-157). A cut this run finds is a decision
                // barrier, and the barrier has a seq in the stream that
                // carries the answers too: found again there once the
                // answers are in (08-levels, L-7.2; ERRATA E-224).
                if opts.to_seq.is_some() {
                    cfg.deliver = false;
                }
                let dcal = prog.decision_cal.to_string();
                let index = client.stream_index(spec.clone())?;
                let mut cut = |at: Option<&bind::IndexRow>| {
                    let seq = at.map(|r| r.seq).unwrap_or(0);
                    to_seq = Some(to_seq.map_or(seq, |s| s.min(seq)));
                };
                if let Some(h) = opts.horizon {
                    cut(index.iter().rfind(|r| r.calendar == dcal && r.label <= h));
                }
                // `holdout after TIME`: the last decision barrier whose instant is
                // at or before the receipt time, so nothing received after it is
                // read (Q-2.3, E-97).
                if let Some(rb) = opts.received_by {
                    cut(index.iter().rfind(|r| r.calendar == dcal && r.at <= rb));
                }
                end_label = index.iter().filter(|r| to_seq.is_none_or(|s| r.seq <= s)).map(|r| r.label).max();
                if opts.to_seq.is_none() {
                    cut_label = to_seq.and_then(|s| index.iter().find(|r| r.calendar == dcal && r.seq == s)).map(|r| r.label);
                }
            }
            drop(probe);
            if let Some(end) = end_label.or(opts.horizon) {
                cfg.as_of = Some(cfg.as_of.or(bound.bundle_date()).map_or(end, |a| a.min(end)));
            }
            let building = std::time::Instant::now();
            let mut kernel = match lowered {
                Some(l) => Kernel::bound_planned(prog, l, &bound, cfg.clone())?,
                None => Kernel::bound(prog, &bound, cfg.clone())?,
            };
            if opts.keep_unread {
                kernel.keep_unread_relations();
            }
            kernel.keep_read_after(&opts.read_after);
            kernel.data_ids = outputs::instrument_ids(&kernel, &bound);
            kernel.identity = identity;
            build_secs += building.elapsed().as_secs_f64();
            // A literal the data layer does not answer is evaluated here: the run
            // says so (E-47). What the executor reads by name stays in the stream
            // when delivery leaves its other readers without it (E-158). A command
            // that reads the kernel after the run may read a relation by name or
            // derive one again from inputs only a delivered literal read during it,
            // so a run with one keeps every relation, as a run that keeps every
            // relation does.
            let pushing = std::time::Instant::now();
            // A relation the executor reads through the accessors alone is
            // read from its level where one is delivered (E-222), unless a
            // command reads the kernel after the run.
            let (keep, bars): (Vec<String>, Vec<String>) = if opts.keep_unread || opts.read_after_any || !opts.read_after.is_empty() {
                (prog.relations.keys().cloned().collect(), Vec::new())
            } else {
                (exec.reads_stores(&kernel), exec.reads_bars(&kernel))
            };
            let carried = |s: &abt_wire::generated::abt::wire::StreamSpec| -> BTreeSet<String> { s.relations.iter().flatten().chain(s.counted.iter().flatten()).map(|v| v.relation.clone()).collect() };
            let before = carried(&spec);
            // A session's run reads the levels its stream makes, a replay
            // of its recording those that stream made (08-levels, L-10).
            let session_levels = match (opts.mode.session(), &opts.replay_of) {
                (Some(_), _) => Some(bind::SessionLevels::Live(run.clone())),
                (None, Some(recorded)) => Some(bind::SessionLevels::Recorded(recorded.clone())),
                _ => None,
            };
            for message in bind::push_down(&mut kernel, &bound, client, &mut spec, &keep, &bars, session_levels.as_ref())? {
                kernel.run_warnings.push(RunWarning { bias: "pushdown".into(), message });
            }
            // The cut barrier's seq in the stream the run reads: the answers
            // it now carries are merged before their labels' barriers, so the
            // barrier is the same one, later in the order by the answers
            // before it. The events at or before it are those the run
            // without delivery reads to its cut, and the answers of the
            // labels it reads (E-224).
            if let Some(label) = cut_label.filter(|_| carried(&spec) != before) {
                let dcal = prog.decision_cal.to_string();
                let index = client.stream_index(spec.clone())?;
                let at = index
                    .iter()
                    .find(|r| r.calendar == dcal && r.label == label)
                    .ok_or_else(|| RunError::Internal(format!("the stream with its answers has no barrier of `{}` at {}", dcal, time::format_timestamp(label))))?;
                to_seq = Some(at.seq);
            }
            // Before its window opens a run that keeps only its window
            // keeps what the window can reach: the earliest key of each
            // relation, from the program, the binding's calendars and the
            // window's start.
            if let Some(start) = cfg.start.filter(|_| keeps_reach) {
                let mut floors = kernel.window_floors(start, &exec.reads_stores(&kernel));
                if let Some(short) = opts.shorten_reach {
                    // Short of what the window reaches back to, never into
                    // the window: its first decision bar is kept.
                    let first = kernel.schedule.get(&prog.decision_cal).and_then(|d| d.range(start..).next().copied());
                    for (rel, f) in floors.iter_mut().enumerate() {
                        if *f != reach::WHOLE && kernel.is_primitive(rel) {
                            *f = f.saturating_add(short).min(first.unwrap_or(i64::MAX)).max(*f);
                        }
                    }
                }
                kernel.floors = floors;
            }
            Ok((kernel, spec, cal_of, to_seq, run, build_secs, spec_secs, pushing.elapsed().as_secs_f64()))
        })();
        let checked = checks.join().unwrap_or_else(|_| Err(RunError::Internal("the thread of the preconditions panicked".into())));
        (checked, prepared)
    });
    let (contract, pre_warnings, periods, check_secs) = checked?;
    let (mut kernel, spec, cal_of, to_seq, run, build_secs, spec_secs, push_secs) = prepared?;
    kernel.stats.bind_secs += bind_secs;
    kernel.stats.check_secs += check_secs;
    kernel.stats.build_secs += build_secs;
    kernel.stats.spec_secs += spec_secs;
    kernel.stats.push_secs += push_secs;
    kernel.run_warnings.extend(pre_warnings);
    let mut decoder = bind::Decoder::new(&kernel, &bound, cal_of);
    let mut fold = match &opts.from {
        Some(cp) => Fold::restore(kernel, exec, cp.clone())?,
        None => Fold::new(kernel, exec),
    }
    .with_contract(contract);
    // A run that writes outputs observes its relations at the barriers when
    // its stores are trimmed (`outputs::observe_bar`, E-126), whatever
    // their calendars (E-167).
    if fold.kernel.cfg.trim_stores && opts.write_outputs && !prog.observes.is_empty() {
        fold.observe_as_it_goes();
    }
    if let Some(e) = opts.checkpoint_every {
        fold = fold.with_checkpoints(e);
    }
    // The kill switch: the run's control, else the deployment's (K-6.5).
    if let Some(control) = opts.control.clone().or_else(|| opts.deployment.as_ref().map(crate::live::LiveControl::of)) {
        fold = fold.with_control(control);
    }
    if opts.mode.session().is_some() {
        fold = fold.with_live(fold::Live {
            clock: opts.clock.clone().unwrap_or_else(LiveClock::wall),
            deadline: opts.deadline.or(opts.deployment.as_ref().and_then(|d| d.deadline_base)).unwrap_or_else(|| deadline_of(prog)),
            fraction: 0.01,
        });
    }
    if opts.record_summaries {
        fold.kernel.record_summaries(true);
    }
    if opts.force_memo_eviction {
        fold.kernel.force_memo_eviction();
    }
    let from = opts.from.as_ref().map(|c| c.cursor).unwrap_or(1);
    let mut halt: Option<RunError> = None;
    // The window's last decision bar (ERRATA E-183): the last label of the
    // decision calendar's schedule at or before the run's `end`. Once the
    // fold has closed it the run reads nothing more: no later bar is
    // decided, filled or marked, and the executor settles what is left
    // from what that bar's barrier had delivered.
    let stop_at: Option<i64> = fold.kernel.cfg.end.filter(|_| bounded).and_then(|end| {
        let k = &fold.kernel;
        k.schedule
            .get(&prog.decision_cal)
            .and_then(|d| d.range(..=end).next_back().copied())
            .filter(|l| k.cfg.start.is_none_or(|s| *l >= s))
    });
    // How far the outputs are written: a resumed run writes its whole
    // history at its first write (rows already there are the same rows).
    let mut written = outputs::Written::default();
    {
        let (k, r) = fold.parts();
        on_progress(Progress::Started { run_id: run.clone() }, k, r)?;
        // A read behind the window's reach made there was the reader's.
        k.forgive_behind();
    }
    if to_seq.is_none_or(|t| t >= from) && !(stop_at.is_some() && fold.last_bar() == stop_at) {
        let opening = std::time::Instant::now();
        let mut sub = client.subscribe_paced(spec, from, to_seq, opts.paced)?;
        fold.kernel.stats.open_secs += opening.elapsed().as_secs_f64();
        let streaming = std::time::Instant::now();
        let mut stopped = false;
        'stream: loop {
            // The run's clock: blocked on the next batch (the data layer's
            // merge and the transport), then decoding it.
            let waiting = std::time::Instant::now();
            let Some(b) = sub.next_batch()? else { break };
            fold.kernel.stats.wait_secs += waiting.elapsed().as_secs_f64();
            let decoding = std::time::Instant::now();
            let events = decoder.events(&mut fold.kernel, &bound, &b)?;
            fold.kernel.stats.decode_secs += decoding.elapsed().as_secs_f64();
            // The batch's tuples on one clock: its time less the barriers
            // and checkpoints the fold clocked in it, and less what this
            // loop does with a checkpoint or a closed bar.
            let folding = std::time::Instant::now();
            let outside = fold.outside_secs();
            let mut aside = 0.0;
            for ev in events {
                let before = fold.last_bar();
                if let Err(e) = fold.step(ev.into()) {
                    halt = Some(e);
                    break 'stream;
                }
                if let Some(cp) = fold.take_checkpoint() {
                    let started = std::time::Instant::now();
                    // The outputs incrementally at every checkpoint (K-7.1),
                    // before the checkpoint: a run resumed from it finds them.
                    if opts.write_outputs {
                        let rows = outputs::growing(&run, prog, &fold.kernel.data_ids, &cp.result, written)
                            .and_then(|(t, upto)| outputs::write(client, t.into_iter().filter(|(_, b)| b.num_rows() > 0).collect()).map(|_| upto));
                        match rows {
                            Ok(upto) => written = upto,
                            Err(e) => {
                                halt = Some(e);
                                break 'stream;
                            }
                        }
                    }
                    on_checkpoint(cp);
                    aside += started.elapsed().as_secs_f64();
                }
                if let Some(t) = fold.last_bar().filter(|t| before != Some(*t)) {
                    let started = std::time::Instant::now();
                    let (k, r) = fold.parts();
                    match on_progress(Progress::Barrier { t }, k, r) {
                        Ok(Next::Continue) => {}
                        Ok(Next::Checkpoint) => fold.request_checkpoint(),
                        Err(e) => {
                            halt = Some(e);
                            break 'stream;
                        }
                    }
                    fold.kernel.forgive_behind();
                    aside += started.elapsed().as_secs_f64();
                    // The window's last decision bar is closed: the rest of
                    // the batch and of the stream is left unread.
                    if stop_at == Some(t) {
                        stopped = true;
                        break;
                    }
                }
            }
            fold.kernel.stats.insert_secs += (folding.elapsed().as_secs_f64() - (fold.outside_secs() - outside) - aside).max(0.0);
            if stopped {
                break;
            }
        }
        // Dropped here, at its end or at the window's: the subscription is
        // closed before the outputs are written.
        drop(sub);
        let s = &mut fold.kernel.stats;
        s.stream_secs += streaming.elapsed().as_secs_f64();
        let phases = s.wait_secs + s.decode_secs + s.insert_secs + s.fill_secs + s.decide_secs + s.exec_secs + s.inv_secs + s.observe_secs + s.warm_secs + s.trim_secs + s.evict_secs;
        s.loop_other_secs = (s.stream_secs - phases).max(0.0);
    }
    // The run's outputs, under its namespace (K-7.1): a halted run writes
    // what it has, and its halt is the error whether or not they could be.
    if let Some(e) = halt {
        if opts.write_outputs {
            let mut partial = fold.result().clone();
            partial.run_id = run.clone();
            partial.binding_id = bound.binding.id.clone().unwrap_or_default();
            partial.mode = opts.mode.name().to_string();
            partial.deployment_hash = opts.deployment.as_ref().map(|d| d.hash());
            partial.periods = periods;
            partial.made_whole = opts.made_whole.clone();
            let ids = fold.kernel.data_ids.clone();
            let put = outputs::tables(&run, prog, &bound, &ids, &fold.kernel.cfg, &partial, &format!("halted({})", e), written).and_then(|t| outputs::write(client, t));
            if let Err(w) = put {
                return Err(RunError::Internal(format!("{} (and the halted run's outputs could not be written: {})", e, w)));
            }
        }
        return Err(e);
    }
    let writing = std::time::Instant::now();
    // What a tuple received late after the last decision bar dropped, with
    // the stores trimmed: derived and observed again before the ledgers
    // are taken (E-181).
    fold.settle_late()?;
    let ledger_acc = fold.take_ledger_acc();
    let (mut result, mut kernel) = fold.finish()?;
    result.run_id = run.clone();
    result.binding_id = bound.binding.id.clone().unwrap_or_default();
    result.mode = opts.mode.name().to_string();
    result.deployment_hash = opts.deployment.as_ref().map(|d| d.hash());
    result.periods = periods;
    result.made_whole = opts.made_whole.clone();
    if !opts.write_outputs {
        if !prog.observes.is_empty() {
            result.contract.set(
                "post.ledgers",
                crate::contract::Status::NotApplicable {
                    why: "the run writes no outputs (a run over a data service writes them)".into(),
                },
            );
        }
        kernel.stats.write_secs += writing.elapsed().as_secs_f64();
        return Ok((result, kernel));
    }
    let ids = kernel.data_ids.clone();
    let (ledgers, notes) = match ledger_acc {
        Some(acc) => outputs::ledgers_from(&run, prog, &kernel, &ids, acc)?,
        None => outputs::ledgers(&run, prog, &mut kernel, &ids, &result)?,
    };
    result.warnings.extend(notes.into_iter().map(|message| RunWarning { bias: "observation".into(), message }));
    if !prog.observes.is_empty() {
        result.contract.set("post.ledgers", crate::contract::Status::Checked { times: ledgers.len() as u64 });
    }
    let mut tables = outputs::tables(&run, prog, &bound, &ids, &kernel.cfg, &result, "completed", written)?;
    tables.extend(ledgers);
    outputs::write(client, tables)?;
    kernel.stats.write_secs += writing.elapsed().as_secs_f64();
    Ok((result, kernel))
}

/// A kernel holding every tuple of the stream and every bucket opened, with
/// no decision taken (what the query commands read the model from).
pub fn load<'p>(prog: &'p Program, lowered: Option<&'p crate::lower::Lowered>, client: &DataClient, cfg: ExecConfig) -> Result<Kernel<'p>, RunError> {
    let bound = bind::bind(prog, client)?;
    let mut kernel = match lowered {
        Some(l) => Kernel::bound_planned(prog, l, &bound, cfg.clone())?,
        None => Kernel::bound(prog, &bound, cfg.clone())?,
    };
    kernel.data_ids = outputs::instrument_ids(&kernel, &bound);
    let program_hash = crate::compiler::normalise(prog).hash;
    let run = bind::run_id(&program_hash, bound.binding.id.as_deref().unwrap_or(""), &serde_json::Value::Null, "replay-sim");
    let (spec, cal_of) = bind::stream_spec(&kernel, &bound, client, &run)?;
    let mut decoder = bind::Decoder::new(&kernel, &bound, cal_of);
    let mut sub = client.subscribe(spec, 1, None)?;
    while let Some(b) = sub.next_batch()? {
        for ev in decoder.events(&mut kernel, &bound, &b)? {
            match ev {
                bind::StreamEvent::Tuple { rel, r, tuple, .. } => {
                    kernel.insert_fact(rel, tuple, r)?;
                }
                bind::StreamEvent::Barrier { cal, label, .. } => kernel.open_bucket(&cal, label),
                // No session's level is asked here: its stream carries none.
                bind::StreamEvent::Session { .. } => {}
            }
        }
    }
    Ok(kernel)
}

/// Runs `f` on a thread with the stack deep recursion needs (evaluation
/// recurses one level per bar of strictly-earlier recursion).
pub fn on_kernel_thread<T: Send>(f: impl FnOnce() -> Result<T, RunError> + Send) -> Result<T, RunError> {
    std::thread::scope(|s| {
        std::thread::Builder::new()
            .stack_size(512 << 20)
            .spawn_scoped(s, f)
            .map_err(|e| RunError::Internal(format!("cannot spawn kernel thread: {}", e)))?
            .join()
            .map_err(|_| RunError::Internal("kernel thread panicked".into()))?
    })
}

/// The executor a run's mode takes (K-6.1): the simulation, or in
/// `live-broker` the broker its deployment names (`live::connect`), its
/// account opening with the run's initial cash.
pub fn executor_for(cfg: &ExecConfig, opts: &Replay) -> Result<Box<dyn Executor + Send>, RunError> {
    match (&opts.mode, &opts.deployment) {
        (RunMode::LiveBroker { .. }, Some(d)) => Ok(Box::new(crate::live::BrokerExecutor::new(cfg.clone(), crate::live::connect(d, cfg.initial_cash)?, d.clone()))),
        (RunMode::LiveBroker { .. }, None) => Err(RunError::Config("a live-broker run takes its deployment document (K-6.5)".into())),
        _ => Ok(Box::new(SimExecutor::new(cfg.clone()))),
    }
}

/// A run over a data service with the executor its mode takes: the closed
/// loop of section 7 as the fold over the stream.
pub fn run_on(prog: &Program, lowered: Option<&crate::lower::Lowered>, client: &DataClient, cfg: ExecConfig, opts: &Replay) -> Result<RunResult, RunError> {
    on_kernel_thread(|| {
        let mut exec = executor_for(&cfg, opts)?;
        replay(prog, lowered, client, cfg, exec.as_mut(), opts, &mut |_| {}).map(|(r, k)| {
            std::mem::forget(k);
            r
        })
    })
}

/// A run over a data service that hands the kernel at the end of the stream
/// to `f` (the explanations, the ledger and the state tables read it).
pub fn run_keeping<T: Send>(
    prog: &Program,
    lowered: Option<&crate::lower::Lowered>,
    client: &DataClient,
    cfg: ExecConfig,
    opts: &Replay,
    f: impl for<'k> FnOnce(&RunResult, &mut Kernel<'k>) -> Result<T, RunError> + Send,
) -> Result<(RunResult, T), RunError> {
    on_kernel_thread(|| {
        let mut exec = executor_for(&cfg, opts)?;
        let (r, mut k) = replay(prog, lowered, client, cfg, exec.as_mut(), opts, &mut |_| {})?;
        let out = f(&r, &mut k)?;
        std::mem::forget(k);
        Ok((r, out))
    })
}

/// Run a checked program over a dataset held in memory: the data service
/// the front registers holds it (E-36), and the run is the fold over its
/// stream.
pub fn run(prog: &Program, dataset: &Dataset, cfg: ExecConfig) -> Result<RunResult, RunError> {
    let client = bind::connect_dataset(dataset, prog)?;
    run_on(prog, None, &client, cfg, &Replay::default())
}

/// `run` under a plan (compiler design, "Lower"): the kernel applies the
/// plan's literal orders, infeasible rules, shared window states and folded
/// constants.
pub fn run_planned(prog: &Program, lowered: &crate::lower::Lowered, dataset: &Dataset, cfg: ExecConfig) -> Result<RunResult, RunError> {
    let client = bind::connect_dataset(dataset, prog)?;
    run_on(prog, Some(lowered), &client, cfg, &Replay::default())
}

/// A sampled timestamp at which the full run and the truncated run disagree.
#[derive(Clone, Debug)]
pub struct CausalityMismatch {
    pub t: i64,
    pub full: Vec<String>,
    pub truncated: Vec<String>,
}

/// The empirical check of the causality theorem (section 7): for each sampled
/// t, decide(t) over the whole stream must equal decide(t) over the stream
/// truncated at t's barrier (Proposition K-4.1, G5).
pub fn verify_causality(prog: &Program, dataset: &Dataset, cfg: ExecConfig, samples: &[i64]) -> Result<Vec<CausalityMismatch>, RunError> {
    let client = bind::connect_dataset(dataset, prog)?;
    verify_causality_on(prog, &client, cfg, samples)
}

/// `verify_causality` over a data service.
pub fn verify_causality_on(prog: &Program, client: &DataClient, cfg: ExecConfig, samples: &[i64]) -> Result<Vec<CausalityMismatch>, RunError> {
    let full = run_on(prog, None, client, cfg.clone(), &Replay::default())?;
    let describe = |r: &RunResult, t: i64| -> Vec<String> {
        let mut v: Vec<String> = r.decisions_at(t).into_iter().map(|d| r.describe_decision(d)).collect();
        v.sort();
        v
    };
    let mut out = Vec::new();
    for &t in samples {
        let partial = run_on(
            prog,
            None,
            client,
            cfg.clone(),
            &Replay {
                horizon: Some(t),
                ..Replay::default()
            },
        )?;
        let a = describe(&full, t);
        let b = describe(&partial, t);
        if a != b {
            out.push(CausalityMismatch { t, full: a, truncated: b });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod store_tests {
    use super::*;

    const KEY: i64 = 7;
    const IDENTITY: [usize; 1] = [0];

    fn tu(e: Sym, v: f64) -> Tuple {
        smallvec::smallvec![Value::Equity(e), Value::Time(KEY), Value::Num(v)]
    }

    fn rows(s: &Store) -> Vec<(Sym, f64)> {
        s.by_time[&KEY].iter().map(|t| (t[0].as_equity().unwrap(), t[2].as_f64().unwrap())).collect()
    }

    fn indexed() -> Store {
        let mut s = Store::default();
        s.index_by(Some(0));
        s
    }

    #[test]
    fn a_bar_received_whole_holds_every_tuple_in_the_order_received() {
        let mut s = indexed();
        for (e, v) in [(2, 30.0), (0, 10.0), (1, 20.0)] {
            s.insert_received(KEY, tu(e, v), &IDENTITY, 100);
        }
        assert_eq!(rows(&s), vec![(2, 30.0), (0, 10.0), (1, 20.0)]);
    }

    #[test]
    fn a_later_receipt_revises_the_row_in_place() {
        let mut s = indexed();
        for (e, v) in [(0, 10.0), (1, 20.0), (2, 30.0)] {
            s.insert_received(KEY, tu(e, v), &IDENTITY, 100);
        }
        s.insert_received(KEY, tu(1, 21.0), &IDENTITY, 200);
        s.insert_received(KEY, tu(3, 40.0), &IDENTITY, 200);
        assert_eq!(rows(&s), vec![(0, 10.0), (1, 21.0), (2, 30.0), (3, 40.0)]);
    }

    #[test]
    fn two_receipts_of_a_fact_at_one_instant_keep_the_later() {
        // Two versions of one relation bound together can bring a fact twice
        // at one instant.
        let mut s = indexed();
        for (e, v) in [(0, 10.0), (1, 20.0), (0, 12.0)] {
            s.insert_received(KEY, tu(e, v), &IDENTITY, 100);
        }
        assert_eq!(rows(&s), vec![(0, 12.0), (1, 20.0)]);
    }

    #[test]
    fn a_block_changed_by_another_writer_is_searched_whole() {
        let mut s = indexed();
        s.insert_received(KEY, tu(0, 10.0), &IDENTITY, 100);
        s.insert(KEY, tu(1, 20.0));
        s.insert_received(KEY, tu(1, 25.0), &IDENTITY, 100);
        assert_eq!(rows(&s), vec![(0, 10.0), (1, 25.0)]);
    }

    #[test]
    fn a_lookup_that_sorts_the_block_ends_the_instants_run() {
        // The sort moves a row received earlier among the instant's own.
        let mut s = indexed();
        s.insert_received(KEY, tu(1, 20.0), &IDENTITY, 100);
        s.insert_received(KEY, tu(0, 10.0), &IDENTITY, 200);
        assert_eq!(s.lookup(KEY, None).len(), 2);
        s.insert_received(KEY, tu(1, 21.0), &IDENTITY, 200);
        assert_eq!(rows(&s), vec![(0, 10.0), (1, 21.0)]);
    }

    fn labelled(e: Sym, label: Sym, key: i64, v: f64) -> Tuple {
        smallvec::smallvec![Value::Equity(e), Value::Label(label), Value::Time(key), Value::Num(v)]
    }

    fn blocks(s: &Store) -> Vec<(i64, Vec<Tuple>)> {
        s.by_time.iter().map(|(k, b)| (*k, b.all().to_vec())).collect()
    }

    #[test]
    fn an_instants_rows_in_ascending_order_are_not_hashed_and_keep_the_block_clean() {
        let mut s = indexed();
        for (e, v) in [(0, 10.0), (1, 20.0), (3, 30.0)] {
            s.insert_received(KEY, tu(e, v), &IDENTITY, 100);
        }
        let run = &s.runs.as_ref().unwrap().1[&KEY];
        assert!(run.ascending && run.seen.is_empty() && run.ordered, "{:?}", run);
        assert!(s.dirty.is_empty(), "a block received in entity order needs no sort");
        // The same identity again in the instant: the rows before it are
        // hashed, it replaces its row, and the block's order stands.
        s.insert_received(KEY, tu(1, 21.0), &IDENTITY, 100);
        let run = &s.runs.as_ref().unwrap().1[&KEY];
        assert!(!run.ascending && run.seen.len() == 3 && run.ordered, "{:?}", run);
        assert_eq!(rows(&s), vec![(0, 10.0), (1, 21.0), (3, 30.0)]);
        // A row below the one before it: pushed, hashed, and the key dirty.
        s.insert_received(KEY, tu(2, 25.0), &IDENTITY, 100);
        assert!(s.dirty.contains(&KEY) && s.runs.as_ref().unwrap().1[&KEY].seen.len() == 4);
        // A later instant revises a row and adds one.
        s.insert_received(KEY, tu(3, 31.0), &IDENTITY, 200);
        s.insert_received(KEY, tu(4, 40.0), &IDENTITY, 200);
        assert_eq!(rows(&s), vec![(0, 10.0), (1, 21.0), (3, 31.0), (2, 25.0), (4, 40.0)]);
        assert_eq!(s.lookup(KEY, Some(&Value::Equity(2))).to_vec(), vec![tu(2, 25.0)]);
        assert_eq!(rows(&s), vec![(0, 10.0), (1, 21.0), (2, 25.0), (3, 31.0), (4, 40.0)]);
    }

    #[test]
    fn an_identity_is_after_another_only_through_entities_and_labels() {
        let id = [0, 1];
        let at = |e: Sym, l: Sym| labelled(e, l, KEY, 0.0);
        assert!(identity_after(&at(1, 5), &at(2, 0), &id));
        assert!(identity_after(&at(1, 5), &at(1, 6), &id));
        assert!(!identity_after(&at(1, 5), &at(1, 5), &id), "the same identity is not after itself");
        assert!(!identity_after(&at(1, 5), &at(1, 4), &id) && !identity_after(&at(1, 5), &at(0, 9), &id));
        // Zero and minus zero are one number and two places in the order:
        // a number in an identity is never taken as ascending.
        let (zero, minus): (Tuple, Tuple) = (smallvec::smallvec![Value::Num(0.0)], smallvec::smallvec![Value::Num(-0.0)]);
        assert!(zero[0] == minus[0] && minus[0] < zero[0]);
        assert!(!identity_after(&minus, &zero, &[0]));
        assert!(!identity_after(&at(1, 5), &at(1, 6), &[0, 2]), "a time is not compared");
    }

    /// The stream's tuples through `insert_received` leave the blocks the
    /// code before left (`insert_received_hashed`), row for row and in the
    /// same order, at every step: instants whose rows ascend, instants
    /// whose rows do not, identities repeated within an instant and across
    /// instants, lookups that sort a block in between, another writer's
    /// rows, and trims.
    #[test]
    fn random_receipts_leave_the_blocks_the_hashed_inserts_left() {
        const ID: [usize; 2] = [0, 1];
        for seed in 0..40u64 {
            let mut rng = crate::data::Rng::new(seed);
            let mut pick = |n: u64| (rng.next_u64() % n) as usize;
            let (mut new, mut old) = (Store::default(), Store::default());
            new.index_by(Some(0));
            old.index_by(Some(0));
            let mut r = 100;
            let ordered_stream = seed % 2 == 0;
            for step in 0..400 {
                match pick(20) {
                    0 => r += 1 + pick(3) as i64,
                    1 => {
                        let (key, entity) = (pick(4) as i64, Value::Equity(pick(12) as Sym));
                        assert_eq!(new.lookup(key, Some(&entity)).to_vec(), old.lookup(key, Some(&entity)).to_vec(), "seed {} step {}", seed, step);
                    }
                    2 => {
                        let t = labelled(pick(12) as Sym, pick(3) as Sym, 0, step as f64);
                        let key = pick(4) as i64;
                        new.insert(key, t.clone());
                        old.insert(key, t);
                    }
                    3 if step % 7 == 0 => {
                        let cutoff = pick(3) as i64;
                        assert_eq!(new.trim_before(cutoff, &ID, true), old.trim_before(cutoff, &ID, true));
                        assert_eq!(new.kept, old.kept);
                    }
                    _ => {
                        // A burst of one instant at one key: ascending by
                        // identity in an ordered stream but for a few rows.
                        let key = pick(4) as i64;
                        let mut burst: Vec<(Sym, Sym)> = (0..1 + pick(10)).map(|_| (pick(12) as Sym, pick(3) as Sym)).collect();
                        if ordered_stream {
                            burst.sort();
                            if pick(4) > 0 {
                                burst.dedup();
                            }
                            if pick(5) == 0 {
                                let at = pick(burst.len() as u64);
                                burst.push(burst[at]);
                            }
                        }
                        for (i, (e, l)) in burst.into_iter().enumerate() {
                            let t = labelled(e, l, key, (step * 100 + i) as f64);
                            new.insert_received(key, t.clone(), &ID, r);
                            old.insert_received_hashed(key, t, &ID, r);
                            assert_eq!(blocks(&new), blocks(&old), "seed {} step {}", seed, step);
                        }
                    }
                }
                assert!(new.dirty.is_subset(&old.dirty), "a key is dirty that the hashed inserts left clean");
            }
            new.seal();
            old.seal();
            assert_eq!(blocks(&new), blocks(&old), "seed {} sealed", seed);
            assert_eq!(new.inserted, old.inserted);
        }
    }

    /// `kept` after any sequence of trims is the vector the rebuild gave
    /// (`kept_rebuilt`: every identity through a map, all of it sorted):
    /// identities repeated within a block, across blocks and across trims,
    /// and a hash that sends several identities to one value, which leaves
    /// the call to the rebuild.
    #[test]
    fn random_trims_keep_the_rows_the_rebuild_kept() {
        const ID: [usize; 2] = [0, 1];
        let weak = |tu: &[Value]| tu[0].as_equity().unwrap() as u64 % 3;
        let mut merged_calls = 0;
        for seed in 0..60u64 {
            let mut rng = crate::data::Rng::new(seed);
            let mut pick = |n: u64| (rng.next_u64() % n) as usize;
            let mut s = Store::default();
            s.index_by(Some(0));
            let mut expected: Vec<Tuple> = Vec::new();
            let mut by_weak_hash: Vec<Tuple> = Vec::new();
            let mut key = 0i64;
            for step in 0..60 {
                key += pick(3) as i64;
                for i in 0..pick(30) {
                    s.insert(key, labelled(pick(25) as Sym, pick(3) as Sym, key, (step * 100 + i) as f64));
                }
                if pick(3) == 0 {
                    let _ = s.lookup(key, None);
                }
                if pick(4) == 0 {
                    let cutoff = key - pick(4) as i64;
                    let old: BTreeMap<i64, Rows> = s.by_time.range(..cutoff).map(|(k, b)| (*k, b.clone())).collect();
                    let dropped: usize = old.values().map(|b| b.len()).sum();
                    expected = kept_rebuilt(expected, &old, &ID);
                    if dropped > 0 {
                        merged_calls += usize::from(latest_dropped(&old, &ID, &|tu: &[Value]| identity_hash(tu, &ID)).is_some());
                        by_weak_hash = kept_after(by_weak_hash, &old, &ID, weak);
                        assert_eq!(by_weak_hash, expected, "seed {} step {}: under a hash that collides", seed, step);
                    }
                    assert_eq!(s.trim_before(cutoff, &ID, true), dropped);
                    assert_eq!(s.kept, expected, "seed {} step {}", seed, step);
                    assert!(s.kept.windows(2).all(|w| w[0] < w[1]));
                }
            }
        }
        assert!(merged_calls > 100, "{} trims took the merge", merged_calls);
    }

    #[test]
    fn rows_kept_out_of_order_are_sorted_before_the_merge() {
        const ID: [usize; 1] = [0];
        let mut s = indexed();
        s.kept = vec![tu(5, 1.0), tu(2, 2.0), tu(9, 3.0)];
        s.insert(KEY, tu(4, 4.0));
        s.insert(KEY, tu(2, 5.0));
        assert_eq!(s.trim_before(KEY + 1, &ID, true), 2);
        assert_eq!(s.kept, vec![tu(2, 5.0), tu(4, 4.0), tu(5, 1.0), tu(9, 3.0)]);
    }

    /// A checkpoint keeps tuples (`Store::kept`) through serde. A tuple
    /// with its values inline, and one grown onto the heap, are the bytes
    /// the vector of the same values was, and read back from them: a
    /// checkpoint written before K-7.1 restores after it.
    #[test]
    fn a_tuple_serialises_as_the_vector_of_its_values() {
        let inline = tu(1, 2.5);
        let mut spilled = tu(2, 3.5);
        spilled.extend([Value::Num(4.5), Value::Count(6)]);
        assert!(!inline.spilled() && spilled.spilled());
        for t in [inline, spilled] {
            let as_vector = serde_json::to_string(&t.to_vec()).unwrap();
            assert_eq!(serde_json::to_string(&t).unwrap(), as_vector);
            assert_eq!(serde_json::from_str::<Tuple>(&as_vector).unwrap(), t);
        }
    }
}

#[cfg(test)]
mod memo_tests {
    use super::*;

    /// Two relations, their entity first and second.
    const ENTITY: [usize; 2] = [0, 1];

    fn row(rel: usize, entity: Sym, t: i64, v: f64) -> (Tuple, usize) {
        let tuple: Tuple = if ENTITY[rel] == 0 {
            smallvec::smallvec![Value::Equity(entity), Value::Time(t), Value::Num(v)]
        } else {
            smallvec::smallvec![Value::Time(t), Value::Equity(entity), Value::Num(v)]
        };
        (tuple, rel)
    }

    /// What a trimmed read of `entity` finds: the bar and the entity's
    /// tuples there.
    fn read(m: &Memo, rel: usize, entity: Sym) -> Option<(i64, Vec<(Tuple, usize)>)> {
        let v = Value::Equity(entity);
        m.latest_row(rel, &v).map(|(t, d)| (t, d.iter().filter(|(tu, _)| tu[ENTITY[rel]] == v).cloned().collect()))
    }

    /// Any sequence of evictions leaves, for every entity, the tuples the
    /// regrouping per entity left (`evict_before_per_entity`): entities
    /// that join and leave, results of a few tuples between results in
    /// entity order, several tuples of one entity, a result with inputs, a
    /// large result out of entity order, and bars derived again behind the
    /// cutoff and evicted after a later bar's result.
    #[test]
    fn random_evictions_keep_the_latest_tuples_the_regrouping_kept() {
        const NAMES: u64 = 60;
        let entity_pos: Vec<Option<usize>> = ENTITY.iter().map(|e| Some(*e)).collect();
        let chained: FxHashSet<usize> = [0, 1].into_iter().collect();
        let keep: FxHashSet<usize> = [1].into_iter().collect();
        let unpinned: FxHashSet<usize> = FxHashSet::default();
        let (mut whole_blocks, mut spilled, mut behind) = (0, 0, 0);
        for seed in 0..40u64 {
            let mut rng = crate::data::Rng::new(seed);
            let mut pick = |n: u64| rng.next_u64() % n;
            let (mut new, mut old) = (Memo::default(), Memo::default());
            let mut listed: Vec<bool> = (0..NAMES).map(|_| pick(2) == 0).collect();
            let mut cutoff = 0i64;
            for t in 1..120i64 {
                for name in listed.iter_mut() {
                    if pick(8) == 0 {
                        *name = !*name;
                    }
                }
                // The bar's results, and now and then a bar behind the
                // cutoff derived again.
                let mut bars = vec![t];
                if cutoff > 2 && pick(6) == 0 {
                    bars.push(1 + pick(cutoff as u64 - 1) as i64);
                    behind += 1;
                }
                for bar in bars {
                    for rel in 0..2 {
                        let few = pick(4) == 0;
                        let mut rows: Vec<(Tuple, usize)> = Vec::new();
                        for entity in (0..NAMES).filter(|e| listed[*e as usize]) {
                            if few && pick(5) > 0 {
                                continue;
                            }
                            for i in 0..1 + pick(6) / 5 {
                                rows.push(row(rel, entity as Sym, bar, (t * 10 + i as i64) as f64));
                            }
                        }
                        // A result of a few tuples is in the solver's order;
                        // a larger one in entity order, as `call` leaves it,
                        // but for one in a dozen.
                        if rows.len() <= eval::SORTED_MIN || pick(12) == 0 {
                            let n = rows.len().max(1) as u64;
                            rows.rotate_left(pick(n) as usize);
                        }
                        let mut key: MemoKey = (rel, vec![Value::Time(bar)]);
                        if pick(10) == 0 {
                            key.1.push(Value::Label(pick(2) as Sym));
                        }
                        let d: Derived = Arc::new(rows);
                        new.insert(key.clone(), d.clone());
                        old.insert(key, d);
                    }
                }
                if pick(3) > 0 {
                    cutoff = cutoff.max(t - pick(4) as i64);
                    let before = new.latest_rows.len();
                    new.evict_before(cutoff, &keep, &entity_pos, &chained, &unpinned);
                    old.evict_before_per_entity(cutoff, &keep, &entity_pos, &chained);
                    spilled += new.latest_rows.len() - before;
                    assert_eq!(new.len(), old.len());
                    assert_eq!(new.oldest(), old.oldest());
                    for rel in 0..2 {
                        for entity in 0..NAMES as Sym {
                            assert_eq!(read(&new, rel, entity), read(&old, rel, entity), "seed {} bar {} relation {} entity {}", seed, t, rel, entity);
                        }
                    }
                }
            }
            whole_blocks += new.latest_block.len();
            assert!(old.latest_block.is_empty());
            new.clear();
            assert!(new.latest_block.is_empty() && new.latest_rows.is_empty() && read(&new, 0, 0).is_none());
        }
        assert!(
            whole_blocks == 80 && spilled > 1000 && behind > 100,
            "{} blocks kept whole, {} entities regrouped, {} bars derived again",
            whole_blocks,
            spilled,
            behind
        );
    }

    /// E-190: a pinned relation's results leave their buckets for `kept` as
    /// the cutoff passes them and are read back from there, another
    /// relation's are dropped; a result kept outside the buckets survives
    /// any cutoff; a kept result counts in `len` and not in `evictable`, and
    /// a clear drops it.
    #[test]
    fn a_pinned_relations_results_are_kept_as_the_cutoff_passes_them() {
        let entity_pos: Vec<Option<usize>> = ENTITY.iter().map(|e| Some(*e)).collect();
        let none = FxHashSet::default();
        let pinned: FxHashSet<usize> = [1].into_iter().collect();
        let key = |rel: usize, t: i64| -> MemoKey { (rel, vec![Value::Time(t)]) };
        let mut m = Memo::default();
        for t in 1..=4 {
            for rel in 0..2 {
                m.insert(key(rel, t), Arc::new(vec![row(rel, 7, t, t as f64)]));
            }
        }
        m.evict_before(3, &none, &entity_pos, &none, &pinned);
        assert!(m.get(&key(0, 1)).is_none() && m.get(&key(0, 2)).is_none(), "the other relation's old results are dropped");
        assert_eq!(m.get(&key(1, 1)).map(|d| d[0].clone()), Some(row(1, 7, 1, 1.0)));
        assert_eq!(m.get(&key(1, 2)).map(|d| d[0].clone()), Some(row(1, 7, 2, 2.0)));
        assert!(m.get(&key(0, 3)).is_some() && m.get(&key(1, 4)).is_some());
        assert_eq!((m.len(), m.evictable(), m.oldest()), (6, 4, Some(3)));
        m.keep(key(0, 1), Arc::new(vec![row(0, 7, 1, 9.0)]));
        m.evict_before(10, &none, &entity_pos, &none, &pinned);
        assert_eq!(m.get(&key(0, 1)).map(|d| d[0].clone()), Some(row(0, 7, 1, 9.0)));
        assert!(m.get(&key(0, 3)).is_none() && m.get(&key(1, 4)).is_some());
        assert!(m.is_kept(&key(1, 3)) && !m.is_kept(&key(0, 3)));
        assert_eq!((m.len(), m.evictable(), m.oldest()), (5, 0, None));
        m.clear();
        assert!(m.len() == 0 && m.get(&key(1, 1)).is_none());
    }

    #[test]
    fn a_result_kept_whole_is_read_per_entity_and_gives_way_as_the_rows_did() {
        let entity_pos = vec![Some(0)];
        let chained: FxHashSet<usize> = [0].into_iter().collect();
        let none = FxHashSet::default();
        let at = |t: i64, names: std::ops::Range<Sym>| -> Derived { Arc::new(names.map(|e| row(0, e, t, t as f64)).collect()) };
        let mut m = Memo::default();
        m.insert((0, vec![Value::Time(1)]), at(1, 0..40));
        m.insert((0, vec![Value::Time(2)]), at(2, 10..50));
        m.evict_before(2, &none, &entity_pos, &chained, &none);
        // The first result is held whole: no entity was regrouped.
        assert!(m.latest_rows.is_empty() && m.latest_block[&0].t == 1);
        assert_eq!(read(&m, 0, 5), Some((1, vec![row(0, 5, 1, 1.0)])));
        assert_eq!(read(&m, 0, 45), None);
        m.evict_before(3, &none, &entity_pos, &chained, &none);
        // The second takes its place: the ten names it lacks keep their
        // tuples of the first bar, the others read the second.
        assert_eq!(m.latest_rows.len(), 10);
        assert_eq!(read(&m, 0, 5), Some((1, vec![row(0, 5, 1, 1.0)])));
        assert_eq!(read(&m, 0, 15), Some((2, vec![row(0, 15, 2, 2.0)])));
        assert_eq!(read(&m, 0, 45), Some((2, vec![row(0, 45, 2, 2.0)])));
        // A result of the first bar derived again and evicted now changes
        // nothing: of two results at one bar the first stands, and a later
        // bar's tuples stand before an earlier bar's.
        m.insert((0, vec![Value::Time(1)]), Arc::new((0..60).map(|e| row(0, e, 1, 9.0)).collect()));
        m.evict_before(3, &none, &entity_pos, &chained, &none);
        assert_eq!(read(&m, 0, 5), Some((1, vec![row(0, 5, 1, 1.0)])));
        assert_eq!(read(&m, 0, 15), Some((2, vec![row(0, 15, 2, 2.0)])));
        assert_eq!(read(&m, 0, 55), Some((1, vec![row(0, 55, 1, 9.0)])), "a name no result held before");
    }
}

#[cfg(test)]
mod ticker_tests {
    use super::*;

    /// E-117: a ticker no security carries at the bundle date resolves to
    /// the first security carrying it after; one carried at the date to its
    /// carrier then.
    #[test]
    fn a_ticker_listed_after_the_bundle_date_is_its_first_carrier() {
        let table = vec![
            Security {
                id: 1,
                ticker: "OLD".into(),
                from: 0,
                to: Some(100),
            },
            Security {
                id: 2,
                ticker: "OLD".into(),
                from: 200,
                to: None,
            },
            Security {
                id: 3,
                ticker: "NEW".into(),
                from: 500,
                to: None,
            },
        ];
        assert_eq!(resolve_ticker(&table, "OLD", 50), Ok(1));
        assert_eq!(resolve_ticker(&table, "OLD", 250), Ok(2));
        assert_eq!(resolve_ticker(&table, "OLD", 150), Ok(2), "between two carriers, the next");
        assert_eq!(resolve_ticker(&table, "NEW", 10), Ok(3), "listed after the bundle date");
        assert!(resolve_ticker(&table, "NONE", 10).is_err());
    }
}
