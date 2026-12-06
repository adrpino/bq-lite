use std::collections::{HashMap, HashSet};

use crate::ast::{Ident, InsertMode};
use crate::catalog::TableMeta;
use crate::error::{BqError, BqResult};
use crate::executor::evaluator::values_distinct_eq;
use crate::executor::query::hash_row_cols;
use crate::types::BqValue;

pub(super) struct PkInsertOutcome {
    /// When `Some`, replaces the table's rows (used for `REPLACE`/`UPDATE` mutations).
    pub replaced_table: Option<Vec<Vec<BqValue>>>,
    /// When `replaced_table` is `None`, appends these rows directly via chunked storage.
    pub append_rows: Vec<Vec<BqValue>>,
    /// Modified/inserted rows paired with their `THEN RETURN WITH ACTION` label.
    pub modified: Vec<(Vec<BqValue>, &'static str)>,
    pub affected: u64,
}

fn resolve_pk_indices(meta: &TableMeta) -> Vec<usize> {
    meta.primary_key
        .iter()
        .filter_map(|pk| meta.column_index(pk))
        .collect()
}

fn rows_match_pk(a: &[BqValue], b: &[BqValue], pk_indices: &[usize]) -> bool {
    pk_indices.iter().all(|&idx| {
        let va = a.get(idx).unwrap_or(&BqValue::Null);
        let vb = b.get(idx).unwrap_or(&BqValue::Null);
        values_distinct_eq(va, vb).unwrap_or(false)
    })
}

enum PkBucket {
    One(usize),
    Many(Vec<usize>),
}

impl PkBucket {
    fn push(&mut self, idx: usize) {
        match self {
            Self::One(first) => {
                let f = *first;
                *self = Self::Many(vec![f, idx]);
            }
            Self::Many(v) => v.push(idx),
        }
    }

    fn find_match(
        &self,
        rows: &[Vec<BqValue>],
        candidate: &[BqValue],
        pk_indices: &[usize],
    ) -> Option<usize> {
        match self {
            Self::One(idx) => rows
                .get(*idx)
                .is_some_and(|existing| rows_match_pk(existing, candidate, pk_indices))
                .then_some(*idx),
            Self::Many(v) => v.iter().copied().find(|&idx| {
                rows.get(idx)
                    .is_some_and(|existing| rows_match_pk(existing, candidate, pk_indices))
            }),
        }
    }
}

fn insert_pk_bucket(index: &mut HashMap<u64, PkBucket>, hash: u64, idx: usize) {
    index
        .entry(hash)
        .and_modify(|b| b.push(idx))
        .or_insert(PkBucket::One(idx));
}

fn build_pk_index(rows: &[Vec<BqValue>], pk_indices: &[usize]) -> HashMap<u64, PkBucket> {
    let mut index: HashMap<u64, PkBucket> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let h = hash_row_cols(row, pk_indices);
        insert_pk_bucket(&mut index, h, idx);
    }
    index
}

fn find_pk_match(
    index: &HashMap<u64, PkBucket>,
    rows: &[Vec<BqValue>],
    candidate: &[BqValue],
    pk_indices: &[usize],
    hash: u64,
) -> Option<usize> {
    index.get(&hash)?.find_match(rows, candidate, pk_indices)
}

fn resolve_target_col_indices(meta: &TableMeta, target_cols: &[Ident]) -> Vec<usize> {
    if target_cols.is_empty() {
        (0..meta.columns.len()).collect()
    } else {
        target_cols
            .iter()
            .filter_map(|id| meta.column_index(&id.value))
            .collect()
    }
}

pub(super) fn apply_pk_insert(
    meta: &TableMeta,
    mode: InsertMode,
    target_cols: &[Ident],
    existing_rows: Vec<Vec<BqValue>>,
    incoming: Vec<Vec<BqValue>>,
    need_modified: bool,
) -> BqResult<PkInsertOutcome> {
    let pk_indices = resolve_pk_indices(meta);
    if pk_indices.is_empty() {
        if mode != InsertMode::Default {
            return Err(BqError::semantic(
                "INSERT IGNORE/REPLACE/UPDATE requires a table with a primary key",
            ));
        }
        let affected = u64::try_from(incoming.len()).unwrap_or(u64::MAX);
        let modified = if need_modified {
            incoming.iter().map(|r| (r.clone(), "INSERT")).collect()
        } else {
            Vec::new()
        };
        return Ok(PkInsertOutcome {
            replaced_table: None,
            append_rows: incoming,
            modified,
            affected,
        });
    }

    let update_cols = resolve_target_col_indices(meta, target_cols);
    let existing_len = existing_rows.len();
    let mut table_rows = existing_rows;
    table_rows.reserve(incoming.len());
    let mut pk_index = build_pk_index(&table_rows, &pk_indices);
    let mut touched: Vec<(usize, &'static str)> = Vec::with_capacity(incoming.len());
    let mut touched_set: HashSet<usize> = HashSet::with_capacity(incoming.len());
    let mut mutated_existing = false;

    {
        let mut state = PkRowMut {
            table_rows: &mut table_rows,
            pk_index: &mut pk_index,
            touched: &mut touched,
            touched_set: &mut touched_set,
            mutated_existing: &mut mutated_existing,
        };
        for new_row in incoming {
            apply_single_pk_row(mode, &pk_indices, &update_cols, new_row, &mut state)?;
        }
    }

    Ok(finalize_pk_insert(
        table_rows,
        existing_len,
        &touched,
        mutated_existing,
        need_modified,
    ))
}

fn finalize_pk_insert(
    mut table_rows: Vec<Vec<BqValue>>,
    existing_len: usize,
    touched: &[(usize, &'static str)],
    mutated_existing: bool,
    need_modified: bool,
) -> PkInsertOutcome {
    let affected = u64::try_from(touched.len()).unwrap_or(u64::MAX);
    let modified = if need_modified {
        touched
            .iter()
            .filter_map(|&(idx, act)| table_rows.get(idx).map(|r| (r.clone(), act)))
            .collect()
    } else {
        Vec::new()
    };
    if mutated_existing {
        PkInsertOutcome {
            replaced_table: Some(table_rows),
            append_rows: Vec::new(),
            modified,
            affected,
        }
    } else {
        let append_rows = table_rows.split_off(existing_len);
        PkInsertOutcome {
            replaced_table: None,
            append_rows,
            modified,
            affected,
        }
    }
}

struct PkRowMut<'a> {
    table_rows: &'a mut Vec<Vec<BqValue>>,
    pk_index: &'a mut HashMap<u64, PkBucket>,
    touched: &'a mut Vec<(usize, &'static str)>,
    touched_set: &'a mut HashSet<usize>,
    mutated_existing: &'a mut bool,
}

fn apply_single_pk_row(
    mode: InsertMode,
    pk_indices: &[usize],
    update_cols: &[usize],
    new_row: Vec<BqValue>,
    state: &mut PkRowMut<'_>,
) -> BqResult<()> {
    let hash = hash_row_cols(&new_row, pk_indices);
    let found = find_pk_match(state.pk_index, state.table_rows, &new_row, pk_indices, hash);
    match (mode, found) {
        (InsertMode::Default, Some(_)) => Err(BqError::semantic(
            "Failed to insert row with duplicate primary key",
        )),
        (InsertMode::Ignore, Some(_)) => Ok(()),
        (InsertMode::Replace, Some(idx)) => {
            if let Some(slot) = state.table_rows.get_mut(idx) {
                *slot = new_row;
            }
            *state.mutated_existing = true;
            if state.touched_set.insert(idx) {
                state.touched.push((idx, "REPLACE"));
            }
            Ok(())
        }
        (InsertMode::Update, Some(idx)) => {
            if let Some(slot) = state.table_rows.get_mut(idx) {
                for &cidx in update_cols {
                    if let (Some(dst), Some(src)) = (slot.get_mut(cidx), new_row.get(cidx)) {
                        *dst = src.clone();
                    }
                }
            }
            *state.mutated_existing = true;
            if state.touched_set.insert(idx) {
                state.touched.push((idx, "UPDATE"));
            }
            Ok(())
        }
        (_, None) => {
            let idx = state.table_rows.len();
            state.table_rows.push(new_row);
            insert_pk_bucket(state.pk_index, hash, idx);
            if state.touched_set.insert(idx) {
                state.touched.push((idx, "INSERT"));
            }
            Ok(())
        }
    }
}

pub(super) fn verify_pk_uniqueness(meta: &TableMeta, rows: &[Vec<BqValue>]) -> BqResult<()> {
    let pk_indices = resolve_pk_indices(meta);
    if pk_indices.is_empty() {
        return Ok(());
    }
    let mut seen: HashMap<u64, PkBucket> = HashMap::with_capacity(rows.len());
    for (idx, row) in rows.iter().enumerate() {
        let h = hash_row_cols(row, &pk_indices);
        if seen
            .get(&h)
            .is_some_and(|b| b.find_match(rows, row, &pk_indices).is_some())
        {
            return Err(BqError::semantic(
                "Modification resulted in duplicate primary key",
            ));
        }
        insert_pk_bucket(&mut seen, h, idx);
    }
    Ok(())
}
