//! A session's levels (08-levels, L-10; ERRATA E-226): what a live stream
//! makes of the relations it counts and reads through levels.
//!
//! When the barrier of a label of a cover's calendar is emitted, each level
//! request of the covered relation is answered over that label's bucket of
//! each entity alone, by the aggregate pass itself (`agg::bucket`), from the
//! rows the session has accepted. A bucket every request answers exactly
//! puts a row in each level's relation, received at the barrier's instant;
//! a bucket with an inexact row puts none and its rows go to the cover's
//! `rows` relation instead: the bucket is on rows from then on. So is a
//! bucket one of whose own labels (those its levels walk, the checkpoint
//! calendar's) has no barrier before the bucket's: a run on rows reads a
//! bucket at the labels its stream has closed, which a level over every row
//! received is not (L-10.3).
//!
//! A row accepted after the barrier of its bucket's label is a late row:
//! the stream sends it where it stands (`stream::Cover`), and at the next
//! cycle its bucket's levels are made again, or, where the bucket is on
//! rows or is no longer exact, the row or the bucket's rows are put in
//! `rows`. Everything a cycle puts is received at the cycle's instant, so
//! the stream carries it before the cycle's barriers, and a replay of the
//! recorded session reads the same rows at the same places.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use abt_wire::generated::abt::wire::{AggregateRequest, ColumnType, Grouping, ReceiptFilter, RelationSchema, StreamSpec, WindowKind};
use arrow::array::{Array, ArrayRef, Float64Array, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt32Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

use crate::agg::{self, BucketSpan, Level};
use crate::error::DataError;
use crate::live::Accepted;
use crate::query::ResolvedView;
use crate::rows::{self, layout};
use crate::store::{RowFilter, Store};
use crate::stream;

/// The message of a level row without a value whose bucket holds fewer
/// rows than the request's `min` after a late row.
pub const NONE: &str = "none";

/// The message of a level row without a value whose bucket a late row left
/// inexact: the bucket's rows are in the cover's `rows` relation.
pub const INEXACT: &str = "inexact";

/// A counted relation read through levels: its calendar, the relation its
/// buckets' rows go to where no level answers them exactly, and its levels.
struct Cover {
    relation: String,
    calendar: String,
    rows: RelationSchema,
    levels: Vec<usize>,
}

/// A level: its request and the relation its rows go to.
struct Made {
    request: AggregateRequest,
    into: RelationSchema,
}

/// The rows a cycle puts in one relation, and the least event time among
/// them.
pub struct Put {
    pub schema: RelationSchema,
    pub rows: RecordBatch,
    pub from: i64,
}

/// A late row of a fact: its receipt, its sequence number and its position
/// in the rows read. The greatest is the fact's latest revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct LateRow {
    r: i64,
    seq: u64,
    at: u32,
}

/// The rows of one level's relation a cycle makes.
#[derive(Default)]
struct LevelRows {
    entity: Vec<u64>,
    label: Vec<i64>,
    value: Vec<Option<f64>>,
    count: Vec<i64>,
    error: Vec<Option<&'static str>>,
}

impl LevelRows {
    fn push(&mut self, entity: u64, label: i64, value: Option<f64>, count: i64, error: Option<&'static str>) {
        self.entity.push(entity);
        self.label.push(label);
        self.value.push(value);
        self.count.push(count);
        self.error.push(error);
    }

    /// The rows as a batch of the answer's columns, received at `at`.
    fn batch(&self, at: i64) -> Result<RecordBatch, DataError> {
        let ns = DataType::Timestamp(TimeUnit::Nanosecond, None);
        Ok(RecordBatch::try_new(
            Arc::new(Schema::new(vec![
                Field::new("entity", DataType::UInt64, false),
                Field::new("label", ns.clone(), false),
                Field::new("value", DataType::Float64, true),
                Field::new("count", DataType::Int64, false),
                Field::new("error", DataType::Utf8, true),
                Field::new("r", ns, false),
            ])),
            vec![
                Arc::new(UInt64Array::from(self.entity.clone())) as ArrayRef,
                Arc::new(TimestampNanosecondArray::from(self.label.clone())),
                Arc::new(Float64Array::from(self.value.clone())),
                Arc::new(Int64Array::from(self.count.clone())),
                Arc::new(StringArray::from(self.error.clone())),
                Arc::new(TimestampNanosecondArray::from(vec![at; self.entity.len()])),
            ],
        )?)
    }
}

/// The levels and covers of a live stream's spec, validated, and what the
/// stream's cycles remember of them.
pub struct Plan {
    session: String,
    covers: Vec<Cover>,
    levels: Vec<Made>,
    /// The calendars the stream emits barriers of, in its order: of two
    /// barriers of one instant, the earlier calendar's is the first.
    calendars: Vec<String>,
    /// The planned labels of each calendar of the clock, in order.
    labels: BTreeMap<String, Vec<i64>>,
    /// The buckets on rows: (cover, entity, label).
    on_rows: BTreeSet<(usize, u64, i64)>,
    /// The latest label of each calendar whose barrier an earlier cycle
    /// emitted.
    emitted: BTreeMap<String, i64>,
}

fn refused(what: String) -> DataError {
    DataError::Malformed(what)
}

impl Plan {
    /// The plan of a spec's levels and covers over a session's relations,
    /// none when the spec names neither. A cover names a relation the spec
    /// counts, keyed by one entity and received, on a calendar the stream
    /// emits; a level is a bucket window on its cover's calendar, grouped
    /// per entity, over one relation's column, with its checkpoint calendar
    /// named; every relation made is named once.
    pub fn new(store: &Store, spec: &StreamSpec, session: &str, labels: BTreeMap<String, Vec<i64>>) -> Result<Option<Plan>, DataError> {
        let (cover_specs, level_specs) = (spec.covers.clone().unwrap_or_default(), spec.levels.clone().unwrap_or_default());
        if cover_specs.is_empty() && level_specs.is_empty() {
            return Ok(None);
        }
        let counted: BTreeSet<&str> = spec.counted.iter().flatten().map(|v| v.relation.as_str()).collect();
        let calendars = spec.calendars.clone().unwrap_or_default();
        let mut made: BTreeSet<String> = BTreeSet::new();
        let mut once = |name: &str| -> Result<(), DataError> {
            if stream::is_clock(name) || counted.contains(name) || !made.insert(name.to_string()) {
                return Err(refused(format!("`{}` is made by a live stream's levels: it is no clock, no counted relation, and is named once", name)));
            }
            Ok(())
        };
        let mut covers: Vec<Cover> = Vec::new();
        for c in &cover_specs {
            if !counted.contains(c.relation.as_str()) {
                return Err(refused(format!("the cover of `{}` names a relation the stream does not count", c.relation)));
            }
            if covers.iter().any(|x| x.relation == c.relation) {
                return Err(refused(format!("`{}` is covered twice: its levels are on one calendar", c.relation)));
            }
            if !calendars.contains(&c.calendar) {
                return Err(refused(format!("the cover of `{}` is on `{}`, a calendar the stream emits no barrier of", c.relation, c.calendar)));
            }
            if !labels.contains_key(&c.calendar) {
                return Err(refused(format!("the cover of `{}` is on `{}`, of which the clock plans no label", c.relation, c.calendar)));
            }
            once(&c.rows)?;
            let version = store
                .registry
                .current(&c.relation, Some(session))
                .ok_or_else(|| DataError::NotFound(format!("the session `{}` records no `{}`", session, c.relation)))?;
            let mut rows = store.manifest(version)?.schema;
            let lay = layout(&rows);
            if lay.r.is_none() || !matches!(lay.identity.as_slice(), [e] if rows.columns[*e].ty == ColumnType::Entity) {
                return Err(refused(format!("`{}` is covered: it is keyed by one entity and its rows are received", c.relation)));
            }
            rows.name = c.rows.clone();
            covers.push(Cover {
                relation: c.relation.clone(),
                calendar: c.calendar.clone(),
                rows,
                levels: Vec::new(),
            });
        }
        let mut levels: Vec<Made> = Vec::new();
        for l in &level_specs {
            let q = &l.request;
            let Some(cover) = covers.iter_mut().find(|c| c.relation == q.relation) else {
                return Err(refused(format!("the level `{}` reads `{}`, which no cover names", l.into, q.relation)));
            };
            if q.window != WindowKind::Bucket || q.group != Grouping::PerEntity || q.factor.is_some() || q.own_buckets == Some(true) {
                return Err(refused(format!("the level `{}` is not a bucket window of one relation's column grouped per entity", l.into)));
            }
            if q.bucket.as_deref() != Some(cover.calendar.as_str()) {
                return Err(refused(format!(
                    "the level `{}` is on the buckets of `{}`, and `{}` is covered on `{}`",
                    l.into,
                    q.bucket.as_deref().unwrap_or(""),
                    q.relation,
                    cover.calendar
                )));
            }
            match q.calendar.as_deref() {
                Some(c) if labels.contains_key(c) => {}
                Some(c) => return Err(refused(format!("the level `{}` walks the labels of `{}`, of which the clock plans none", l.into, c))),
                None => return Err(refused(format!("the level `{}` names no calendar for its window's labels", l.into))),
            }
            once(&l.into)?;
            let mut into = agg::answer_schema(q);
            into.name = l.into.clone();
            cover.levels.push(levels.len());
            levels.push(Made { request: (*l.request).clone(), into });
        }
        Ok(Some(Plan {
            session: session.to_string(),
            covers,
            levels,
            calendars,
            labels,
            on_rows: BTreeSet::new(),
            emitted: BTreeMap::new(),
        }))
    }

    /// Whether the plan makes a level.
    pub fn makes_levels(&self) -> bool {
        !self.levels.is_empty()
    }

    /// The calendars the plan's covers are on.
    pub fn calendars(&self) -> BTreeSet<&str> {
        self.covers.iter().map(|c| c.calendar.as_str()).collect()
    }

    /// The relations the plan makes: each level's, each cover's rows.
    pub fn relations(&self) -> impl Iterator<Item = &RelationSchema> {
        self.levels.iter().map(|l| &l.into).chain(self.covers.iter().map(|c| &c.rows))
    }

    /// Creates the relations the plan makes, empty, under the session's
    /// source. One that holds rows is another stream's: the levels of a
    /// session are made from its first barrier by one stream.
    pub fn create(&self, store: &mut Store) -> Result<(), DataError> {
        for schema in self.relations() {
            let held = store.registry.current(&schema.name, Some(&self.session)).and_then(|v| store.registry.version(v)).map_or(0, |v| v.rows);
            if held > 0 {
                return Err(refused(format!(
                    "`{}` holds rows under the session `{}`: a live stream makes its levels from the session's first barrier",
                    schema.name, self.session
                )));
            }
            store.put(schema, &[], &self.session)?;
        }
        Ok(())
    }

    /// The session's versions of the covered relations.
    fn view(&self, store: &Store) -> Result<ResolvedView, DataError> {
        let mut view = ResolvedView::default();
        for c in &self.covers {
            let v = store
                .registry
                .current(&c.relation, Some(&self.session))
                .ok_or_else(|| DataError::NotFound(format!("the session `{}` records no `{}`", self.session, c.relation)))?;
            view.versions.insert(c.relation.clone(), v.to_string());
        }
        Ok(view)
    }

    /// The bucket of a label of a calendar: the planned label before it,
    /// none for the first.
    fn open_of(&self, calendar: &str, label: i64) -> Option<i64> {
        let labels = self.labels.get(calendar).map_or(&[][..], |l| l.as_slice());
        labels.partition_point(|l| *l < label).checked_sub(1).map(|i| labels[i])
    }

    /// What one cycle makes (ERRATA E-226), from the rows the session has
    /// accepted, all of them received at or before `at`: the levels of the
    /// buckets the cycle's barriers close, and what the rows accepted since
    /// the cycle before (`after`, none for the first) change of the buckets
    /// closed before. `barriers` are the cycle's, as (calendar, label);
    /// `accepted` what the session accepted since the cycle before.
    pub fn cycle(&mut self, store: &Store, after: Option<i64>, at: i64, barriers: &[(&str, i64)], accepted: &[Accepted]) -> Result<Vec<Put>, DataError> {
        let view = self.view(store)?;
        let mut levels: Vec<LevelRows> = self.levels.iter().map(|_| LevelRows::default()).collect();
        let mut rows: Vec<Vec<RecordBatch>> = self.covers.iter().map(|_| Vec::new()).collect();
        for (c, rows) in rows.iter_mut().enumerate() {
            let calendar = self.covers[c].calendar.clone();
            for &(_, label) in barriers.iter().filter(|(cal, _)| *cal == calendar) {
                self.close(store, &view, c, label, at, barriers, &mut levels, rows)?;
            }
            if let Some(after) = after {
                self.late(store, &view, c, after, at, barriers, accepted, &mut levels, rows)?;
            }
        }
        for &(calendar, label) in barriers {
            let e = self.emitted.entry(calendar.to_string()).or_insert(label);
            *e = (*e).max(label);
        }
        let mut puts = Vec::new();
        for (made, r) in self.levels.iter().zip(&levels) {
            if let Some(&from) = r.label.iter().min() {
                puts.push(Put {
                    schema: made.into.clone(),
                    rows: r.batch(at)?,
                    from,
                });
            }
        }
        for (cover, batches) in self.covers.iter().zip(&rows) {
            let Some(first) = batches.first() else { continue };
            let all = arrow::compute::concat_batches(&first.schema(), batches)?;
            let t = layout(&cover.rows).t;
            let ts = arrow::compute::cast(all.column(t), &DataType::Int64)?;
            let from = arrow::compute::min(ts.as_any().downcast_ref::<Int64Array>().expect("times cast to integers")).unwrap_or(i64::MIN);
            puts.push(Put {
                schema: cover.rows.clone(),
                rows: all,
                from,
            });
        }
        Ok(puts)
    }

    /// A request cut to one entity, none where the request's instruments
    /// leave the entity out.
    fn of_entity(request: &AggregateRequest, entity: u64) -> Option<AggregateRequest> {
        if request.entities.as_ref().is_some_and(|e| !e.contains(&entity)) {
            return None;
        }
        Some(AggregateRequest {
            entities: Some(vec![entity]),
            ..request.clone()
        })
    }

    /// A bucket's barrier is emitted: each entity's levels over the bucket,
    /// or its rows where a request finds one inexact.
    #[allow(clippy::too_many_arguments)]
    fn close(&mut self, store: &Store, view: &ResolvedView, c: usize, label: i64, at: i64, barriers: &[(&str, i64)], levels: &mut [LevelRows], rows: &mut Vec<RecordBatch>) -> Result<(), DataError> {
        let open = self.open_of(&self.covers[c].calendar, label);
        let walked = self.walked(c, open, label, barriers);
        let mut by_entity: BTreeMap<u64, Vec<(usize, Level)>> = BTreeMap::new();
        for &l in &self.covers[c].levels {
            let request = &self.levels[l].request;
            let span = BucketSpan {
                open,
                label,
                labels: self.calendar_of(request),
            };
            for level in agg::bucket(store, view, request, &span)? {
                by_entity.entry(level.entity).or_default().push((l, level));
            }
        }
        let mut inexact: Vec<u64> = Vec::new();
        for (entity, made) in by_entity {
            if !walked || made.iter().any(|(_, level)| level.inexact > 0) {
                inexact.push(entity);
                self.on_rows.insert((c, entity, label));
                continue;
            }
            for (l, level) in made {
                if level.value.is_some() {
                    levels[l].push(entity, label, level.value, level.count, None);
                }
            }
        }
        if !inexact.is_empty() {
            rows.push(self.bucket_rows(store, view, c, open, label, inexact, at)?);
        }
        Ok(())
    }

    /// Whether every label the levels of a cover walk in a bucket has its
    /// barrier before the barriers of the cover's calendar that a cycle
    /// emits: an earlier cycle emitted it, or this one does on a calendar
    /// the stream orders before the cover's. A run on rows reads a bucket
    /// at the labels its stream has closed, whatever rows it holds beyond
    /// them, so a bucket with a label still open is read from its rows
    /// (L-10.3). A calendar's barriers are emitted in the order of its
    /// labels: the bucket's last label decides.
    fn walked(&self, c: usize, open: Option<i64>, label: i64, barriers: &[(&str, i64)]) -> bool {
        let cover = &self.covers[c];
        let place = |calendar: &str| self.calendars.iter().position(|x| x == calendar);
        let Some(own) = place(&cover.calendar) else { return false };
        cover.levels.iter().all(|&l| {
            let Some(calendar) = self.levels[l].request.calendar.as_deref() else { return false };
            if calendar == cover.calendar {
                return true;
            }
            let labels = self.labels.get(calendar).map_or(&[][..], |x| x.as_slice());
            let from = open.map_or(0, |o| labels.partition_point(|x| *x <= o));
            let Some(&last) = labels[from..labels.partition_point(|x| *x <= label)].last() else { return true };
            self.emitted.get(calendar).is_some_and(|e| *e >= last) || (place(calendar).is_some_and(|p| p < own) && barriers.iter().any(|&(b, x)| b == calendar && x >= last))
        })
    }

    /// The labels a request's window walks.
    fn calendar_of(&self, request: &AggregateRequest) -> &[i64] {
        request.calendar.as_deref().and_then(|c| self.labels.get(c)).map_or(&[][..], |l| l.as_slice())
    }

    /// The rows of entities in a bucket of a covered relation, the latest
    /// revision of each fact, as rows of the cover's `rows` relation
    /// received at `at`.
    #[allow(clippy::too_many_arguments)]
    fn bucket_rows(&self, store: &Store, view: &ResolvedView, c: usize, open: Option<i64>, label: i64, entities: Vec<u64>, at: i64) -> Result<RecordBatch, DataError> {
        let cover = &self.covers[c];
        let version = view.version(store, &cover.relation)?;
        let filter = RowFilter {
            t0: open.map(|o| o.saturating_add(1)),
            t1: Some(label),
            identity: Some(entities),
            latest_only: true,
            ..RowFilter::default()
        };
        let read = store.read(&version, &filter)?;
        let all = rows::concat(&rows::stored_schema(&cover.rows), &read)?;
        received_at(&cover.rows, &all, at)
    }

    /// The rows of a covered relation accepted since the cycle before whose
    /// bucket's barrier an earlier cycle emitted: each on-rows bucket gets
    /// its late rows, every other one its levels made again, or, inexact
    /// now or with a label of its own still open, a row without a value in
    /// each level and its rows.
    #[allow(clippy::too_many_arguments)]
    fn late(
        &mut self,
        store: &Store,
        view: &ResolvedView,
        c: usize,
        after: i64,
        at: i64,
        barriers: &[(&str, i64)],
        accepted: &[Accepted],
        levels: &mut [LevelRows],
        rows: &mut Vec<RecordBatch>,
    ) -> Result<(), DataError> {
        let (relation, calendar) = (self.covers[c].relation.clone(), self.covers[c].calendar.clone());
        let Some(&emitted) = self.emitted.get(&calendar) else { return Ok(()) };
        // The event times a late row can have: those of the batches accepted
        // since, at or before the last label emitted.
        let span = accepted
            .iter()
            .filter(|a| a.relation == relation && a.t_min <= emitted)
            .fold(None, |s: Option<(i64, i64)>, a| Some(s.map_or((a.t_min, a.t_max), |(lo, hi)| (lo.min(a.t_min), hi.max(a.t_max)))));
        let Some((from, to)) = span else { return Ok(()) };
        let version = view.version(store, &relation)?;
        let schema = &self.covers[c].rows;
        let lay = layout(schema);
        let filter = RowFilter {
            t0: Some(from),
            t1: Some(to.min(emitted)),
            ..RowFilter::default()
        };
        let read = rows::concat(&rows::stored_schema(schema), &store.read(&version, &filter)?)?;
        let ts = rows::times(&read, lay.t);
        let rs = rows::times(&read, lay.r.expect("a covered relation is received"));
        let seqs = rows::seqs(&read, lay.seq);
        let ids = read.column(lay.identity[0]).as_any().downcast_ref::<UInt64Array>().expect("a covered relation is keyed by an entity");
        let labels = self.labels.get(&calendar).map_or(&[][..], |l| l.as_slice());
        // Each bucket's late rows: of each fact the latest accepted since.
        let mut buckets: BTreeMap<(u64, i64), BTreeMap<i64, LateRow>> = BTreeMap::new();
        for i in (0..read.num_rows()).filter(|&i| rs.value(i) > after) {
            let Some(&label) = labels.get(labels.partition_point(|l| *l < ts.value(i))) else { continue };
            let row = LateRow {
                r: rs.value(i),
                seq: seqs.value(i),
                at: i as u32,
            };
            let fact = buckets.entry((ids.value(i), label)).or_default().entry(ts.value(i)).or_insert(row);
            *fact = row.max(*fact);
        }
        for ((entity, label), facts) in buckets {
            let open = self.open_of(&calendar, label);
            if self.on_rows.contains(&(c, entity, label)) {
                let picked = UInt32Array::from(facts.values().map(|f| f.at).collect::<Vec<_>>());
                rows.push(received_at(schema, &arrow::compute::take_record_batch(&read, &picked)?, at)?);
                continue;
            }
            let mut made: Vec<(usize, AggregateRequest, Level)> = Vec::new();
            for &l in &self.covers[c].levels {
                let Some(request) = Plan::of_entity(&self.levels[l].request, entity) else { continue };
                let span = BucketSpan {
                    open,
                    label,
                    labels: self.calendar_of(&request),
                };
                if let Some(level) = agg::bucket(store, view, &request, &span)?.into_iter().find(|x| x.entity == entity) {
                    made.push((l, request, level));
                }
            }
            // A bucket with a label of its own still open had no row of this
            // entity at its barrier: its first rows are read as rows.
            if !self.walked(c, open, label, barriers) || made.iter().any(|(_, _, level)| level.inexact > 0) {
                for (l, _, level) in &made {
                    levels[*l].push(entity, label, None, level.count, Some(INEXACT));
                }
                self.on_rows.insert((c, entity, label));
                rows.push(self.bucket_rows(store, view, c, open, label, vec![entity], at)?);
                continue;
            }
            for (l, request, level) in made {
                if level.value.is_some() {
                    levels[l].push(entity, label, level.value, level.count, None);
                    continue;
                }
                // No value now: a row says so where the bucket gave one as
                // the cycle before left it.
                let before = AggregateRequest {
                    receipt_filter: Some(Box::new(ReceiptFilter {
                        r_max: Some(request.receipt_filter.as_ref().and_then(|f| f.r_max).map_or(after, |m| m.min(after))),
                    })),
                    ..request.clone()
                };
                let span = BucketSpan {
                    open,
                    label,
                    labels: self.calendar_of(&request),
                };
                if agg::bucket(store, view, &before, &span)?.iter().any(|x| x.entity == entity && x.value.is_some()) {
                    levels[l].push(entity, label, None, level.count, Some(NONE));
                }
            }
        }
        Ok(())
    }
}

/// Stored rows of a covered relation as rows of its cover's `rows`
/// relation, received at `at`: the relation's columns, the receipt set.
fn received_at(schema: &RelationSchema, stored: &RecordBatch, at: i64) -> Result<RecordBatch, DataError> {
    let lay = layout(schema);
    let mut fields = Vec::with_capacity(schema.columns.len());
    let mut cols: Vec<ArrayRef> = Vec::with_capacity(schema.columns.len());
    for (i, c) in schema.columns.iter().enumerate() {
        let col: ArrayRef = if Some(i) == lay.r {
            Arc::new(TimestampNanosecondArray::from(vec![at; stored.num_rows()]))
        } else {
            stored.column(i).clone()
        };
        fields.push(Field::new(&c.name, col.data_type().clone(), true));
        cols.push(col);
    }
    Ok(RecordBatch::try_new(Arc::new(Schema::new(fields)), cols)?)
}
