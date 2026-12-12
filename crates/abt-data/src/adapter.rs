//! Adapters (D-7.7): a source's rows into the store. This module is what
//! every adapter shares: rows whose instruments are named by the source's own
//! keys (a bundle's security ids, a generator's names) are attributed to the
//! registry's ids through `vendor_id` (Proposition D-2.4), a key the registry
//! has not seen being assigned the next id with its `instrument` row, and
//! the source's security table becomes `ticker` spans and contract terms
//! (ERRATA E-34). `bundle_v2` reads the present bundle formats into these
//! tables; the kernel's in-memory test builder produces them directly.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use abt_wire::generated::abt::wire::{ColumnType, Role};
use arrow::array::{Array, ArrayRef, AsArray, BooleanArray, Float64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema, TimeUnit};

use crate::error::DataError;
use crate::rows;
use crate::store::{RowFilter, Store};

/// The source the registry's own relations are written under, so that each
/// has one current version whatever adapter extended it.
pub const REGISTRY_SOURCE: &str = "registry";

/// A span of an instrument's ticker, as a source's security table holds it.
#[derive(Clone, Debug, PartialEq)]
pub struct Security {
    pub key: String,
    pub ticker: String,
    pub from: i64,
    pub to: Option<i64>,
}

/// An instrument's class and contract terms, as its source declares them
/// (a `multiplier` marks a declared contract; none is a share).
#[derive(Clone, Debug, PartialEq)]
pub struct Terms {
    pub key: String,
    pub class: String,
    pub multiplier: Option<f64>,
    pub commission_per_contract: Option<f64>,
}

/// The security table's Arrow form (`key`, `ticker`, `from`, `to`), the
/// interchange of adapters and in-memory builders.
pub fn securities_schema() -> Arc<Schema> {
    let ts = DataType::Timestamp(TimeUnit::Nanosecond, None);
    Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("ticker", DataType::Utf8, false),
        Field::new("from", ts.clone(), false),
        Field::new("to", ts, true),
    ]))
}

/// The contract terms' Arrow form (`key`, `class`, `multiplier`,
/// `commission_per_contract`).
pub fn terms_schema() -> Arc<Schema> {
    Arc::new(Schema::new(vec![
        Field::new("key", DataType::Utf8, false),
        Field::new("class", DataType::Utf8, false),
        Field::new("multiplier", DataType::Float64, true),
        Field::new("commission_per_contract", DataType::Float64, true),
    ]))
}

fn column(b: &RecordBatch, n: &str, ty: &DataType) -> Result<ArrayRef, DataError> {
    let c = b.column_by_name(n).cloned().ok_or_else(|| DataError::Schema(format!("the table has no column `{}`", n)))?;
    Ok(arrow::compute::cast(&c, ty)?)
}

/// A security table from its Arrow form.
pub fn securities_of(b: &RecordBatch) -> Result<Vec<Security>, DataError> {
    let ns = DataType::Timestamp(TimeUnit::Nanosecond, None);
    let (key, ticker) = (column(b, "key", &DataType::Utf8)?, column(b, "ticker", &DataType::Utf8)?);
    let (from, to) = (column(b, "from", &ns)?, column(b, "to", &ns)?);
    let (key, ticker) = (key.as_string::<i32>(), ticker.as_string::<i32>());
    let (from, to) = (
        from.as_primitive::<arrow::datatypes::TimestampNanosecondType>(),
        to.as_primitive::<arrow::datatypes::TimestampNanosecondType>(),
    );
    Ok((0..b.num_rows())
        .map(|i| Security {
            key: key.value(i).to_string(),
            ticker: ticker.value(i).to_string(),
            from: from.value(i),
            to: (!to.is_null(i)).then(|| to.value(i)),
        })
        .collect())
}

/// Contract terms from their Arrow form.
pub fn terms_of(b: &RecordBatch) -> Result<Vec<Terms>, DataError> {
    let (key, class) = (column(b, "key", &DataType::Utf8)?, column(b, "class", &DataType::Utf8)?);
    let (mult, comm) = (column(b, "multiplier", &DataType::Float64)?, column(b, "commission_per_contract", &DataType::Float64)?);
    let (key, class) = (key.as_string::<i32>(), class.as_string::<i32>());
    let (mult, comm) = (mult.as_primitive::<arrow::datatypes::Float64Type>(), comm.as_primitive::<arrow::datatypes::Float64Type>());
    Ok((0..b.num_rows())
        .map(|i| Terms {
            key: key.value(i).to_string(),
            class: class.value(i).to_string(),
            multiplier: (!mult.is_null(i)).then(|| mult.value(i)),
            commission_per_contract: (!comm.is_null(i)).then(|| comm.value(i)),
        })
        .collect())
}

/// The registry's ids of a vendor's keys, as `vendor_id` holds them.
pub(crate) fn known_ids(store: &Store, vendor: &str) -> Result<BTreeMap<String, u64>, DataError> {
    let mut out = BTreeMap::new();
    let Some(v) = store.registry.current("vendor_id", Some(REGISTRY_SOURCE)) else { return Ok(out) };
    let Some(code) = store.registry.label_code(vendor) else { return Ok(out) };
    let s = store.schema("vendor_id")?;
    let pos = |n: &str| s.columns.iter().position(|c| c.name == n).expect("the registry's vendor_id");
    for b in store.read(
        v,
        &RowFilter {
            latest_only: true,
            ..RowFilter::default()
        },
    )? {
        let ids = b.column(pos("id")).as_primitive::<arrow::datatypes::UInt64Type>();
        let vendors = b.column(pos("vendor")).as_primitive::<arrow::datatypes::UInt32Type>();
        let keys = b.column(pos("key")).as_primitive::<arrow::datatypes::UInt32Type>();
        for i in 0..b.num_rows() {
            if vendors.value(i) == code {
                out.insert(store.registry.label_text(keys.value(i)).unwrap_or("").to_string(), ids.value(i));
            }
        }
    }
    Ok(out)
}

/// A vendor key's spans, as `vendor_id` holds them: `(from, to, id)`, `to` the
/// last instant of the span (none while it runs), in the order of their
/// starts. A vendor that gives a key to one instrument for good has one span
/// a key; one that gives an expired contract's key to a new contract
/// (Databento's `instrument_id`) has one for each (ERRATA E-211).
pub(crate) type KeySpans = BTreeMap<String, Vec<(i64, Option<i64>, u64)>>;

/// The spans a read's security rows state for each key, each with its row
/// (E-211).
type StatedSpans<'a> = BTreeMap<&'a str, Vec<(i64, Option<i64>, usize)>>;

/// The store's [`KeySpans`] of a vendor.
pub(crate) fn known_spans(store: &Store, vendor: &str) -> Result<KeySpans, DataError> {
    let mut out = KeySpans::new();
    let Some(v) = store.registry.current("vendor_id", Some(REGISTRY_SOURCE)) else { return Ok(out) };
    let Some(code) = store.registry.label_code(vendor) else { return Ok(out) };
    let s = store.schema("vendor_id")?;
    let pos = |n: &str| s.columns.iter().position(|c| c.name == n).expect("the registry's vendor_id");
    for b in store.read(
        v,
        &RowFilter {
            latest_only: true,
            ..RowFilter::default()
        },
    )? {
        let ids = b.column(pos("id")).as_primitive::<arrow::datatypes::UInt64Type>();
        let from = b.column(pos("from")).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let to = b.column(pos("to")).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let vendors = b.column(pos("vendor")).as_primitive::<arrow::datatypes::UInt32Type>();
        let keys = b.column(pos("key")).as_primitive::<arrow::datatypes::UInt32Type>();
        for i in 0..b.num_rows() {
            if vendors.value(i) == code {
                let key = store.registry.label_text(keys.value(i)).unwrap_or("").to_string();
                out.entry(key).or_default().push((from.value(i), (!to.is_null(i)).then(|| to.value(i)), ids.value(i)));
            }
        }
    }
    for spans in out.values_mut() {
        spans.sort();
    }
    Ok(out)
}

/// The registry's ticker spans by symbol: `(from, to, id)`, `to` the last
/// instant carried (none while carried), in the order of their starts.
pub type TickerSpans = BTreeMap<String, Vec<(i64, Option<i64>, u64)>>;

/// The store's [`TickerSpans`].
pub fn ticker_spans(store: &Store) -> Result<TickerSpans, DataError> {
    let mut out = TickerSpans::new();
    let Some(v) = store.registry.current("ticker", Some(REGISTRY_SOURCE)) else { return Ok(out) };
    let s = store.schema("ticker")?;
    let pos = |n: &str| s.columns.iter().position(|c| c.name == n).expect("the registry's ticker");
    for b in store.read(
        v,
        &RowFilter {
            latest_only: true,
            ..RowFilter::default()
        },
    )? {
        let ids = b.column(pos("id")).as_primitive::<arrow::datatypes::UInt64Type>();
        let from = b.column(pos("t")).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let to = b.column(pos("to")).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let symbols = b.column(pos("symbol")).as_primitive::<arrow::datatypes::UInt32Type>();
        for i in 0..b.num_rows() {
            let symbol = store.registry.label_text(symbols.value(i)).unwrap_or("").to_string();
            out.entry(symbol).or_default().push((from.value(i), (!to.is_null(i)).then(|| to.value(i)), ids.value(i)));
        }
    }
    for spans in out.values_mut() {
        spans.sort();
    }
    Ok(out)
}

/// What an ingest of keyed tables wrote: each relation's new version, and
/// the registry's ids of the source's keys.
#[derive(Clone, Debug, Default)]
pub struct Ingested {
    pub versions: BTreeMap<String, String>,
    pub ids: BTreeMap<String, u64>,
}

/// Ingests a source whose entities are named by `vendor`'s keys: the
/// security table (may be empty: then each key is its own symbol and no
/// ticker span is recorded), the contract terms it declares, and each
/// relation's rows, entity columns as text keys or as registry ids.
/// Relation names are the store's (`equity.close`); a key first seen in a
/// relation's rows becomes an instrument of that relation's class, listed
/// from its first row. The relations' versions carry `attributes` (what the
/// adapter or a reviewer states of them: `reviewed = complete`, the
/// `calendar` of the bars, D-2.1).
pub fn ingest_keyed(
    store: &mut Store,
    vendor: &str,
    securities: &[Security],
    terms: &[Terms],
    relations: &[(String, RecordBatch)],
    source: &str,
    attributes: &BTreeMap<String, String>,
) -> Result<Ingested, DataError> {
    ingest_keyed_with(store, vendor, securities, terms, relations, source, attributes, &BTreeMap::new())
}

/// The bar relations of a market held hot (07-storage.md; A-D49): the
/// `per` entry of `ingest_keyed_with` naming `storage = hot` for the
/// open, high, low, close and volume relations `relations` carries.
pub fn hot_bars(relations: &[(String, RecordBatch)]) -> BTreeMap<String, BTreeMap<String, String>> {
    relations
        .iter()
        .filter(|(name, _)| matches!(name.rsplit_once('.').map(|(_, s)| s).unwrap_or(name), "open" | "high" | "low" | "close" | "volume"))
        .map(|(name, _)| (name.clone(), BTreeMap::from([("storage".to_string(), "hot".to_string())])))
        .collect()
}

/// [`ingest_keyed`], with what the source states of some relations only:
/// a relation's version carries `attributes` and then its own `per` entry.
#[allow(clippy::too_many_arguments)]
pub fn ingest_keyed_with(
    store: &mut Store,
    vendor: &str,
    securities: &[Security],
    terms: &[Terms],
    relations: &[(String, RecordBatch)],
    source: &str,
    attributes: &BTreeMap<String, String>,
    per: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<Ingested, DataError> {
    ingest_keyed_scoped(store, vendor, securities, terms, relations, source, attributes, per, false)
}

/// [`ingest_keyed_with`] for a vendor that gives a key to one instrument
/// and later to another (Databento's `instrument_id`, an expired
/// contract's given to a new one; ERRATA E-211). A key names an instrument
/// over a span, as D-2.4 has it (`vendor_id`'s `from` and `to`):
///
/// - a security row is the instrument of its key whose span, in the store
///   or stated earlier in `securities`, overlaps its own, and a new
///   instrument where none does (under [`ingest_keyed_with`] a key is one
///   instrument, whatever the spans);
/// - a row of a relation is the instrument of its key whose span holds
///   the row's time. A key `securities` names keeps its rows inside the
///   spans it states: a row outside them is refused, naming it. A key
///   named by rows alone is the instrument whose span in the store holds
///   the row, and a new one, listed from that row, where none does;
/// - the n-th security row of a key takes the n-th of `terms` for that key.
///
/// `Ingested::ids` holds one id a key, the one assigned or read last.
#[allow(clippy::too_many_arguments)]
pub fn ingest_keyed_spans(
    store: &mut Store,
    vendor: &str,
    securities: &[Security],
    terms: &[Terms],
    relations: &[(String, RecordBatch)],
    source: &str,
    attributes: &BTreeMap<String, String>,
    per: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<Ingested, DataError> {
    ingest_keyed_scoped(store, vendor, securities, terms, relations, source, attributes, per, true)
}

/// A key's terms: its last, or under `spans` those of its n-th security.
fn terms_at<'a>(by: &BTreeMap<&str, Vec<&'a Terms>>, key: &str, nth: usize, spans: bool) -> Option<&'a Terms> {
    let of = by.get(key)?;
    of.get(nth).filter(|_| spans).or(of.last()).copied()
}

#[allow(clippy::too_many_arguments)]
fn ingest_keyed_scoped(
    store: &mut Store,
    vendor: &str,
    securities: &[Security],
    terms: &[Terms],
    relations: &[(String, RecordBatch)],
    source: &str,
    attributes: &BTreeMap<String, String>,
    per: &BTreeMap<String, BTreeMap<String, String>>,
    spans: bool,
) -> Result<Ingested, DataError> {
    let mut ids = known_ids(store, vendor)?;
    // The instruments the store holds for the vendor's keys: one a key, for
    // every time, or under `spans` one a span of a key (E-211).
    let known: KeySpans = if spans {
        known_spans(store, vendor)?
    } else {
        ids.iter().map(|(k, &id)| (k.clone(), vec![(i64::MIN, None, id)])).collect()
    };
    // New instruments, in the order the source names them: its security
    // table, then its relations' rows.
    struct New {
        key: String,
        class: String,
        from: i64,
        to: Option<i64>,
        multiplier: Option<f64>,
        commission: Option<f64>,
        // Whether a security row states its span (else it is listed from
        // its first row).
        stated: bool,
    }
    // Where an instrument is: in the store, or among the new ones.
    #[derive(Clone, Copy)]
    enum Slot {
        Id(u64),
        Fresh(usize),
    }
    let overlap = |from: i64, to: Option<i64>, a: i64, z: Option<i64>| from <= z.unwrap_or(i64::MAX) && a <= to.unwrap_or(i64::MAX);
    let mut fresh: Vec<New> = Vec::new();
    let mut fresh_of: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut terms_by: BTreeMap<&str, Vec<&Terms>> = BTreeMap::new();
    for t in terms {
        terms_by.entry(t.key.as_str()).or_default().push(t);
    }
    let terms_of = |key: &str, nth: usize| terms_at(&terms_by, key, nth, spans);
    let mut slots: Vec<Slot> = Vec::with_capacity(securities.len());
    // The spans the security rows state for each key, each with its
    // instrument.
    let mut stated: StatedSpans = BTreeMap::new();
    for (row, s) in securities.iter().enumerate() {
        let nth = {
            let of = stated.entry(s.key.as_str()).or_default();
            of.push((s.from, s.to, row));
            of.len() - 1
        };
        if let Some(&(_, _, id)) = known.get(&s.key).and_then(|v| v.iter().find(|(a, z, _)| overlap(s.from, s.to, *a, *z))) {
            slots.push(Slot::Id(id));
            continue;
        }
        let at = fresh_of
            .get(&s.key)
            .and_then(|v| v.iter().copied().find(|&i| !spans || overlap(s.from, s.to, fresh[i].from, fresh[i].to)));
        match at {
            Some(i) => {
                let n = &mut fresh[i];
                n.from = n.from.min(s.from);
                n.to = match (n.to, s.to) {
                    (Some(a), Some(b)) => Some(a.max(b)),
                    _ => None,
                };
                slots.push(Slot::Fresh(i));
            }
            None => {
                let t = terms_of(&s.key, nth);
                fresh_of.entry(s.key.clone()).or_default().push(fresh.len());
                slots.push(Slot::Fresh(fresh.len()));
                fresh.push(New {
                    key: s.key.clone(),
                    class: t.map(|t| t.class.clone()).unwrap_or_default(),
                    from: s.from,
                    to: s.to,
                    multiplier: t.and_then(|t| t.multiplier),
                    commission: t.and_then(|t| t.commission_per_contract),
                    stated: true,
                });
            }
        }
    }
    let mut converted: Vec<(String, RecordBatch)> = Vec::new();
    for (relation, batch) in relations {
        let schema = store.schema(relation)?;
        let class = schema.class.clone();
        let lay = rows::layout(&schema);
        let t_col = batch.column_by_name(&schema.columns[lay.t].name).cloned();
        let times: Option<Vec<i64>> = match &t_col {
            Some(c) => {
                let c = arrow::compute::cast(c, &DataType::Timestamp(TimeUnit::Nanosecond, None))?;
                Some(c.as_primitive::<arrow::datatypes::TimestampNanosecondType>().values().to_vec())
            }
            None => None,
        };
        let mut cols: Vec<ArrayRef> = Vec::with_capacity(batch.num_columns());
        let mut fields: Vec<Field> = Vec::with_capacity(batch.num_columns());
        for (j, f) in batch.schema().fields().iter().enumerate() {
            let col = batch.column(j);
            let spec = schema.columns.iter().find(|c| c.name == *f.name());
            let is_key = spec.is_some_and(|c| c.ty == ColumnType::Entity) && matches!(col.data_type(), DataType::Utf8 | DataType::LargeUtf8 | DataType::Dictionary(_, _));
            if !is_key {
                cols.push(col.clone());
                fields.push(f.as_ref().clone());
                continue;
            }
            let text = arrow::compute::cast(col, &DataType::Utf8)?;
            let text = text.as_string::<i32>();
            let mut out = Vec::with_capacity(text.len());
            for i in 0..text.len() {
                if text.is_null(i) {
                    out.push(None);
                    continue;
                }
                let k = text.value(i);
                let t = times.as_ref().map(|v| v[i]).unwrap_or(i64::MAX);
                let holds = |a: i64, z: Option<i64>| a <= t && t <= z.unwrap_or(i64::MAX);
                // Under `spans`, the instrument of the span the source
                // states for the row's time: one the store holds, whose
                // span there may be the shorter, or a new one.
                let named = stated.get(k).filter(|_| spans).and_then(|v| v.iter().find(|(a, z, _)| holds(*a, *z)));
                match named.map(|x| slots[x.2]) {
                    Some(Slot::Id(id)) => {
                        out.push(Some(id));
                        continue;
                    }
                    Some(Slot::Fresh(at)) => {
                        out.push(Some(u64::MAX - at as u64));
                        continue;
                    }
                    None => {}
                }
                if let Some(&(_, _, id)) = known.get(k).and_then(|v| v.iter().find(|(a, z, _)| holds(*a, *z))) {
                    out.push(Some(id));
                    continue;
                }
                let of = fresh_of.get(k).map(|v| v.as_slice()).unwrap_or(&[]);
                let at = match spans {
                    // The new instrument whose span holds the row, else the
                    // one this key's rows alone have listed.
                    true => of
                        .iter()
                        .copied()
                        .find(|&i| holds(fresh[i].from, fresh[i].to))
                        .or_else(|| of.iter().copied().find(|&i| !fresh[i].stated)),
                    false => of.first().copied(),
                };
                let at = match at {
                    Some(at) => at,
                    None if spans && stated.contains_key(k) => {
                        return Err(DataError::Identity(format!(
                            "{} row {}: the key `{}` of {} names no instrument at {}: the row lies in none of the spans stated for the key (a row is attributed through the span that holds its time, D-2.4)",
                            relation,
                            i,
                            k,
                            vendor,
                            abt_wire::scalar::Time(t).iso()
                        )))
                    }
                    None => {
                        let terms = terms_of(k, 0);
                        fresh_of.entry(k.to_string()).or_default().push(fresh.len());
                        fresh.push(New {
                            key: k.to_string(),
                            class: terms.map(|x| x.class.clone()).unwrap_or_else(|| class.clone()),
                            from: t,
                            to: None,
                            multiplier: terms.and_then(|x| x.multiplier),
                            commission: terms.and_then(|x| x.commission_per_contract),
                            stated: false,
                        });
                        fresh.len() - 1
                    }
                };
                // A key without a security row is listed from its first row.
                if !fresh[at].stated {
                    fresh[at].from = fresh[at].from.min(t);
                }
                out.push(Some(u64::MAX - at as u64));
            }
            cols.push(Arc::new(UInt64Array::from(out)));
            fields.push(Field::new(f.name(), DataType::UInt64, f.is_nullable()));
        }
        converted.push((relation.clone(), RecordBatch::try_new(Arc::new(Schema::new(fields)), cols)?));
    }
    // Keys only the terms name.
    for t in terms {
        if !known.contains_key(&t.key) && !fresh_of.contains_key(&t.key) {
            fresh_of.entry(t.key.clone()).or_default().push(fresh.len());
            fresh.push(New {
                key: t.key.clone(),
                class: t.class.clone(),
                from: i64::MIN,
                to: None,
                multiplier: t.multiplier,
                commission: t.commission_per_contract,
                stated: false,
            });
        }
    }
    // Assign ids in the order the keys were first seen, and register them.
    let mut placeholder: BTreeMap<u64, u64> = BTreeMap::new();
    let mut fresh_ids: Vec<u64> = Vec::with_capacity(fresh.len());
    for (at, n) in fresh.iter().enumerate() {
        let id = store.registry.new_id();
        ids.insert(n.key.clone(), id);
        fresh_ids.push(id);
        placeholder.insert(u64::MAX - at as u64, id);
    }
    if !fresh.is_empty() {
        let ts = |v: Vec<Option<i64>>| -> ArrayRef { Arc::new(TimestampNanosecondArray::from(v)) };
        let strs = |v: Vec<&str>| -> ArrayRef { Arc::new(StringArray::from(v)) };
        let idcol: ArrayRef = Arc::new(UInt64Array::from(fresh_ids.clone()));
        let instrument = RecordBatch::try_from_iter(vec![
            ("id", idcol.clone()),
            ("from", ts(fresh.iter().map(|n| Some(n.from)).collect())),
            ("to", ts(fresh.iter().map(|n| n.to).collect())),
            ("class", strs(fresh.iter().map(|n| n.class.as_str()).collect())),
            ("exchange", strs(fresh.iter().map(|_| "").collect())),
            ("currency", strs(fresh.iter().map(|_| "USD").collect())),
            ("multiplier", Arc::new(Float64Array::from(fresh.iter().map(|n| n.multiplier).collect::<Vec<_>>())) as ArrayRef),
            (
                "commission_per_contract",
                Arc::new(Float64Array::from(fresh.iter().map(|n| n.commission).collect::<Vec<_>>())) as ArrayRef,
            ),
        ])?;
        store.ingest("instrument", &[instrument], REGISTRY_SOURCE, BTreeMap::new())?;
        let vendor_rows = RecordBatch::try_from_iter(vec![
            ("id", idcol),
            ("from", ts(fresh.iter().map(|n| Some(n.from)).collect())),
            ("to", ts(fresh.iter().map(|n| n.to).collect())),
            ("vendor", strs(fresh.iter().map(|_| vendor).collect())),
            ("key", strs(fresh.iter().map(|n| n.key.as_str()).collect())),
        ])?;
        store.ingest("vendor_id", &[vendor_rows], REGISTRY_SOURCE, BTreeMap::new())?;
    }
    if !securities.is_empty() {
        let of: Vec<u64> = slots
            .iter()
            .map(|s| match *s {
                Slot::Id(id) => id,
                Slot::Fresh(at) => fresh_ids[at],
            })
            .collect();
        let ticker = RecordBatch::try_from_iter(vec![
            ("id", Arc::new(UInt64Array::from(of)) as ArrayRef),
            ("t", Arc::new(TimestampNanosecondArray::from(securities.iter().map(|s| s.from).collect::<Vec<_>>())) as ArrayRef),
            ("symbol", Arc::new(StringArray::from(securities.iter().map(|s| s.ticker.as_str()).collect::<Vec<_>>())) as ArrayRef),
            ("to", Arc::new(TimestampNanosecondArray::from(securities.iter().map(|s| s.to).collect::<Vec<_>>())) as ArrayRef),
        ])?;
        store.ingest("ticker", &[ticker], REGISTRY_SOURCE, BTreeMap::new())?;
    }
    // The relations, their placeholders replaced by the ids.
    let mut versions = BTreeMap::new();
    for (relation, b) in converted {
        let mut cols: Vec<ArrayRef> = Vec::with_capacity(b.num_columns());
        for c in b.columns() {
            if c.data_type() == &DataType::UInt64 {
                let a = c.as_primitive::<arrow::datatypes::UInt64Type>();
                cols.push(Arc::new(a.iter().map(|v| v.map(|v| placeholder.get(&v).copied().unwrap_or(v))).collect::<UInt64Array>()));
            } else {
                cols.push(c.clone());
            }
        }
        let b = RecordBatch::try_new(b.schema(), cols)?;
        let mut a = attributes.clone();
        a.extend(per.get(&relation).cloned().unwrap_or_default());
        // The registry's relations (a contract's terms, a chain) have one
        // current version, whatever source extended them (D-2.4).
        let into = if store.schema(&relation)?.class == "registry" { REGISTRY_SOURCE } else { source };
        let v = store.ingest(&relation, &[b], into, a)?;
        versions.insert(relation, v);
    }
    Ok(Ingested { versions, ids })
}

/// A relation a source provides with no rows (a market without
/// delistings), as a version of its own, so that a demand naming it is
/// answered (D-7.2) and reads it empty. A relation the source already holds
/// a version of is left as it is.
pub fn ingest_empty(store: &mut Store, relation: &str, source: &str, attributes: &BTreeMap<String, String>) -> Result<Option<String>, DataError> {
    if store.registry.current(relation, Some(source)).is_some() {
        return Ok(None);
    }
    let s = store.schema(relation)?;
    let input = |ty: ColumnType| match ty {
        ColumnType::Entity => DataType::UInt64,
        ColumnType::Time => DataType::Timestamp(TimeUnit::Nanosecond, None),
        ColumnType::Num => DataType::Float64,
        ColumnType::Count => DataType::Int64,
        ColumnType::Label => DataType::Utf8,
        ColumnType::Bool => DataType::Boolean,
        ColumnType::Bytes => DataType::Binary,
        ColumnType::Tick => DataType::Decimal128(18, 9),
    };
    let fields: Vec<Field> = s.columns.iter().filter(|c| c.role != Role::ReceiptTime).map(|c| Field::new(&c.name, input(c.ty), true)).collect();
    let empty = RecordBatch::new_empty(Arc::new(Schema::new(fields)));
    Ok(Some(store.ingest(relation, &[empty], source, attributes.clone())?))
}

/// The instruments of a store: id, key (of the first vendor naming it),
/// class and contract terms, from the registry's relations.
#[derive(Clone, Debug, PartialEq)]
pub struct Instrument {
    pub id: u64,
    pub key: String,
    pub class: String,
    pub from: i64,
    pub to: Option<i64>,
    pub multiplier: Option<f64>,
    pub commission_per_contract: Option<f64>,
}

/// Every instrument of the store.
pub fn instruments(store: &Store) -> Result<Vec<Instrument>, DataError> {
    let mut keys: BTreeMap<u64, String> = BTreeMap::new();
    if let Some(v) = store.registry.current("vendor_id", Some(REGISTRY_SOURCE)) {
        let s = store.schema("vendor_id")?;
        let pos = |n: &str| s.columns.iter().position(|c| c.name == n).expect("the registry's vendor_id");
        for b in store.read(
            v,
            &RowFilter {
                latest_only: true,
                ..RowFilter::default()
            },
        )? {
            let ids = b.column(pos("id")).as_primitive::<arrow::datatypes::UInt64Type>();
            let k = b.column(pos("key")).as_primitive::<arrow::datatypes::UInt32Type>();
            for i in 0..b.num_rows() {
                keys.entry(ids.value(i)).or_insert_with(|| store.registry.label_text(k.value(i)).unwrap_or("").to_string());
            }
        }
    }
    let mut out = Vec::new();
    let Some(v) = store.registry.current("instrument", Some(REGISTRY_SOURCE)) else { return Ok(out) };
    let s = store.schema("instrument")?;
    let pos = |n: &str| s.columns.iter().position(|c| c.name == n).expect("the registry's instrument");
    let mut seen = BTreeSet::new();
    for b in store.read(
        v,
        &RowFilter {
            latest_only: true,
            ..RowFilter::default()
        },
    )? {
        let ids = b.column(pos("id")).as_primitive::<arrow::datatypes::UInt64Type>();
        let from = rows::times(&b, pos("from"));
        let to = b.column(pos("to")).as_primitive::<arrow::datatypes::TimestampNanosecondType>();
        let class = b.column(pos("class")).as_primitive::<arrow::datatypes::UInt32Type>();
        let mult = rows::floats(&b, pos("multiplier"));
        let comm = rows::floats(&b, pos("commission_per_contract"));
        for i in 0..b.num_rows() {
            let id = ids.value(i);
            if !seen.insert(id) {
                continue;
            }
            out.push(Instrument {
                id,
                key: keys.get(&id).cloned().unwrap_or_else(|| id.to_string()),
                class: store.registry.label_text(class.value(i)).unwrap_or("").to_string(),
                from: from.value(i),
                to: (!to.is_null(i)).then(|| to.value(i)),
                multiplier: (!mult.is_null(i)).then(|| mult.value(i)),
                commission_per_contract: (!comm.is_null(i)).then(|| comm.value(i)),
            });
        }
    }
    out.sort_by_key(|x| x.id);
    Ok(out)
}

/// A boolean column of `n` values (for adapters building tables).
pub fn bools(v: Vec<bool>) -> ArrayRef {
    Arc::new(BooleanArray::from(v))
}

/// The roles of a relation's columns, for adapters that map by name.
pub fn column_roles(store: &Store, relation: &str) -> Result<Vec<(String, ColumnType, Role)>, DataError> {
    Ok(store.schema(relation)?.columns.iter().map(|c| (c.name.clone(), c.ty, c.role)).collect())
}
