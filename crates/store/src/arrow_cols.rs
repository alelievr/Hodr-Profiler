//! Column access on Arrow record batches, for the bulk reads (row-by-row `Row::get` is too slow at 100k rows).

use duckdb::arrow::array::{Array, ArrayRef, BinaryArray, Float64Array, Int64Array, StringArray, UInt32Array};
use duckdb::arrow::compute::cast;
use duckdb::arrow::datatypes::DataType;
use duckdb::arrow::record_batch::RecordBatch;
use rustc_hash::FxHashMap;

use duckdb::{Params, Statement};

use crate::{Error, Result};

/// Run a prepared statement and collect its result batches.
pub fn stream_batches<P: Params>(st: &mut Statement<'_>, p: P) -> Result<Vec<Result<RecordBatch>>> {
    Ok(st.stream_arrow(p)?.map(|b| b.map_err(Error::from)).collect())
}

pub struct Cols<'a>(&'a RecordBatch);

impl<'a> Cols<'a> {
    pub fn new(b: &'a RecordBatch) -> Self {
        Self(b)
    }

    fn get(&self, i: usize, ty: &DataType) -> Result<ArrayRef> {
        let c = self.0.columns().get(i).ok_or_else(|| Error::ColumnType(format!("missing column {i}")))?;
        if c.data_type() == ty { Ok(c.clone()) } else { Ok(cast(c, ty)?) }
    }

    fn typed<T: Array + Clone + 'static>(&self, i: usize, ty: DataType) -> Result<T> {
        let a = self.get(i, &ty)?;
        a.as_any()
            .downcast_ref::<T>()
            .cloned()
            .ok_or_else(|| Error::ColumnType(format!("column {i}: expected {ty}, got {}", a.data_type())))
    }

    pub fn f64(&self, i: usize) -> Result<Float64Array> {
        self.typed(i, DataType::Float64)
    }
    pub fn u32(&self, i: usize) -> Result<UInt32Array> {
        self.typed(i, DataType::UInt32)
    }
    pub fn i64(&self, i: usize) -> Result<Int64Array> {
        self.typed(i, DataType::Int64)
    }
    pub fn str(&self, i: usize) -> Result<StringArray> {
        self.typed(i, DataType::Utf8)
    }
    pub fn bin(&self, i: usize) -> Result<BinaryArray> {
        self.typed(i, DataType::Binary)
    }
}

pub fn opt(a: &UInt32Array, i: usize) -> Option<u32> {
    if a.is_null(i) { None } else { Some(a.value(i)) }
}

/// Concatenate result batches into one (None when there are no rows).
pub fn concat(batches: Vec<Result<RecordBatch>>) -> Result<Option<RecordBatch>> {
    let batches = batches.into_iter().collect::<Result<Vec<_>>>()?;
    let Some(first) = batches.first() else { return Ok(None) };
    if batches.len() == 1 {
        return Ok(Some(first.clone()));
    }
    Ok(Some(duckdb::arrow::compute::concat_batches(&first.schema(), &batches)?))
}

/// Row positions sorted by id (identity when the scan is already in id order, the usual case).
pub fn id_order(ids: &UInt32Array) -> Vec<usize> {
    let v = ids.values();
    let mut order: Vec<usize> = (0..v.len()).collect();
    if !v.windows(2).all(|w| w[0] <= w[1]) {
        order.sort_unstable_by_key(|&i| v[i]);
    }
    order
}

/// Unique names in first-appearance order along `order`, and each row's index into them (by row position).
pub fn name_dict<'a>(order: &[usize], names: &'a StringArray) -> (Vec<&'a str>, Vec<u32>) {
    let mut seen: FxHashMap<&'a str, u32> = FxHashMap::with_capacity_and_hasher(order.len().min(1 << 16), Default::default());
    let mut uniq = Vec::new();
    let mut idx = vec![0u32; names.len()];
    for &i in order {
        let n = names.value(i);
        let next = uniq.len() as u32;
        let k = *seen.entry(n).or_insert_with(|| {
            uniq.push(n);
            next
        });
        idx[i] = k;
    }
    (uniq, idx)
}

pub fn opt_str(a: &StringArray, i: usize) -> Option<&str> {
    if a.is_null(i) { None } else { Some(a.value(i)) }
}
