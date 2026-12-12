//! Streams (D-5): the events of a stream spec, totally ordered by
//! Definition D-5.3 and numbered by `seq` from 1. In replay the order is a
//! k-way merge of the relations' partitions with the clock's barriers:
//! tuples by (`r`, relation id, identity, `t`, revision), barriers by `at`,
//! a barrier after the tuples of its instant (E-13), barriers of one instant
//! in the order the spec names their calendars. A partition is sorted by
//! `t`, so the merge opens it when its frontier reaches the partition's
//! least `r` and reads it in receipt order (E-14). The clock source is the
//! `calendar_label` rows of the spec's view (Definition D-5.1): a relation of
//! the spec named `calendar_label`, `<namespace>.calendar_label` or a live
//! stream's recorded `<namespace>.clock`, else the registry's current one.
//!
//! The order is a deterministic function of the versions, the calendars and
//! the receipt filter, so a subscription from `from_seq` yields the same
//! events with the same `seq` as every earlier one (Proposition D-5.4).
//!
//! A spec may name relations it counts and does not carry (`counted`,
//! protocol 1.5, ERRATA E-220): their tuples take their places in the order,
//! so every event sent has the seq it has in the stream that carries them,
//! and none of their values is read. A run that reads a relation only
//! through its levels (08-levels, L-4.3) names it so: a late record and a
//! checkpoint's cursor are then the ones of the stream of rows.
//!
//! A counted relation a cover names (08-levels, L-10; ERRATA E-226) is read
//! through levels on the cover's calendar: a row of it received after the
//! barrier of its bucket's label is sent where it stands, with the seq of
//! its place, and every other row of it is counted. The rule reads the
//! clock's rows alone, so a replay of a recorded session applies it as the
//! live stream did.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::sync::Arc;

use abt_wire::canonical::Canonical;
use abt_wire::generated::abt::wire::{ColumnType, RelationSchema, Role, StreamSpec};
use arrow::array::{new_null_array, Array, ArrayRef, AsArray, BooleanArray, DictionaryArray, RecordBatch, StringArray, TimestampNanosecondArray, UInt32Array, UInt64Array, UInt8Array};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit, UInt32Type, UInt8Type};

use crate::error::DataError;
use crate::rows::{self, answer_type, layout, Layout};
use crate::store::{Manifest, PartitionRef, RowFilter, Store};

/// The registry relation the clock is read from (D-2.4).
pub const CLOCK: &str = "calendar_label";

/// Whether a relation of a stream spec is a clock source: the registry's
/// labels, a namespace's (`kernel.<run>.calendar_label`), or the barriers a
/// live stream recorded (`kernel.<run>.clock`, crate::live).
pub fn is_clock(relation: &str) -> bool {
    relation == CLOCK || relation.ends_with(".calendar_label") || relation.ends_with(".clock")
}

/// Rows per event batch (D-5.6's channel holds batches of this size).
pub const BATCH_EVENTS: usize = 65_536;

/// A subscription's channel (D-5.6): the events sent and not yet
/// acknowledged; the producer waits for an `ack` past it (ERRATA E-64).
pub const SUBSCRIPTION_WINDOW: usize = 65_536;

/// The event kinds, as the `kind` column's dictionary holds them (P-4).
pub const KINDS: [&str; 3] = ["tuple", "barrier", "mark"];

/// A stream spec with its versions fixed: the stream's identity.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Resolved {
    /// The tuple relations and their versions, by name: a relation's id in
    /// the canonical order is its position here.
    pub relations: Vec<(String, String)>,
    /// The clock relations' versions.
    pub clocks: Vec<String>,
    /// The calendars barriers are emitted on, in their order at one instant.
    pub calendars: Vec<String>,
    pub r_max: Option<i64>,
    /// The instruments whose tuples the stream carries, sorted, when the
    /// spec names them (ERRATA E-99); a stream without them is every
    /// instrument's, and its canonical form, hence its id, is as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entities: Option<Vec<u64>>,
    /// The relations counted and not carried, by name, with their versions
    /// (protocol 1.5, ERRATA E-220): a stream without one has the canonical
    /// form, hence the id, it had before.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub counted: Vec<(String, String)>,
    /// The counted relations read through levels, each with the calendar
    /// of its buckets, by name (08-levels, L-10; ERRATA E-226): a row of
    /// one received after its bucket's barrier is sent. A stream without
    /// one has the canonical form, hence the id, it had before.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub covers: Vec<(String, String)>,
}

/// The part of a live stream after an instant (08-levels, L-10; ERRATA
/// E-226): every event at or before `instant` has been sent and every row
/// accepted since is received after it, so the events after it are the
/// merge of the rows received since with the barriers emitted since,
/// numbered from the places taken by then.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct After {
    pub instant: i64,
    /// The seq of the last event at or before `instant`, sent or counted.
    pub places: u64,
    /// What the session knows of the rows received since, by relation: the
    /// least event time among them, or that there is none. A relation not
    /// named here is read whole and cut by receipt.
    pub news: BTreeMap<String, Option<i64>>,
}

impl Resolved {
    /// The stream's id: the hash of its canonical form.
    pub fn id(&self) -> Result<String, DataError> {
        Ok(self.canonical_hash().map_err(|e| DataError::Malformed(e.to_string()))?.hex())
    }
}

/// Fixes the versions a spec reads: its version list, else its binding's
/// pairs; the clock defaults to the registry's current `calendar_label`
/// when the spec names calendars and no clock relation.
pub fn resolve(store: &Store, spec: &StreamSpec) -> Result<Resolved, DataError> {
    let mut pairs: BTreeMap<String, String> = BTreeMap::new();
    if let Some(b) = &spec.binding {
        let binding = store.registry.binding(b).ok_or_else(|| DataError::NotFound(format!("no binding {}", b)))?;
        for p in binding.pairs.unwrap_or_default() {
            pairs.insert(p.relation, p.version);
        }
    }
    for p in spec.relations.clone().unwrap_or_default() {
        pairs.insert(p.relation, p.version);
    }
    // A counted relation is not carried, whatever else names it; a clock
    // is read for its barriers and cannot be counted.
    let mut counted: BTreeMap<String, String> = BTreeMap::new();
    for p in spec.counted.clone().unwrap_or_default() {
        if is_clock(&p.relation) {
            return Err(DataError::Malformed(format!("`{}` is a clock: a stream counts tuples, not barriers", p.relation)));
        }
        pairs.remove(&p.relation);
        counted.insert(p.relation, p.version);
    }
    let named = |rel: &str, version: &str| -> Result<(), DataError> {
        let rec = store.registry.version(version).ok_or_else(|| DataError::UnknownVersion(version.to_string()))?;
        if rec.relation != rel {
            return Err(DataError::Malformed(format!("version {} is of `{}`, not of `{}`", version, rec.relation, rel)));
        }
        Ok(())
    };
    for (rel, version) in &counted {
        named(rel, version)?;
    }
    let mut relations = Vec::new();
    let mut clocks = Vec::new();
    for (rel, version) in pairs {
        named(&rel, &version)?;
        if is_clock(&rel) {
            clocks.push(version);
        } else {
            relations.push((rel, version));
        }
    }
    let calendars = spec.calendars.clone().unwrap_or_default();
    if clocks.is_empty() && !calendars.is_empty() {
        let v = store
            .registry
            .current(CLOCK, None)
            .ok_or_else(|| DataError::NotFound("the stream names calendars and the store has no calendar labels".into()))?;
        clocks.push(v.to_string());
    }
    let entities = spec.entities.clone().map(|mut e| {
        e.sort_unstable();
        e.dedup();
        e
    });
    let covers = covers_of(spec, |rel| counted.contains_key(rel))?;
    Ok(Resolved {
        relations,
        clocks,
        calendars,
        r_max: spec.receipt_filter.as_ref().and_then(|f| f.r_max),
        entities,
        counted: counted.into_iter().collect(),
        covers,
    })
}

/// The covers of a spec that name a relation it counts, by relation
/// (ERRATA E-226): a relation is read through levels on one calendar.
pub fn covers_of(spec: &StreamSpec, counted: impl Fn(&str) -> bool) -> Result<Vec<(String, String)>, DataError> {
    let mut covers: BTreeMap<String, String> = BTreeMap::new();
    for c in spec.covers.iter().flatten().filter(|c| counted(&c.relation)) {
        if covers.insert(c.relation.clone(), c.calendar.clone()).is_some_and(|other| other != c.calendar) {
            return Err(DataError::Malformed(format!("`{}` is covered on two calendars: its levels are on one", c.relation)));
        }
    }
    Ok(covers.into_iter().collect())
}

impl Resolved {
    /// Each carried relation's id in the canonical order (D-5.3), then
    /// each counted one's: its rank by name among them all, the id it has
    /// in the stream that carries every one of them.
    fn orders(&self) -> (Vec<u32>, Vec<u32>) {
        let mut names: Vec<&str> = self.relations.iter().chain(&self.counted).map(|(r, _)| r.as_str()).collect();
        names.sort_unstable();
        let rank = |rel: &str| names.partition_point(|n| *n < rel) as u32;
        (self.relations.iter().map(|(r, _)| rank(r)).collect(), self.counted.iter().map(|(r, _)| rank(r)).collect())
    }

    /// The filter a relation of the stream is read through: the receipt
    /// cut, and the stream's instruments where the relation is keyed by
    /// one (ERRATA E-99).
    fn filter(&self, s: &RelationSchema) -> RowFilter {
        RowFilter {
            r_max: self.r_max,
            identity: if entity_column(s).is_some() { self.entities.clone() } else { None },
            ..RowFilter::default()
        }
    }
}

/// A relation counted and not carried (protocol 1.5, ERRATA E-220): the
/// instants of its tuples, read a partition at a time as the merge's
/// frontier reaches each, and how many of them precede the frontier.
struct Counted {
    manifest: Manifest,
    /// The part of the stream read, when it is not the whole.
    after: Option<After>,
    /// The column of a tuple's instant: its receipt, else its time.
    instant: usize,
    /// The relation's id in the canonical order.
    order: u32,
    /// Partitions not yet opened: (least r, partition).
    pending: BinaryHeap<Reverse<(i64, u32)>>,
    /// The opened partitions: their tuples' instants in order, and how many
    /// of them precede the last key asked.
    open: Vec<(Vec<i64>, usize)>,
    /// The tuples of the partitions wholly before the last key asked.
    passed: u64,
}

impl Counted {
    fn open(store: &Store, version: &str, order: u32, after: Option<&After>) -> Result<Counted, DataError> {
        let manifest = store.manifest(version)?;
        let lay = layout(&manifest.schema);
        let pending = manifest.partitions.iter().enumerate().map(|(p, part)| Reverse((part.r_min, p as u32))).collect();
        Ok(Counted {
            instant: lay.r.unwrap_or(lay.t),
            after: after.cloned(),
            manifest,
            order,
            pending,
            open: Vec::new(),
            passed: 0,
        })
    }

    /// The relation's tuples before `key` in the canonical order: those of
    /// an earlier instant, and those of the key's own instant when the key
    /// is a barrier or a mark (tuples come first at one instant, E-13) or a
    /// tuple of a relation ordered after this one. Keys are asked in order,
    /// so each partition is read once and each instant passed once.
    fn before(&mut self, store: &Store, res: &Resolved, key: &Key) -> Result<u64, DataError> {
        while let Some(&Reverse((r_min, p))) = self.pending.peek() {
            if r_min > key.instant {
                break;
            }
            self.pending.pop();
            let part = &self.manifest.partitions[p as usize];
            let mut instants = part_instants(store, res, self.after.as_ref(), &self.manifest, part, self.instant)?;
            if !instants.is_empty() {
                instants.sort_unstable();
                self.open.push((instants, 0));
            }
        }
        let ties = key.kind > 0 || self.order < key.order;
        let mut n = self.passed;
        for (instants, at) in self.open.iter_mut() {
            while *at < instants.len() && (instants[*at] < key.instant || (ties && instants[*at] == key.instant)) {
                *at += 1;
            }
            n += *at as u64;
        }
        let passed = &mut self.passed;
        self.open.retain(|(instants, at)| {
            let done = *at == instants.len();
            if done {
                *passed += instants.len() as u64;
            }
            !done
        });
        Ok(n)
    }
}

/// The rows of a partition a stream reads: the filter's, and of a stream
/// read after an instant those received since alone. A partition whose
/// last receipt is not after the instant holds none of them, nor does one
/// that ends before the least event time the session accepted since, nor
/// any partition of a relation the session accepted nothing of.
fn read_part(store: &Store, res: &Resolved, after: Option<&After>, m: &Manifest, part: &PartitionRef, instant: usize) -> Result<RecordBatch, DataError> {
    let mut f = res.filter(&m.schema);
    let none = || RecordBatch::new_empty(rows::stored_schema(&m.schema));
    let Some(a) = after else { return store.read_partition_rows(m, part, &f) };
    if part.r_max <= a.instant {
        return Ok(none());
    }
    match a.news.get(&m.relation) {
        Some(None) => return Ok(none()),
        Some(Some(t0)) if part.t_max < *t0 => return Ok(none()),
        Some(Some(t0)) => f.t0 = Some(*t0),
        None => {}
    }
    let batch = store.read_partition_rows(m, part, &f)?;
    let keep: BooleanArray = rows::times(&batch, instant).values().iter().map(|r| Some(*r > a.instant)).collect();
    Ok(arrow::compute::filter_record_batch(&batch, &keep)?)
}

/// The instants of the rows `read_part` gives, and nothing else of them: a
/// counted relation's tuples are counted by their instants, so no other
/// column of them is read where the store can tell the instants alone
/// (08-levels, L-7.4).
fn part_instants(store: &Store, res: &Resolved, after: Option<&After>, m: &Manifest, part: &PartitionRef, instant: usize) -> Result<Vec<i64>, DataError> {
    let mut f = res.filter(&m.schema);
    let Some(a) = after else { return store.partition_instants(m, part, &f, instant) };
    if part.r_max <= a.instant {
        return Ok(Vec::new());
    }
    match a.news.get(&m.relation) {
        Some(None) => return Ok(Vec::new()),
        Some(Some(t0)) if part.t_max < *t0 => return Ok(Vec::new()),
        Some(Some(t0)) => f.t0 = Some(*t0),
        None => {}
    }
    let mut instants = store.partition_instants(m, part, &f, instant)?;
    instants.retain(|r| *r > a.instant);
    Ok(instants)
}

/// A counted relation read through levels (08-levels, L-10; ERRATA E-226):
/// the labels of its cover's calendar with the instants of their barriers,
/// and its tuples counted and not sent, by key, a partition at a time as the
/// merge opens each.
struct Cover {
    /// (label, the instant of its barrier), by label: a label the clock
    /// holds more than once has its earliest instant.
    labels: Vec<(i64, i64)>,
    /// The counted tuples of the partitions opened, in order, and how many
    /// of them precede the last key asked.
    open: Vec<(Vec<Key>, usize)>,
    /// The tuples of the partitions wholly before the last key asked.
    passed: u64,
}

impl Cover {
    /// Whether a row is late: received after the barrier of the first
    /// label at or after its time. A row no label follows, or whose
    /// bucket's barrier is at or after its receipt, is counted.
    fn late(&self, t: i64, r: i64) -> bool {
        self.labels.get(self.labels.partition_point(|l| l.0 < t)).is_some_and(|l| r > l.1)
    }

    /// The counted tuples before `key` in the canonical order. A late row
    /// of the relation is sent among them, so they are told apart by their
    /// whole keys.
    fn before(&mut self, key: &Key) -> u64 {
        let mut n = self.passed;
        for (keys, at) in self.open.iter_mut() {
            while *at < keys.len() && keys[*at] < *key {
                *at += 1;
            }
            n += *at as u64;
        }
        let passed = &mut self.passed;
        self.open.retain(|(keys, at)| {
            let done = *at == keys.len();
            if done {
                *passed += keys.len() as u64;
            }
            !done
        });
        n
    }
}

/// The canonical order key of an event (Definition D-5.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    /// `r` of a tuple, `at` of a barrier.
    instant: i64,
    /// 0 tuple, 1 mark, 2 barrier: tuples first at one instant.
    kind: u8,
    /// The relation id, or the calendar's position in the spec.
    order: u32,
    identity: [u64; 2],
    t: i64,
    /// The row's sequence number in its log: the revision order.
    seq: u64,
}

/// One partition being read in receipt order.
struct Cursor {
    rel: u32,
    batch: RecordBatch,
    keys: Vec<(Key, u32)>,
    pos: usize,
    /// The batch's position in the current chunk's sources, once used.
    chunk: Option<u32>,
}

/// A barrier of the clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Barrier {
    pub calendar: u32,
    pub label: i64,
    pub at: i64,
}

/// An event as the merge produces it.
#[derive(Clone, Copy, Debug)]
enum Ev {
    Tuple { rel: u32, src: u32, row: u32, entity: Option<u64>, t: i64, r: i64 },
    Barrier(Barrier),
}

/// The first two columns of a row's key (entities, then labels by code).
fn identity_of(s: &RelationSchema, lay: &Layout, b: &RecordBatch, i: usize) -> [u64; 2] {
    let mut out = [0u64; 2];
    for (k, &c) in lay.key.iter().take(2).enumerate() {
        out[k] = match s.columns[c].ty {
            ColumnType::Entity => b.column(c).as_primitive::<arrow::datatypes::UInt64Type>().value(i),
            ColumnType::Label => b.column(c).as_primitive::<UInt32Type>().value(i) as u64,
            ColumnType::Count => b.column(c).as_primitive::<arrow::datatypes::Int64Type>().value(i) as u64,
            _ => 0,
        };
    }
    out
}

/// The first entity column of a relation, the event's `entity`.
fn entity_column(s: &RelationSchema) -> Option<usize> {
    s.columns.iter().position(|c| c.role == Role::Entity && c.ty == ColumnType::Entity)
}

/// The columns a tuple of a relation carries in an event batch: every
/// column but its times, named `<relation>.<column>` (P-4).
fn value_columns(s: &RelationSchema) -> Vec<usize> {
    (0..s.columns.len()).filter(|&i| !matches!(s.columns[i].role, Role::EventTime | Role::ReceiptTime)).collect()
}

/// The barriers of a resolved spec, in order.
fn barriers(store: &Store, res: &Resolved) -> Result<Vec<(Key, Barrier)>, DataError> {
    let mut out = Vec::new();
    for v in &res.clocks {
        let m = store.manifest(v)?;
        let s = &m.schema;
        let col = |name: &str| {
            s.columns
                .iter()
                .position(|c| c.name == name)
                .ok_or_else(|| DataError::Schema(format!("the clock `{}` has no column `{}`", m.relation, name)))
        };
        let (cc, lc, ac) = (col("calendar")?, col("label")?, col("at")?);
        let rows = store.read_all(v)?;
        let cals = rows.column(cc).as_primitive::<UInt32Type>();
        let labels = rows::times(&rows, lc);
        let ats = rows.column(ac).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        for i in 0..rows.num_rows() {
            let name = store.registry.label_text(cals.value(i)).unwrap_or("");
            let Some(pos) = res.calendars.iter().position(|c| c == name) else { continue };
            let at = if ats.is_null(i) { labels.value(i) } else { ats.value(i) };
            if res.r_max.is_some_and(|a| at > a) {
                continue;
            }
            let b = Barrier {
                calendar: pos as u32,
                label: labels.value(i),
                at,
            };
            out.push((
                Key {
                    instant: at,
                    kind: 2,
                    order: pos as u32,
                    identity: [0, 0],
                    t: b.label,
                    seq: 0,
                },
                b,
            ));
        }
    }
    out.sort_by_key(|(k, _)| *k);
    out.dedup_by_key(|(k, _)| *k);
    Ok(out)
}

/// A stream being read: the merge's state and the batch it is filling.
pub struct Stream {
    pub res: Resolved,
    pub id: String,
    /// The relations whose tuples the stream sends, by name: the carried,
    /// then the covered, of which the late rows alone are sent.
    names: Vec<String>,
    manifests: Vec<Manifest>,
    layouts: Vec<Layout>,
    /// The cover of each relation sent that is read through one.
    covers: Vec<Option<Cover>>,
    /// The part of the stream read, when it is not the whole.
    after: Option<After>,
    /// Partitions not yet opened: (least r, relation, partition).
    pending: BinaryHeap<Reverse<(i64, u32, u32)>>,
    cursors: Vec<Option<Cursor>>,
    heap: BinaryHeap<Reverse<(Key, u32)>>,
    barriers: Vec<(Key, Barrier)>,
    next_barrier: usize,
    /// The seq of the last event produced.
    seq: u64,
    /// The events produced: with no counted relation, the seq of the last.
    produced: u64,
    /// The id in the canonical order of each relation sent.
    orders: Vec<u32>,
    /// The relations counted and not carried that no cover names.
    counted: Vec<Counted>,
    schema: SchemaRef,
    labels: ArrayRef,
    /// The current chunk: its sources (relation, batch) and its events.
    sources: Vec<(u32, RecordBatch)>,
    events: Vec<(u64, Ev)>,
}

impl Stream {
    /// Opens a stream over a store.
    pub fn open(store: &Store, res: Resolved) -> Result<Stream, DataError> {
        Stream::open_part(store, res, None)
    }

    /// Opens the part of a live stream after an instant (08-levels, L-10;
    /// ERRATA E-226): its events are the whole stream's after that instant,
    /// each with the seq it has there.
    pub fn open_after(store: &Store, res: Resolved, after: After) -> Result<Stream, DataError> {
        Stream::open_part(store, res, Some(after))
    }

    fn open_part(store: &Store, res: Resolved, after: Option<After>) -> Result<Stream, DataError> {
        let id = res.id()?;
        let mut barriers = barriers(store, &res)?;
        let (mut orders, counted_orders) = res.orders();
        // The relations sent: the carried, then the covered; the other
        // counted relations are counted whole.
        let mut sent: Vec<(&String, &String, Option<Cover>)> = res.relations.iter().map(|(rel, v)| (rel, v, None)).collect();
        let mut counted = Vec::new();
        for ((rel, v), order) in res.counted.iter().zip(counted_orders) {
            let Some((_, calendar)) = res.covers.iter().find(|(covered, _)| covered == rel) else {
                counted.push(Counted::open(store, v, order, after.as_ref())?);
                continue;
            };
            // The barriers are in order, so a label's first is its earliest.
            let position = res.calendars.iter().position(|c| c == calendar);
            let mut labels: Vec<(i64, i64)> = barriers.iter().filter(|(_, b)| Some(b.calendar as usize) == position).map(|(_, b)| (b.label, b.at)).collect();
            labels.sort_by_key(|l| l.0);
            labels.dedup_by_key(|l| l.0);
            orders.push(order);
            sent.push((rel, v, Some(Cover { labels, open: Vec::new(), passed: 0 })));
        }
        let mut names = Vec::new();
        let mut manifests = Vec::new();
        let mut layouts = Vec::new();
        let mut covers = Vec::new();
        let mut pending = BinaryHeap::new();
        for (j, (rel, v, cover)) in sent.into_iter().enumerate() {
            let m = store.manifest(v)?;
            for (p, part) in m.partitions.iter().enumerate() {
                pending.push(Reverse((part.r_min, j as u32, p as u32)));
            }
            names.push(rel.clone());
            layouts.push(layout(&m.schema));
            manifests.push(m);
            covers.push(cover);
        }
        if let Some(a) = &after {
            barriers.retain(|(k, _)| k.instant > a.instant);
        }
        let schema = event_schema(&names, &manifests);
        let labels: ArrayRef = Arc::new(StringArray::from(store.registry.labels().to_vec()));
        let places = after.as_ref().map_or(0, |a| a.places);
        Ok(Stream {
            res,
            id,
            names,
            manifests,
            layouts,
            covers,
            after,
            pending,
            cursors: Vec::new(),
            heap: BinaryHeap::new(),
            barriers,
            next_barrier: 0,
            seq: places,
            produced: places,
            orders,
            counted,
            schema,
            labels,
            sources: Vec::new(),
            events: Vec::new(),
        })
    }

    /// The event batches' schema (P-4).
    pub fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }

    /// The seq of the last event produced.
    pub fn seq(&self) -> u64 {
        self.seq
    }

    /// Opens a partition: its admitted rows sorted into receipt order.
    fn open_partition(&mut self, store: &Store, j: u32, p: u32) -> Result<(), DataError> {
        let m = &self.manifests[j as usize];
        let part = &m.partitions[p as usize];
        // A stream scoped to named instruments reads only their rows: a hot
        // version skips the other instruments' blocks, a partition reads
        // through its entity index (E-99). A relation keyed by no entity
        // (a series by label) is read whole.
        let lay = &self.layouts[j as usize];
        let batch = read_part(store, &self.res, self.after.as_ref(), m, part, lay.r.unwrap_or(lay.t))?;
        if batch.num_rows() == 0 {
            return Ok(());
        }
        let ts = rows::times(&batch, lay.t);
        let rs = lay.r.map(|r| rows::times(&batch, r));
        let seqs = rows::seqs(&batch, lay.seq);
        let order = self.orders[j as usize];
        let mut keys: Vec<(Key, u32)> = (0..batch.num_rows())
            .map(|i| {
                let t = ts.value(i);
                (
                    Key {
                        instant: rs.map(|r| r.value(i)).unwrap_or(t),
                        kind: 0,
                        order,
                        identity: identity_of(&m.schema, lay, &batch, i),
                        t,
                        seq: seqs.value(i),
                    },
                    i as u32,
                )
            })
            .collect();
        keys.sort_unstable();
        // Of a covered relation the late rows alone are sent; the others
        // take their places (ERRATA E-226).
        if let Some(cover) = self.covers[j as usize].as_mut() {
            let counted: Vec<Key> = keys.iter().map(|(k, _)| *k).filter(|k| !cover.late(k.t, k.instant)).collect();
            keys.retain(|(k, _)| cover.late(k.t, k.instant));
            if !counted.is_empty() {
                cover.open.push((counted, 0));
            }
            if keys.is_empty() {
                return Ok(());
            }
        }
        let first = keys[0].0;
        let c = self.cursors.len() as u32;
        self.cursors.push(Some(Cursor {
            rel: j,
            batch,
            keys,
            pos: 0,
            chunk: None,
        }));
        self.heap.push(Reverse((first, c)));
        Ok(())
    }

    /// The key of the next event of the merge, which stays the next: the
    /// partitions that may hold it are opened first.
    fn head(&mut self, store: &Store) -> Result<Option<Key>, DataError> {
        loop {
            let tuple = self.heap.peek().map(|Reverse((k, _))| *k);
            let barrier = self.barriers.get(self.next_barrier).map(|(k, _)| *k);
            let frontier = match (tuple, barrier) {
                (Some(a), Some(b)) => a.instant.min(b.instant),
                (Some(a), None) => a.instant,
                (None, Some(b)) => b.instant,
                (None, None) => i64::MAX,
            };
            if let Some(&Reverse((r_min, j, p))) = self.pending.peek() {
                if r_min <= frontier {
                    self.pending.pop();
                    self.open_partition(store, j, p)?;
                    continue;
                }
            }
            return Ok(match (tuple, barrier) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            });
        }
    }

    /// The seq of the event at `key`, the next of the merge: its place
    /// among the events produced, after the tuples of the counted
    /// relations that precede it (ERRATA E-220).
    fn seq_at(&mut self, store: &Store, key: &Key) -> Result<u64, DataError> {
        let mut seq = self.produced + 1;
        for c in self.counted.iter_mut() {
            seq += c.before(store, &self.res, key)?;
        }
        for c in self.covers.iter_mut().flatten() {
            seq += c.before(key);
        }
        Ok(seq)
    }

    /// The places of the order before the stream's next event: the seq of
    /// the last event before it, sent or counted; of a stream read to its
    /// end, the seq of its last place.
    pub fn places(&mut self, store: &Store) -> Result<u64, DataError> {
        let end = Key {
            instant: i64::MAX,
            kind: u8::MAX,
            order: u32::MAX,
            identity: [u64::MAX; 2],
            t: i64::MAX,
            seq: u64::MAX,
        };
        let key = self.head(store)?.unwrap_or(end);
        Ok(self.seq_at(store, &key)? - 1)
    }

    /// Whether every event has the seq after the last one's: no relation
    /// is counted.
    fn gapless(&self) -> bool {
        self.counted.is_empty() && self.covers.iter().all(|c| c.is_none())
    }

    /// The next event of the merge, without its seq.
    fn next_event(&mut self, store: &Store) -> Result<Option<Ev>, DataError> {
        loop {
            let tuple = self.heap.peek().map(|Reverse((k, _))| *k);
            let barrier = self.barriers.get(self.next_barrier).map(|(k, _)| *k);
            let frontier = match (tuple, barrier) {
                (Some(a), Some(b)) => a.instant.min(b.instant),
                (Some(a), None) => a.instant,
                (None, Some(b)) => b.instant,
                (None, None) => i64::MAX,
            };
            // A partition whose least r is at or before the frontier may hold
            // the next tuple: open it first.
            if let Some(&Reverse((r_min, j, p))) = self.pending.peek() {
                if r_min <= frontier {
                    self.pending.pop();
                    self.open_partition(store, j, p)?;
                    continue;
                }
            }
            return Ok(match (tuple, barrier) {
                (None, None) => None,
                (Some(a), b) if b.is_none_or(|b| a < b) => {
                    let Reverse((_, c)) = self.heap.pop().expect("a peeked cursor");
                    let cur = self.cursors[c as usize].as_mut().expect("a live cursor");
                    let (key, row) = cur.keys[cur.pos];
                    cur.pos += 1;
                    let src = match cur.chunk {
                        Some(s) => s,
                        None => {
                            let s = self.sources.len() as u32;
                            self.sources.push((cur.rel, cur.batch.clone()));
                            cur.chunk = Some(s);
                            s
                        }
                    };
                    let rel = cur.rel;
                    let entity = entity_column(&self.manifests[rel as usize].schema).map(|e| cur.batch.column(e).as_primitive::<arrow::datatypes::UInt64Type>().value(row as usize));
                    if cur.pos < cur.keys.len() {
                        let next = cur.keys[cur.pos].0;
                        self.heap.push(Reverse((next, c)));
                    } else {
                        self.cursors[c as usize] = None;
                    }
                    Some(Ev::Tuple {
                        rel,
                        src,
                        row,
                        entity,
                        t: key.t,
                        r: key.instant,
                    })
                }
                (_, Some(_)) => {
                    let (_, b) = self.barriers[self.next_barrier];
                    self.next_barrier += 1;
                    Some(Ev::Barrier(b))
                }
                (Some(_), None) => unreachable!("covered by the tuple arm"),
            });
        }
    }

    /// The next batch of events with seq in `from..=to`, up to `max` events;
    /// `None` once the stream (or `to`) is exhausted.
    pub fn next_batch(&mut self, store: &Store, from: u64, to: Option<u64>, max: usize) -> Result<Option<RecordBatch>, DataError> {
        self.events.clear();
        for c in self.cursors.iter_mut().flatten() {
            c.chunk = None;
        }
        self.sources.clear();
        while self.events.len() < max {
            if to.is_some_and(|to| self.seq >= to) {
                break;
            }
            // With relations counted and not carried the seqs sent have
            // gaps: the next event is taken only when its seq is within
            // `to`, and stays the next otherwise.
            let seq = if self.gapless() {
                self.seq + 1
            } else {
                let Some(key) = self.head(store)? else { break };
                let seq = self.seq_at(store, &key)?;
                if to.is_some_and(|to| seq > to) {
                    break;
                }
                seq
            };
            let Some(ev) = self.next_event(store)? else { break };
            self.produced += 1;
            self.seq = seq;
            if self.seq >= from {
                self.events.push((self.seq, ev));
            } else if let Ev::Tuple { .. } = ev {
                // Skipped: its source need not stay in the chunk.
                if self.sources.len() > 64 {
                    for c in self.cursors.iter_mut().flatten() {
                        c.chunk = None;
                    }
                    self.sources.clear();
                }
            }
        }
        if self.events.is_empty() {
            return Ok(None);
        }
        self.build().map(Some)
    }

    /// The current chunk as an event batch (P-4).
    fn build(&self) -> Result<RecordBatch, DataError> {
        let n = self.events.len();
        let seq = UInt64Array::from(self.events.iter().map(|(s, _)| *s).collect::<Vec<_>>());
        let kind_keys = UInt8Array::from(self.events.iter().map(|(_, e)| if let Ev::Tuple { .. } = e { 0u8 } else { 1 }).collect::<Vec<_>>());
        let kind = DictionaryArray::<UInt8Type>::try_new(kind_keys, Arc::new(StringArray::from(KINDS.to_vec())))?;
        let rel_names: Vec<&str> = self.names.iter().map(|r| r.as_str()).collect();
        let rel_keys = UInt32Array::from(self.events.iter().map(|(_, e)| if let Ev::Tuple { rel, .. } = e { Some(*rel) } else { None }).collect::<Vec<_>>());
        let relation = DictionaryArray::<UInt32Type>::try_new(rel_keys, Arc::new(StringArray::from(rel_names)))?;
        let entity = UInt64Array::from(self.events.iter().map(|(_, e)| if let Ev::Tuple { entity, .. } = e { *entity } else { None }).collect::<Vec<_>>());
        let ts = |f: &dyn Fn(&Ev) -> Option<i64>| -> ArrayRef { Arc::new(TimestampNanosecondArray::from(self.events.iter().map(|(_, e)| f(e)).collect::<Vec<_>>()).with_timezone("UTC")) };
        let t = ts(&|e| if let Ev::Tuple { t, .. } = e { Some(*t) } else { None });
        let r = ts(&|e| if let Ev::Tuple { r, .. } = e { Some(*r) } else { None });
        let label = ts(&|e| if let Ev::Barrier(b) = e { Some(b.label) } else { None });
        let at = ts(&|e| if let Ev::Barrier(b) = e { Some(b.at) } else { None });
        let cal_keys = UInt32Array::from(self.events.iter().map(|(_, e)| if let Ev::Barrier(b) = e { Some(b.calendar) } else { None }).collect::<Vec<_>>());
        let calendar = DictionaryArray::<UInt32Type>::try_new(cal_keys, Arc::new(StringArray::from(self.res.calendars.clone())))?;
        let mark_kind = new_null_array(&DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)), n);
        let mut cols: Vec<ArrayRef> = vec![Arc::new(seq), Arc::new(kind), Arc::new(relation), Arc::new(entity), t, r, Arc::new(calendar), label, at, mark_kind];
        // Each relation's columns: gathered from the chunk's sources, null
        // in the other relations' events and in barriers.
        for (j, m) in self.manifests.iter().enumerate() {
            for c in value_columns(&m.schema) {
                let stored_ty = rows::stored_type(m.schema.columns[c].ty);
                let null = new_null_array(&stored_ty, 1);
                let mut arrays: Vec<&dyn Array> = vec![null.as_ref()];
                let mut slot: BTreeMap<u32, usize> = BTreeMap::new();
                for (s, (rel, b)) in self.sources.iter().enumerate() {
                    if *rel as usize == j {
                        slot.insert(s as u32, arrays.len());
                        arrays.push(b.column(c).as_ref());
                    }
                }
                let idx: Vec<(usize, usize)> = self
                    .events
                    .iter()
                    .map(|(_, e)| match e {
                        Ev::Tuple { rel, src, row, .. } if *rel as usize == j => (slot[src], *row as usize),
                        _ => (0, 0),
                    })
                    .collect();
                let gathered = arrow::compute::interleave(&arrays, &idx)?;
                let col: ArrayRef = if m.schema.columns[c].ty == ColumnType::Label {
                    Arc::new(DictionaryArray::<UInt32Type>::try_new(gathered.as_primitive::<UInt32Type>().clone(), self.labels.clone())?)
                } else {
                    gathered
                };
                cols.push(col);
            }
        }
        Ok(RecordBatch::try_new(self.schema.clone(), cols)?)
    }
}

/// The event batch schema of a stream (P-4): the event columns, then the
/// columns of each relation sent as `<relation>.<column>`, all nullable.
fn event_schema(names: &[String], manifests: &[Manifest]) -> SchemaRef {
    let dict = |name: &str, key: DataType| Field::new(name, DataType::Dictionary(Box::new(key), Box::new(DataType::Utf8)), true);
    let time = |name: &str| Field::new(name, DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())), true);
    let mut fields = vec![
        Field::new("seq", DataType::UInt64, false),
        Field::new("kind", DataType::Dictionary(Box::new(DataType::UInt8), Box::new(DataType::Utf8)), false),
        dict("relation", DataType::UInt32),
        Field::new("entity", DataType::UInt64, true),
        time("t"),
        time("r"),
        dict("calendar", DataType::UInt32),
        time("label"),
        time("at"),
        dict("mark_kind", DataType::UInt32),
    ];
    for (rel, m) in names.iter().zip(manifests) {
        for c in value_columns(&m.schema) {
            let col = &m.schema.columns[c];
            fields.push(Field::new(format!("{}.{}", rel, col.name), answer_type(col.ty), true));
        }
    }
    let mut meta = std::collections::HashMap::new();
    meta.insert("abt.schema".to_string(), "1.0".to_string());
    Arc::new(Schema::new_with_metadata(fields, meta))
}

/// The barrier index of a stream (P-3.1 `stream_index`): every barrier's
/// calendar, label, instant and seq, computed without building the events.
/// A barrier's seq is the number of tuples at or before its instant plus its
/// rank among the barriers (Proposition D-5.2).
pub fn index(store: &Store, res: &Resolved) -> Result<Vec<(String, Barrier, u64)>, DataError> {
    let mut rs: Vec<i64> = Vec::new();
    // The tuples counted and not carried have their places too (E-220).
    for (_, v) in res.relations.iter().chain(&res.counted) {
        let m = store.manifest(v)?;
        let lay = layout(&m.schema);
        // The tuples the stream carries, as `open_partition` reads them, so
        // the index numbers the scoped stream (E-99).
        let f = res.filter(&m.schema);
        for p in &m.partitions {
            let b = store.read_partition_rows(&m, p, &f)?;
            let col = lay.r.unwrap_or(lay.t);
            rs.extend(rows::times(&b, col).values().iter().copied());
        }
    }
    rs.sort_unstable();
    let bars = barriers(store, res)?;
    Ok(bars
        .into_iter()
        .enumerate()
        .map(|(i, (_, b))| {
            let tuples = rs.partition_point(|r| *r <= b.at) as u64;
            (res.calendars[b.calendar as usize].clone(), b, tuples + i as u64 + 1)
        })
        .collect())
}

/// The barrier index as the protocol's table (`calendar`, `label`, `at`, `seq`).
pub fn index_table(res: &Resolved, index: &[(String, Barrier, u64)]) -> Result<RecordBatch, DataError> {
    let keys = UInt32Array::from(index.iter().map(|(_, b, _)| b.calendar).collect::<Vec<_>>());
    let calendar = DictionaryArray::<UInt32Type>::try_new(keys, Arc::new(StringArray::from(res.calendars.clone())))?;
    let label = TimestampNanosecondArray::from(index.iter().map(|(_, b, _)| b.label).collect::<Vec<_>>()).with_timezone("UTC");
    let at = TimestampNanosecondArray::from(index.iter().map(|(_, b, _)| b.at).collect::<Vec<_>>()).with_timezone("UTC");
    let seq = UInt64Array::from(index.iter().map(|(_, _, s)| *s).collect::<Vec<_>>());
    let schema = Arc::new(Schema::new(vec![
        Field::new("calendar", DataType::Dictionary(Box::new(DataType::UInt32), Box::new(DataType::Utf8)), false),
        Field::new("label", DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())), false),
        Field::new("at", DataType::Timestamp(TimeUnit::Nanosecond, Some("UTC".into())), false),
        Field::new("seq", DataType::UInt64, false),
    ]));
    Ok(RecordBatch::try_new(schema, vec![Arc::new(calendar), Arc::new(label), Arc::new(at), Arc::new(seq)])?)
}
