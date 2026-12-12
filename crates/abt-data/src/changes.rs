//! The rows at which a fact changes (D-4.1 `changes`; 08-levels L-7.7).
//!
//! A relation that holds one row a label of a fact that seldom changes (a
//! futures root's contract and adjustment: one row a bar, changing at a
//! roll) is read by a caller that asks which values held when, not for
//! every label they held at. Of the rows a query answers, `of` leaves out
//! a row that repeats the row before it of the same instrument: the same
//! values, received no earlier, at a later time. What is left answers, at
//! every instant and under every receipt bound, the values the whole does
//! (Theorem L-7.7), and `changes` is a leave to drop those rows, not a
//! duty: an answer the rule cannot be applied to is given whole.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

use abt_wire::generated::abt::wire::{ColumnType, RelationSchema};
use arrow::array::{Array, ArrayRef, AsArray, BooleanArray, RecordBatch, UInt32Array};
use arrow::row::{OwnedRow, RowConverter, SortField};

use crate::error::DataError;
use crate::rows::{self, Layout};

/// The rows compared at a time: the answer of a query is one batch of
/// every row (`Store::read` under `latest_only`), and a row is held
/// against the row before it through a gather of this many.
const SLICE: usize = 1 << 16;

/// An instrument's id hashed by one multiplication: the map is asked once a
/// row.
#[derive(Default)]
struct IdHasher(u64);

impl Hasher for IdHasher {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(*b)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u64(&mut self, v: u64) {
        self.0 = v.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

type ById<V> = HashMap<u64, V, BuildHasherDefault<IdHasher>>;

/// The last row read of an instrument: what its next row is held against.
struct Last {
    t: i64,
    r: i64,
    values: OwnedRow,
}

const NONE: u32 = u32::MAX;

/// `parts` (stored rows in the order they are answered) without the rows
/// that repeat the row before them of the same instrument. A row is left
/// out when that row has the same value in every column but the time, the
/// receipt and the sequence number (a missing value equal to a missing one,
/// a number by its bits), was received no later, and is of an earlier time.
///
/// Given whole: a relation whose facts are not keyed by one instrument
/// column, one without a value column, and an answer in which an
/// instrument's rows are not in time order (the row before would not be
/// the one a reader sorting by time holds it against).
pub fn of(schema: &RelationSchema, lay: &Layout, parts: Vec<RecordBatch>) -> Result<Vec<RecordBatch>, DataError> {
    let entity = match lay.key.as_slice() {
        [e] if schema.columns[*e].ty == ColumnType::Entity => *e,
        _ => return Ok(parts),
    };
    let values: Vec<usize> = (0..schema.columns.len()).filter(|&c| c != lay.t && Some(c) != lay.r && c != entity).collect();
    let Some(first) = parts.iter().find(|b| b.num_rows() > 0) else { return Ok(parts) };
    if values.is_empty() {
        return Ok(parts);
    }
    let conv = RowConverter::new(values.iter().map(|&c| SortField::new(first.column(c).data_type().clone())).collect())?;
    let mut last: ById<Last> = ById::default();
    let mut out = Vec::new();
    for part in &parts {
        let mut from = 0;
        while from < part.num_rows() {
            let b = part.slice(from, SLICE.min(part.num_rows() - from));
            from += b.num_rows();
            let n = b.num_rows();
            let ids = b.column(entity).as_primitive::<arrow::datatypes::UInt64Type>();
            let ts = rows::times(&b, lay.t);
            let rs = lay.r.map(|r| rows::times(&b, r));
            let receipt = |i: usize| rs.map_or(ts.value(i), |a| a.value(i));
            // Each row's row before in this slice, and the rows that have
            // none here: the first of their instrument in it.
            let mut at: ById<u32> = ById::default();
            let mut prev = vec![NONE; n];
            let mut firsts: Vec<u32> = Vec::new();
            for (i, p) in prev.iter_mut().enumerate() {
                match at.insert(ids.value(i), i as u32) {
                    Some(before) => *p = before,
                    None => firsts.push(i as u32),
                }
            }
            let gather = UInt32Array::from(prev.iter().map(|&p| (p != NONE).then_some(p)).collect::<Vec<_>>());
            let mut same: Option<BooleanArray> = None;
            for &c in &values {
                let col = b.column(c);
                let before = arrow::compute::take(col.as_ref(), &gather, None)?;
                let eq = arrow::compute::kernels::cmp::not_distinct(col, &before)?;
                same = Some(match same {
                    Some(s) => arrow::compute::and(&s, &eq)?,
                    None => eq,
                });
            }
            let same = same.expect("a relation with a value column");
            let mut keep = vec![true; n];
            let mut left_out = 0usize;
            for i in 0..n {
                let p = prev[i];
                if p == NONE {
                    continue;
                }
                let p = p as usize;
                if ts.value(i) < ts.value(p) {
                    return Ok(parts);
                }
                if same.value(i) && receipt(i) >= receipt(p) && ts.value(i) > ts.value(p) {
                    keep[i] = false;
                    left_out += 1;
                }
            }
            // The first row of an instrument in this slice, against its last
            // of the slices before.
            let row_of = |at: &[u32]| -> Result<arrow::row::Rows, DataError> {
                let picked = UInt32Array::from(at.to_vec());
                let cols: Vec<ArrayRef> = values.iter().map(|&c| arrow::compute::take(b.column(c).as_ref(), &picked, None)).collect::<Result<_, _>>()?;
                Ok(conv.convert_columns(&cols)?)
            };
            let heads = row_of(&firsts)?;
            for (k, &i) in firsts.iter().enumerate() {
                let i = i as usize;
                let Some(l) = last.get(&ids.value(i)) else { continue };
                if ts.value(i) < l.t {
                    return Ok(parts);
                }
                if heads.row(k) == l.values.row() && receipt(i) >= l.r && ts.value(i) > l.t {
                    keep[i] = false;
                    left_out += 1;
                }
            }
            let lasts: Vec<u32> = at.values().copied().collect();
            let tails = row_of(&lasts)?;
            for (k, &i) in lasts.iter().enumerate() {
                let i = i as usize;
                last.insert(
                    ids.value(i),
                    Last {
                        t: ts.value(i),
                        r: receipt(i),
                        values: tails.row(k).owned(),
                    },
                );
            }
            if left_out == 0 {
                out.push(b);
            } else if left_out < n {
                out.push(arrow::compute::filter_record_batch(&b, &BooleanArray::from(keep))?);
            }
        }
    }
    Ok(out)
}
