//! The query forms (D-4, P-3.2): typed requests over a view, each a
//! deterministic function of (view, as-of sequence, receipt filter,
//! arguments) (Proposition D-4.2). Answers are Arrow tables in the
//! relation's schema, labels as dictionaries, `seq` appended on request,
//! the latest admitted revision of each fact unless all are asked for.

use std::collections::BTreeMap;
use std::sync::Arc;

use abt_wire::generated::abt::wire::{Atom, ColumnType, Constant, ConstantKind, ExplainResponse, Identity, Op, Predicate, QueryForm, RelationSchema, Scan, View};
use arrow::array::{Array, ArrayRef, AsArray, BooleanArray, DictionaryArray, Int64Array, RecordBatch, StringArray, TimestampNanosecondArray, UInt32Array};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};

use crate::error::DataError;
use crate::rows::{self, layout, stored_schema};
use crate::store::{RowFilter, Store};

/// The versions a view reads, by relation (D-4: a version list or a
/// binding, with an as-of sequence number).
#[derive(Clone, Debug, Default)]
pub struct ResolvedView {
    pub versions: BTreeMap<String, String>,
    pub as_of_seq: Option<u64>,
}

impl ResolvedView {
    /// A view of the store: explicit versions, else a stored binding's.
    /// A relation the view does not name is read at its current version
    /// (the transitional resolver of M-2: every relation at its current
    /// version, docs/spec/05-migration.md).
    pub fn of(store: &Store, view: Option<&View>) -> Result<ResolvedView, DataError> {
        let mut out = ResolvedView::default();
        if let Some(v) = view {
            out.as_of_seq = v.as_of_seq;
            if let Some(b) = &v.binding {
                let binding = store.registry.binding(b).ok_or_else(|| DataError::NotFound(format!("no binding {}", b)))?;
                for p in binding.pairs.unwrap_or_default() {
                    out.versions.insert(p.relation, p.version);
                }
            }
            for p in v.versions.clone().unwrap_or_default() {
                out.versions.insert(p.relation, p.version);
            }
        }
        Ok(out)
    }

    /// The version of a relation in the view.
    pub fn version(&self, store: &Store, relation: &str) -> Result<String, DataError> {
        if let Some(v) = self.versions.get(relation) {
            return Ok(v.clone());
        }
        store
            .registry
            .current(relation, None)
            .map(|v| v.to_string())
            .ok_or_else(|| DataError::UnknownRelation(relation.to_string()))
    }
}

/// An identity's key in the store (an entity id, or a label's code).
fn identity_key(store: &Store, id: &Identity) -> Result<u64, DataError> {
    let v = id.values.first().ok_or_else(|| DataError::Malformed("an empty identity".into()))?;
    Ok(match v.kind {
        ConstantKind::Entity | ConstantKind::Count => v.int as u64,
        ConstantKind::Label => store.registry.label_code(v.text.as_deref().unwrap_or("")).map(|c| c as u64).unwrap_or(u64::MAX),
        _ => return Err(DataError::Malformed("an identity is an entity or a label".into())),
    })
}

/// A constant as an i128 for comparison with a stored column: times and
/// counts as integers, labels as codes; floats are compared apart.
fn constant_int(store: &Store, c: &Constant) -> Option<i128> {
    match c.kind {
        ConstantKind::Entity | ConstantKind::Count | ConstantKind::Time => Some(c.int as i128),
        ConstantKind::Label => store.registry.label_code(c.text.as_deref().unwrap_or("")).map(|x| x as i128).or(Some(-1)),
        ConstantKind::Bool => Some(c.int as i128),
        ConstantKind::Num => None,
    }
}

/// Definition D-4.1: a conjunction of disjunctions of atoms over the
/// relation's columns; no joins, no arithmetic.
fn predicate_mask(store: &Store, s: &RelationSchema, b: &RecordBatch, p: &Predicate) -> Result<BooleanArray, DataError> {
    let n = b.num_rows();
    let mut keep = vec![true; n];
    for d in p.all.clone().unwrap_or_default() {
        let mut any = vec![false; n];
        for a in &d.atoms {
            let m = atom_mask(store, s, b, a)?;
            for i in 0..n {
                any[i] |= m[i];
            }
        }
        for i in 0..n {
            keep[i] &= any[i];
        }
    }
    Ok(BooleanArray::from(keep))
}

fn atom_mask(store: &Store, s: &RelationSchema, b: &RecordBatch, a: &Atom) -> Result<Vec<bool>, DataError> {
    let ci = s
        .columns
        .iter()
        .position(|c| c.name == a.column)
        .ok_or_else(|| DataError::Malformed(format!("`{}` has no column `{}`", s.name, a.column)))?;
    let col = b.column(ci);
    let ty = s.columns[ci].ty;
    let values = a.values.clone().unwrap_or_default();
    let n = b.num_rows();
    if a.op == Op::IsNull {
        return Ok((0..n).map(|i| col.is_null(i)).collect());
    }
    let cmp = |x: std::cmp::Ordering| -> bool {
        match a.op {
            Op::Eq | Op::In => x.is_eq(),
            Op::Ne => x.is_ne(),
            Op::Lt => x.is_lt(),
            Op::Le => x.is_le(),
            Op::Gt => x.is_gt(),
            Op::Ge => x.is_ge(),
            Op::IsNull => false,
        }
    };
    // The constants as the integers a stored column is compared with, found
    // once for the batch (a label's code is a lookup of its text); a number
    // has none. An `=` or `in` of many is a set: compared one by one, an
    // `in` of a list's three thousand members cost that many comparisons a
    // row.
    let ints: Vec<Option<i128>> = values.iter().map(|v| constant_int(store, v)).collect();
    let among: Option<std::collections::HashSet<i128>> = (matches!(a.op, Op::Eq | Op::In) && ints.len() > 8).then(|| ints.iter().flatten().copied().collect());
    let out = (0..n)
        .map(|i| {
            if col.is_null(i) {
                return false;
            }
            if let Some(among) = &among {
                let x: Option<i128> = match ty {
                    ColumnType::Entity => Some(col.as_primitive::<arrow::datatypes::UInt64Type>().value(i) as i128),
                    ColumnType::Time => Some(col.as_primitive::<arrow::datatypes::TimestampNanosecondType>().value(i) as i128),
                    ColumnType::Count => Some(col.as_primitive::<arrow::datatypes::Int64Type>().value(i) as i128),
                    ColumnType::Label => Some(col.as_primitive::<arrow::datatypes::UInt32Type>().value(i) as i128),
                    ColumnType::Bool => Some(col.as_boolean().value(i) as i128),
                    ColumnType::Num | ColumnType::Tick | ColumnType::Bytes => None,
                };
                if let Some(x) = x {
                    return among.contains(&x);
                }
            }
            values.iter().zip(&ints).any(|(v, int)| {
                let ord = match ty {
                    // A tick answer (ST-10.4) compares its decimal view.
                    ColumnType::Num if matches!(col.data_type(), DataType::Decimal128(_, _)) => {
                        let DataType::Decimal128(_, scale) = col.data_type() else { return false };
                        let x = col.as_primitive::<arrow::datatypes::Decimal128Type>().value(i);
                        let c = if v.kind == ConstantKind::Num { v.num } else { v.int as f64 };
                        abt_agg::exact::tick_to_f64(x, *scale as u32).partial_cmp(&c)
                    }
                    ColumnType::Num => {
                        let x = col.as_primitive::<arrow::datatypes::Float64Type>().value(i);
                        let c = if v.kind == ConstantKind::Num { v.num } else { v.int as f64 };
                        x.partial_cmp(&c)
                    }
                    _ => {
                        let x: i128 = match ty {
                            ColumnType::Entity => col.as_primitive::<arrow::datatypes::UInt64Type>().value(i) as i128,
                            ColumnType::Time => col.as_primitive::<arrow::datatypes::TimestampNanosecondType>().value(i) as i128,
                            ColumnType::Count => col.as_primitive::<arrow::datatypes::Int64Type>().value(i) as i128,
                            ColumnType::Label => col.as_primitive::<arrow::datatypes::UInt32Type>().value(i) as i128,
                            ColumnType::Bool => col.as_boolean().value(i) as i128,
                            ColumnType::Tick => {
                                let DataType::Decimal128(_, scale) = col.data_type() else { return false };
                                let x = col.as_primitive::<arrow::datatypes::Decimal128Type>().value(i);
                                let c = if v.kind == ConstantKind::Num { v.num } else { v.int as f64 };
                                return (x as f64 / 10f64.powi(*scale as i32)).partial_cmp(&c).is_some_and(cmp);
                            }
                            ColumnType::Bytes | ColumnType::Num => return false,
                        };
                        int.map(|c| x.cmp(&c))
                    }
                };
                ord.is_some_and(cmp)
            })
        })
        .collect();
    Ok(out)
}

/// What a form reads: the relation, its rows' filter, and what it makes of
/// them.
fn plan(store: &Store, form: &QueryForm, r_max: Option<i64>, as_of: Option<u64>) -> Result<(String, RowFilter), DataError> {
    let mut f = RowFilter {
        r_max,
        as_of_seq: as_of,
        latest_only: true,
        ..RowFilter::default()
    };
    let relation = match form {
        QueryForm::Point(p) => {
            f.t0 = Some(p.t);
            f.t1 = Some(p.t);
            f.identity = p.identity.as_ref().map(|i| identity_key(store, i)).transpose()?.map(|k| vec![k]);
            p.relation.clone()
        }
        QueryForm::Latest(p) => {
            f.t1 = Some(p.t_max);
            f.identity = p.identity.as_ref().map(|i| identity_key(store, i)).transpose()?.map(|k| vec![k]);
            p.relation.clone()
        }
        QueryForm::Series(p) => {
            f.t0 = Some(p.t0);
            f.t1 = Some(p.t1);
            f.identity = p.identity.as_ref().map(|i| identity_key(store, i)).transpose()?.map(|k| vec![k]);
            p.relation.clone()
        }
        QueryForm::Section(p) => {
            f.t0 = Some(p.t);
            f.t1 = Some(p.t);
            p.relation.clone()
        }
        QueryForm::Scan(p) => {
            f.t0 = Some(p.t0);
            f.t1 = Some(p.t1);
            p.relation.clone()
        }
        QueryForm::Exists(p) => {
            f.t0 = Some(p.t0);
            f.t1 = Some(p.t1);
            p.relation.clone()
        }
        QueryForm::CountRows(p) => {
            f.t0 = Some(p.t0);
            f.t1 = Some(p.t1);
            p.relation.clone()
        }
        QueryForm::Distinct(p) => {
            f.t0 = Some(p.t0);
            f.t1 = Some(p.t1);
            p.relation.clone()
        }
        QueryForm::Catalog(p) => p.relation.clone(),
        QueryForm::Chain(_) => String::new(),
    };
    // A scan whose predicate keeps some instruments reads theirs alone
    // (E-120): a hot version their blocks, a partition through its index;
    // the predicate still applies.
    if let (QueryForm::Scan(sc), None) = (form, &f.identity) {
        if let (Some(p), Ok(schema)) = (sc.predicate.as_deref(), store.schema(&relation)) {
            f.identity = entity_ids(&schema, p);
        }
    }
    Ok((relation, f))
}

/// The instruments a predicate keeps when one of its conjuncts is an
/// `=` or `in` of entities on the relation's entity column, sorted.
fn entity_ids(schema: &RelationSchema, p: &Predicate) -> Option<Vec<u64>> {
    let entity = schema.columns.iter().find(|c| c.role == abt_wire::generated::abt::wire::Role::Entity)?;
    p.all.iter().flatten().find_map(|d| match d.atoms.as_slice() {
        [a] if a.column == entity.name && matches!(a.op, Op::Eq | Op::In) => {
            let values = a.values.as_ref()?;
            if values.iter().any(|v| v.kind != ConstantKind::Entity) {
                return None;
            }
            let mut ids: Vec<u64> = values.iter().map(|v| v.int as u64).collect();
            ids.sort_unstable();
            ids.dedup();
            Some(ids)
        }
        _ => None,
    })
}

/// `Distinct` over a version read one bucket at a time in time order: each
/// value's first row, in (t, identity) order as the whole read gives it,
/// answered as the column's values (E-120).
fn distinct_by_bucket(
    store: &Store,
    version: &str,
    schema: &abt_wire::generated::abt::wire::RelationSchema,
    filter: &crate::store::RowFilter,
    d: &abt_wire::generated::abt::wire::Distinct,
) -> Result<Answered, DataError> {
    let ci = schema
        .columns
        .iter()
        .position(|c| c.name == d.column)
        .ok_or_else(|| DataError::Malformed(format!("`{}` has no column `{}`", schema.name, d.column)))?;
    let m = store.manifest(version)?;
    let mut spans: Vec<(i64, i64)> = m
        .partitions
        .iter()
        .filter(|p| !(filter.t0.is_some_and(|t0| p.t_max < t0) || filter.t1.is_some_and(|t1| p.t_min > t1)))
        .map(|p| (p.t_min, p.t_max))
        .collect();
    spans.sort_unstable();
    spans.dedup();
    let mut seen = std::collections::BTreeSet::new();
    let mut picked: Vec<RecordBatch> = Vec::new();
    let mut converter: Option<arrow::row::RowConverter> = None;
    for (t_min, t_max) in spans {
        let f = crate::store::RowFilter {
            t0: Some(filter.t0.map_or(t_min, |t0| t0.max(t_min))),
            t1: Some(filter.t1.map_or(t_max, |t1| t1.min(t_max))),
            ..filter.clone()
        };
        for b in store.read(version, &f)? {
            let col = b.column(ci).clone();
            let conv = match &converter {
                Some(c) => c,
                None => converter.insert(arrow::row::RowConverter::new(vec![arrow::row::SortField::new(col.data_type().clone())])?),
            };
            let keys = conv.convert_columns(std::slice::from_ref(&col))?;
            let keep: Vec<u32> = (0..col.len()).filter(|&i| seen.insert(keys.row(i).as_ref().to_vec())).map(|i| i as u32).collect();
            if !keep.is_empty() {
                picked.push(arrow::compute::take_record_batch(&b, &arrow::array::UInt32Array::from(keep))?);
            }
        }
    }
    let stored = stored_schema(schema);
    let layout_schema = picked.first().map(|b| b.schema()).unwrap_or_else(|| stored.clone());
    let rows = rows::concat(&layout_schema, &picked)?;
    let ans = rows::answer(schema, &rows, store.registry.labels(), false)?;
    let col = ans.column(ci).clone();
    let out = Arc::new(Schema::new(vec![Field::new(&d.column, col.data_type().clone(), true)]));
    Ok((out.clone(), vec![RecordBatch::try_new(out, vec![col])?]))
}

fn predicate_of(form: &QueryForm) -> Option<&Predicate> {
    match form {
        QueryForm::Scan(p) => p.predicate.as_deref(),
        QueryForm::Exists(p) => p.predicate.as_deref(),
        QueryForm::CountRows(p) => p.predicate.as_deref(),
        QueryForm::Catalog(p) => p.predicate.as_deref(),
        _ => None,
    }
}

/// A query's answer and its schema.
pub type Answered = (SchemaRef, Vec<RecordBatch>);

/// `distinct` answered from the column alone (`store_columns`): a version's
/// event time, or a label of the key of a Parquet version. `None` for
/// another column, and where the column read declines.
fn distinct_from_column(store: &Store, version: &str, schema: &RelationSchema, filter: &RowFilter, d: &abt_wire::generated::abt::wire::Distinct) -> Result<Option<Answered>, DataError> {
    let Some(ci) = schema.columns.iter().position(|c| c.name == d.column) else { return Ok(None) };
    let col: ArrayRef = if ci == layout(schema).t && schema.columns[ci].ty == ColumnType::Time {
        let Some(times) = store.distinct_times(version, filter)? else { return Ok(None) };
        Arc::new(TimestampNanosecondArray::from(times).with_timezone("UTC"))
    } else {
        let Some(codes) = store.distinct_codes(version, filter, ci)? else { return Ok(None) };
        let keys = match codes.iter().copied().collect::<Option<Vec<u32>>>() {
            Some(all) => UInt32Array::from(all),
            None => UInt32Array::from(codes),
        };
        // The dictionary an answer's labels are read through (`rows::answer`).
        let labels: ArrayRef = Arc::new(StringArray::from(store.registry.labels().to_vec()));
        Arc::new(DictionaryArray::<arrow::datatypes::UInt32Type>::try_new(keys, labels)?)
    };
    let out = Arc::new(Schema::new(vec![Field::new(&d.column, col.data_type().clone(), true)]));
    Ok(Some((out.clone(), vec![RecordBatch::try_new(out, vec![col])?])))
}

/// A scan that names its columns, over a Parquet version, answered from
/// those columns, its predicate's, and the time and key that tell a fact's
/// latest revision (`Store::read_columns`). `None` when the scan names no
/// column or one the relation has not, when it needs every column anyway
/// (the row read keeps what it decodes resident for the next reader), and
/// where the column read declines.
fn scan_from_columns(store: &Store, version: &str, schema: &RelationSchema, filter: &RowFilter, sc: &Scan) -> Result<Option<Answered>, DataError> {
    let Some(wanted) = &sc.columns else { return Ok(None) };
    let lay = layout(schema);
    let mut columns: std::collections::BTreeSet<usize> = std::iter::once(lay.t).chain(lay.key.iter().copied()).collect();
    let atoms = sc.predicate.iter().flat_map(|p| p.all.iter().flatten()).flat_map(|d| d.atoms.iter().map(|a| &a.column));
    for name in wanted.iter().chain(atoms) {
        let Some(ci) = schema.columns.iter().position(|c| c.name == *name) else { return Ok(None) };
        columns.insert(ci);
    }
    if columns.len() == schema.columns.len() {
        return Ok(None);
    }
    let columns: Vec<usize> = columns.into_iter().collect();
    let Some(mut rows) = store.read_columns(version, filter, &columns)? else { return Ok(None) };
    // The relation as the columns read: what the predicate and the answer
    // find their columns in.
    let narrow = RelationSchema {
        columns: columns.iter().map(|&c| schema.columns[c].clone()).collect(),
        ..schema.clone()
    };
    if let Some(p) = sc.predicate.as_deref() {
        rows = arrow::compute::filter_record_batch(&rows, &predicate_mask(store, &narrow, &rows, p)?)?;
    }
    let ans = rows::answer(&narrow, &rows, store.registry.labels(), false)?;
    let idx: Vec<usize> = wanted
        .iter()
        .map(|c| ans.schema().index_of(c).map_err(|_| DataError::Malformed(format!("`{}` has no column `{}`", schema.name, c))))
        .collect::<Result<_, _>>()?;
    let projected = ans.project(&idx)?;
    Ok(Some((projected.schema(), vec![projected])))
}

/// Whether a predicate keeps no row of a version, told with no row read
/// (E-139): one of its conjuncts is made of `<` and `<=` comparisons of
/// number columns with constants that every value of the column is above
/// (`Store::least_value`, over every row the version holds in the window's
/// partitions, so under any cut by receipt or sequence too). A row whose
/// value is null or not a number passes no comparison, so the bound need
/// not count it. False wherever it cannot be told, and for a predicate
/// naming a column the relation has not, which the row read refuses.
fn keeps_no_row(store: &Store, version: &str, schema: &RelationSchema, filter: &RowFilter, p: &Predicate) -> Result<bool, DataError> {
    let position = |name: &str| schema.columns.iter().position(|c| c.name == name);
    let conjuncts = p.all.as_deref().unwrap_or_default();
    if conjuncts.iter().flat_map(|d| &d.atoms).any(|a| position(&a.column).is_none()) {
        return Ok(false);
    }
    let mut least: BTreeMap<usize, Option<f64>> = BTreeMap::new();
    for d in conjuncts {
        if d.atoms.is_empty() || d.atoms.iter().any(|a| !matches!(a.op, Op::Lt | Op::Le) || a.values.as_ref().is_none_or(|v| v.is_empty())) {
            continue;
        }
        let mut none = true;
        for a in &d.atoms {
            let Some(ci) = position(&a.column) else { return Ok(false) };
            let floor = match least.get(&ci) {
                Some(known) => *known,
                None => *least.entry(ci).or_insert(store.least_value(version, filter, ci)?),
            };
            // `x <= c` fails for every `x` at or above a floor above `c`;
            // `x < c` for a floor at or above `c`.
            let above = |v: &Constant| {
                let c = if v.kind == ConstantKind::Num { v.num } else { v.int as f64 };
                floor.is_some_and(|l| if a.op == Op::Le { l > c } else { l >= c })
            };
            if !a.values.iter().flatten().all(above) {
                none = false;
                break;
            }
        }
        if none {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A query's answer made without the relation's rows read: a predicate
/// seen to keep no row (`keeps_no_row`) answered as the row read answers
/// one that kept none, and, from the columns a query needs
/// (`store_columns`), `distinct` of an event time or of a key label and a
/// scan that names its columns. `None` for any other query and wherever
/// such an answer cannot be sure to equal the row read's; the answer, when
/// there is one, is `execute_rows`'s.
pub fn shortcut(store: &Store, view: &ResolvedView, form: &QueryForm, r_max: Option<i64>, with_seq: bool) -> Result<Option<Answered>, DataError> {
    if !matches!(form, QueryForm::Distinct(_) | QueryForm::Scan(_) | QueryForm::Exists(_) | QueryForm::CountRows(_)) {
        return Ok(None);
    }
    let (relation, filter) = plan(store, form, r_max, view.as_of_seq)?;
    let version = view.version(store, &relation)?;
    let schema = store.manifest(&version)?.schema;
    from_columns(store, &version, &schema, &filter, form, with_seq, false)
}

/// `ticks` says the answer's number columns are decimals (a hot version
/// asked for its ticks): the read alone knows their type, so no answer is
/// made here of a predicate that keeps no row.
fn from_columns(store: &Store, version: &str, schema: &RelationSchema, filter: &RowFilter, form: &QueryForm, with_seq: bool, ticks: bool) -> Result<Option<Answered>, DataError> {
    if let (QueryForm::Scan(_) | QueryForm::Exists(_) | QueryForm::CountRows(_), Some(p), false) = (form, predicate_of(form), ticks) {
        if keeps_no_row(store, version, schema, filter, p)? {
            return made_of(store, schema, &layout(schema), form, Vec::new(), with_seq).map(Some);
        }
    }
    match form {
        QueryForm::Distinct(d) => distinct_from_column(store, version, schema, filter, d),
        // An answer with `seq` reads it of every row.
        QueryForm::Scan(sc) if !with_seq => scan_from_columns(store, version, schema, filter, sc),
        _ => Ok(None),
    }
}

/// Answers a query: its schema and batches; `ticks` asks for a hot
/// relation's tick columns as `Decimal128(18, s)` (ST-10.4).
pub fn execute(store: &Store, view: &ResolvedView, form: &QueryForm, r_max: Option<i64>, with_seq: bool, ticks: bool) -> Result<Answered, DataError> {
    answer(store, view, form, r_max, with_seq, ticks, true, false)
}

/// `execute` of a `series`, a `scan` or a `catalog` asked for its changes
/// (D-4.1 `changes`, 08-levels L-7.7): the rows at which an instrument's
/// values change, the rows that repeat the row before them left out
/// (`changes::of`). Another form has no rows to leave out and is refused.
pub fn execute_changes(store: &Store, view: &ResolvedView, form: &QueryForm, r_max: Option<i64>, with_seq: bool, ticks: bool) -> Result<Answered, DataError> {
    if !matches!(form, QueryForm::Series(_) | QueryForm::Scan(_) | QueryForm::Catalog(_)) {
        return Err(DataError::Malformed("`changes` is asked of a `series`, a `scan` or a `catalog`".into()));
    }
    answer(store, view, form, r_max, with_seq, ticks, true, true)
}

/// `execute` with every answer made from the relation's rows as they are
/// read, no column read taken: what `shortcut`'s answers are held equal to.
pub fn execute_rows(store: &Store, view: &ResolvedView, form: &QueryForm, r_max: Option<i64>, with_seq: bool, ticks: bool) -> Result<Answered, DataError> {
    answer(store, view, form, r_max, with_seq, ticks, false, false)
}

#[allow(clippy::too_many_arguments)]
fn answer(store: &Store, view: &ResolvedView, form: &QueryForm, r_max: Option<i64>, with_seq: bool, ticks: bool, columns: bool, changes: bool) -> Result<Answered, DataError> {
    if let QueryForm::Chain(c) = form {
        let (schema, batches, _) = crate::options::chain(store, view, c, r_max)?;
        return Ok((schema, batches));
    }
    let (relation, filter) = plan(store, form, r_max, view.as_of_seq)?;
    if let QueryForm::Catalog(_) = form {
        if store.schema(&relation)?.class != "registry" {
            return Err(DataError::Malformed(format!("`catalog` reads the registry's relations; `{}` is not one", relation)));
        }
    }
    let version = view.version(store, &relation)?;
    let schema = store.manifest(&version)?.schema;
    // An answer made from columns has not the rows `changes` compares.
    if columns && !changes {
        if let Some(answered) = from_columns(store, &version, &schema, &filter, form, with_seq, ticks && store.is_hot(&version))? {
            return Ok(answered);
        }
    }
    // A column's distinct values, bucket by bucket: only the values seen
    // are kept (E-120). Read whole, the membership of every list in a store
    // of every US equity (183 million rows) held three copies of itself in
    // the service, past 20 GB, at each run's binding.
    if let QueryForm::Distinct(d) = form {
        return distinct_by_bucket(store, &version, &schema, &filter, d);
    }
    let lay = layout(&schema);
    // `latest` of an identity that fixes the key reads back from `t_max` to
    // the first bucket holding its rows; any other read takes the range.
    let newest = matches!(form, QueryForm::Latest(_)) && filter.identity.is_some() && lay.key.len() == lay.identity.len();
    let mut parts = if ticks && store.is_hot(&version) {
        store.read_ticks(&version, &filter)?.1
    } else if newest {
        store.read_newest(&version, &filter)?
    } else {
        store.read(&version, &filter)?
    };
    if let Some(p) = predicate_of(form) {
        parts = parts
            .iter()
            .map(|b| Ok(arrow::compute::filter_record_batch(b, &predicate_mask(store, &schema, b, p)?)?))
            .collect::<Result<_, DataError>>()?;
    }
    if changes {
        parts = crate::changes::of(&schema, &lay, parts)?;
    }
    made_of(store, &schema, &lay, form, parts, with_seq)
}

/// A form's answer made of the rows read for it, its predicate applied
/// (none, for a predicate that keeps no row).
fn made_of(store: &Store, schema: &RelationSchema, lay: &rows::Layout, form: &QueryForm, parts: Vec<RecordBatch>, with_seq: bool) -> Result<Answered, DataError> {
    // A tick answer carries its own column types (Decimal128 for Num).
    let layout_schema = parts.first().map(|b| b.schema()).unwrap_or_else(|| stored_schema(schema));
    let all = rows::concat(&layout_schema, &parts)?;
    let rows = match form {
        QueryForm::Latest(_) if all.num_rows() > 0 => {
            // The greatest t ≤ t_max per fact key: rows are in (t, key) order,
            // so each key's last row.
            let cols: Vec<ArrayRef> = lay.key.iter().map(|&c| all.column(c).clone()).collect();
            let mut last: BTreeMap<Vec<u8>, usize> = BTreeMap::new();
            if cols.is_empty() {
                last.insert(Vec::new(), all.num_rows() - 1);
            } else {
                let conv = arrow::row::RowConverter::new(cols.iter().map(|c| arrow::row::SortField::new(c.data_type().clone())).collect())?;
                let keys = conv.convert_columns(&cols)?;
                for i in 0..all.num_rows() {
                    last.insert(keys.row(i).as_ref().to_vec(), i);
                }
            }
            let mut keep: Vec<u32> = last.values().map(|&i| i as u32).collect();
            keep.sort_unstable();
            arrow::compute::take_record_batch(&all, &arrow::array::UInt32Array::from(keep))?
        }
        _ => all,
    };
    match form {
        QueryForm::Exists(_) => {
            let schema = Arc::new(Schema::new(vec![Field::new("exists", DataType::Boolean, false)]));
            let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(BooleanArray::from(vec![rows.num_rows() > 0])) as ArrayRef])?;
            Ok((schema, vec![b]))
        }
        QueryForm::CountRows(_) => {
            let schema = Arc::new(Schema::new(vec![Field::new("count", DataType::Int64, false)]));
            let b = RecordBatch::try_new(schema.clone(), vec![Arc::new(Int64Array::from(vec![rows.num_rows() as i64])) as ArrayRef])?;
            Ok((schema, vec![b]))
        }
        QueryForm::Distinct(d) => {
            let ci = schema
                .columns
                .iter()
                .position(|c| c.name == d.column)
                .ok_or_else(|| DataError::Malformed(format!("`{}` has no column `{}`", schema.name, d.column)))?;
            let ans = rows::answer(schema, &rows, store.registry.labels(), false)?;
            let col = ans.column(ci).clone();
            let field = Field::new(&d.column, col.data_type().clone(), true);
            // Distinct values in their first-seen order, which is (t, identity) order.
            let mut seen = std::collections::BTreeSet::new();
            let mut keep = Vec::new();
            let conv = arrow::row::RowConverter::new(vec![arrow::row::SortField::new(col.data_type().clone())])?;
            let keys = conv.convert_columns(std::slice::from_ref(&col))?;
            for i in 0..col.len() {
                if seen.insert(keys.row(i).as_ref().to_vec()) {
                    keep.push(i as u32);
                }
            }
            let picked = arrow::compute::take(&col, &arrow::array::UInt32Array::from(keep), None)?;
            let schema = Arc::new(Schema::new(vec![field]));
            Ok((schema.clone(), vec![RecordBatch::try_new(schema, vec![picked])?]))
        }
        QueryForm::Scan(sc) if sc.columns.is_some() => {
            let ans = rows::answer(schema, &rows, store.registry.labels(), with_seq)?;
            let wanted = sc.columns.clone().unwrap_or_default();
            let idx: Vec<usize> = wanted
                .iter()
                .map(|c| ans.schema().index_of(c).map_err(|_| DataError::Malformed(format!("`{}` has no column `{}`", schema.name, c))))
                .collect::<Result<_, _>>()?;
            let projected = ans.project(&idx)?;
            Ok((projected.schema(), vec![projected]))
        }
        _ => {
            let ans = rows::answer(schema, &rows, store.registry.labels(), with_seq)?;
            Ok((ans.schema(), vec![ans]))
        }
    }
}

/// The estimate of a query (D-4.1 `explain`): rows and bytes read, the
/// partitions touched, whether a chain query found its chain indexed.
pub fn explain(store: &Store, view: &ResolvedView, form: &QueryForm) -> Result<ExplainResponse, DataError> {
    if let QueryForm::Chain(c) = form {
        let ids = crate::options::chain_ids(store, view, c.underlying, c.t, None)?;
        return Ok(ExplainResponse {
            rows: ids.as_ref().map(|v| v.len() as u64).unwrap_or(0),
            bytes: 0,
            partitions: 0,
            cached: false,
            unresolved: ids.is_none(),
        });
    }
    let (relation, f) = plan(store, form, None, view.as_of_seq)?;
    let version = view.version(store, &relation)?;
    let m = store.manifest(&version)?;
    let mut rows_est = 0u64;
    let mut parts = 0u64;
    let mut bytes = 0u64;
    for p in &m.partitions {
        if f.t0.is_some_and(|t0| p.t_max < t0) || f.t1.is_some_and(|t1| p.t_min > t1) {
            continue;
        }
        parts += 1;
        rows_est += p.rows;
        bytes += std::fs::metadata(store.root().join(&p.file)).map(|m| m.len()).unwrap_or(0);
    }
    Ok(ExplainResponse {
        rows: rows_est,
        bytes,
        partitions: parts,
        cached: false,
        unresolved: false,
    })
}
