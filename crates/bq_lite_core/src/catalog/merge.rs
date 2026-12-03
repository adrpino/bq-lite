use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::models::{DatasetMeta, ProjectMeta};
use super::registry::Catalog;

/// Outcome of attempting to merge a copy-on-write fork back onto a live engine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkMergeStatus {
    /// Fork made no catalog or storage mutations (e.g., read-only script).
    Unchanged,
    /// Fork's mutations were cleanly merged onto live state with zero conflicts.
    Merged,
    /// A concurrent writer modified one of the same objects; caller should retry serially.
    Conflict,
}

fn opt_arc_eq<T>(a: Option<&Arc<T>>, b: Option<&Arc<T>>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => Arc::ptr_eq(x, y),
        (None, Some(_)) | (Some(_), None) => false,
    }
}

fn union_keys<'a, V>(a: &'a BTreeMap<String, V>, b: &'a BTreeMap<String, V>) -> BTreeSet<&'a str> {
    a.keys().chain(b.keys()).map(String::as_str).collect()
}

fn merge_eq_map<V: Clone + PartialEq>(
    curr: &mut BTreeMap<String, V>,
    base: &BTreeMap<String, V>,
    fork: &BTreeMap<String, V>,
) -> Result<bool, ()> {
    let mut changed = false;
    for key in union_keys(base, fork) {
        let bv = base.get(key);
        let fv = fork.get(key);
        if bv == fv {
            continue;
        }
        let cv = curr.get(key);
        if cv != bv {
            return Err(());
        }
        changed = true;
        if let Some(new_val) = fv {
            curr.insert(key.to_owned(), new_val.clone());
        } else {
            curr.remove(key);
        }
    }
    Ok(changed)
}

fn merge_arc_map<T>(
    curr: &mut BTreeMap<String, Arc<T>>,
    base: &BTreeMap<String, Arc<T>>,
    fork: &BTreeMap<String, Arc<T>>,
    case_insensitive: bool,
) -> Result<bool, ()> {
    let mut changed = false;
    for key in union_keys(base, fork) {
        let bv = base.get(key);
        let fv = fork.get(key);
        if opt_arc_eq(bv, fv) {
            continue;
        }
        let cv = curr.get(key);
        if !opt_arc_eq(cv, bv) {
            return Err(());
        }
        if case_insensitive
            && bv.is_none()
            && fv.is_some()
            && curr.keys().any(|ck| ck.eq_ignore_ascii_case(key))
        {
            return Err(());
        }
        changed = true;
        if let Some(new_val) = fv {
            curr.insert(key.to_owned(), Arc::clone(new_val));
        } else {
            curr.remove(key);
        }
    }
    Ok(changed)
}

fn dataset_meta_fields_eq(a: &DatasetMeta, b: &DatasetMeta) -> bool {
    a.name == b.name
        && a.location == b.location
        && a.is_case_insensitive == b.is_case_insensitive
        && a.options == b.options
        && a.created_at == b.created_at
        && a.description == b.description
        && a.friendly_name == b.friendly_name
        && a.labels == b.labels
        && a.default_table_expiration_ms == b.default_table_expiration_ms
        && a.access == b.access
}

fn copy_dataset_meta_fields(dst: &mut DatasetMeta, src: &DatasetMeta) {
    dst.name.clone_from(&src.name);
    dst.location.clone_from(&src.location);
    dst.is_case_insensitive = src.is_case_insensitive;
    dst.options.clone_from(&src.options);
    dst.created_at = src.created_at;
    dst.description.clone_from(&src.description);
    dst.friendly_name.clone_from(&src.friendly_name);
    dst.labels.clone_from(&src.labels);
    dst.default_table_expiration_ms = src.default_table_expiration_ms;
    dst.access.clone_from(&src.access);
}

fn merge_dataset(
    curr_arc: &mut Arc<DatasetMeta>,
    base: &DatasetMeta,
    fork: &DatasetMeta,
) -> Result<bool, ()> {
    let meta_changed = !dataset_meta_fields_eq(base, fork);
    if meta_changed && !dataset_meta_fields_eq(curr_arc.as_ref(), base) {
        return Err(());
    }
    let ci = curr_arc.is_case_insensitive || fork.is_case_insensitive;
    let mut next = (**curr_arc).clone();
    let mut changed = meta_changed;
    if meta_changed {
        copy_dataset_meta_fields(&mut next, fork);
    }
    if merge_arc_map(&mut next.tables, &base.tables, &fork.tables, ci)? {
        changed = true;
    }
    if merge_arc_map(&mut next.routines, &base.routines, &fork.routines, false)? {
        changed = true;
    }
    if merge_eq_map(&mut next.policies, &base.policies, &fork.policies)? {
        changed = true;
    }
    if changed {
        *curr_arc = Arc::new(next);
    }
    Ok(changed)
}

fn merge_project(
    curr_arc: &mut Arc<ProjectMeta>,
    base: &ProjectMeta,
    fork: &ProjectMeta,
) -> Result<bool, ()> {
    let mut next = (**curr_arc).clone();
    let mut changed = false;
    for key in union_keys(&base.datasets, &fork.datasets) {
        let bd = base.datasets.get(key);
        let fd = fork.datasets.get(key);
        if opt_arc_eq(bd, fd) {
            continue;
        }
        match (bd, fd) {
            (None, Some(new_ds)) => {
                if next.datasets.contains_key(key) {
                    return Err(());
                }
                next.datasets.insert(key.to_owned(), Arc::clone(new_ds));
                changed = true;
            }
            (Some(old_ds), None) => {
                if !opt_arc_eq(next.datasets.get(key), Some(old_ds)) {
                    return Err(());
                }
                next.datasets.remove(key);
                changed = true;
            }
            (Some(old_ds), Some(fork_ds)) => {
                let Some(curr_ds) = next.datasets.get_mut(key) else {
                    return Err(());
                };
                if Arc::ptr_eq(curr_ds, old_ds) {
                    *curr_ds = Arc::clone(fork_ds);
                    changed = true;
                } else if merge_dataset(curr_ds, old_ds, fork_ds)? {
                    changed = true;
                }
            }
            (None, None) => {}
        }
    }
    if changed {
        *curr_arc = Arc::new(next);
    }
    Ok(changed)
}

impl Catalog {
    /// Atomically computes a 3-way object-level merge of `fork` (which diverged from `base`) onto
    /// `self`. Returns `Some((merged, changed))` on clean merge or `None` on write-write conflict.
    #[must_use]
    pub fn try_merge_fork(&self, base: &Self, fork: &Self) -> Option<(Self, bool)> {
        let mut next = self.clone();
        let mut changed =
            merge_eq_map(&mut next.constants, &base.constants, &fork.constants).ok()?;
        for key in union_keys(&base.projects, &fork.projects) {
            let bp = base.projects.get(key);
            let fp = fork.projects.get(key);
            if opt_arc_eq(bp, fp) {
                continue;
            }
            match (bp, fp) {
                (None, Some(new_proj)) => {
                    if next.projects.contains_key(key) {
                        return None;
                    }
                    next.projects.insert(key.to_owned(), Arc::clone(new_proj));
                    changed = true;
                }
                (Some(old_proj), None) => {
                    if !opt_arc_eq(next.projects.get(key), Some(old_proj)) {
                        return None;
                    }
                    next.projects.remove(key);
                    changed = true;
                }
                (Some(old_proj), Some(fork_proj)) => {
                    let curr_proj = next.projects.get_mut(key)?;
                    if Arc::ptr_eq(curr_proj, old_proj) {
                        *curr_proj = Arc::clone(fork_proj);
                        changed = true;
                    } else if merge_project(curr_proj, old_proj, fork_proj).ok()? {
                        changed = true;
                    }
                }
                (None, None) => {}
            }
        }
        Some((next, changed))
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;

    use crate::catalog::{ColumnSchema, TableKind, TableMeta, TableRef};
    use crate::types::BqType;

    use super::*;

    fn dummy_table(name: &str) -> TableMeta {
        let now = Utc::now();
        TableMeta {
            name: name.to_owned(),
            kind: TableKind::Table,
            columns: vec![ColumnSchema::new("id", BqType::Int64)],
            partition_by: None,
            cluster_by: Vec::new(),
            view_query: None,
            created_at: now,
            updated_at: now,
            options: BTreeMap::new(),
            description: None,
            friendly_name: None,
            labels: BTreeMap::new(),
            view_sql: None,
            expiration_ms: None,
            external_uris: Vec::new(),
            external_format: None,
            primary_key: Vec::new(),
        }
    }

    #[test]
    fn merges_disjoint_tables_even_in_same_dataset_and_detects_conflicts() {
        let mut base = Catalog::new("demo");
        base.create_dataset("demo", DatasetMeta::new("ds", "US"), false)
            .unwrap();
        base.create_dataset("demo", DatasetMeta::new("other", "US"), false)
            .unwrap();

        let mut curr = base.clone();
        curr.put_table(
            &TableRef::new("demo", "other", "v"),
            dummy_table("v"),
            true,
            false,
        )
        .unwrap();
        curr.put_table(
            &TableRef::new("demo", "ds", "v_same"),
            dummy_table("v_same"),
            true,
            false,
        )
        .unwrap();

        let mut fork = base.clone();
        fork.put_table(
            &TableRef::new("demo", "ds", "slow_script"),
            dummy_table("slow_script"),
            true,
            false,
        )
        .unwrap();

        let (merged, changed) = curr.try_merge_fork(&base, &fork).unwrap();
        assert!(changed);
        assert!(merged
            .get_table(&TableRef::new("demo", "other", "v"))
            .is_ok());
        assert!(merged
            .get_table(&TableRef::new("demo", "ds", "v_same"))
            .is_ok());
        assert!(merged
            .get_table(&TableRef::new("demo", "ds", "slow_script"))
            .is_ok());

        // True write-write conflict on the exact same table returns None.
        let mut fork_conflict = base.clone();
        fork_conflict
            .put_table(
                &TableRef::new("demo", "ds", "v_same"),
                dummy_table("v_same"),
                true,
                false,
            )
            .unwrap();
        assert!(curr.try_merge_fork(&base, &fork_conflict).is_none());
    }
}
