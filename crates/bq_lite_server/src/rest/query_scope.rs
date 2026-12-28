//! What a query's names without a project or dataset resolve against: as in `BigQuery`, the project the
//! job runs in (the request's project) and the request's `defaultDataset`.

use bq_lite_core::catalog::Catalog;
use serde_json::Value as JsonValue;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct QueryScope {
    pub project: Option<String>,
    pub dataset: Option<String>,
}

impl QueryScope {
    /// The scope of a query sent to `project_id`, with `default_dataset` (the request's `defaultDataset`).
    pub(super) fn of_request(project_id: &str, default_dataset: Option<&JsonValue>) -> Self {
        Self {
            project: Some(project_id.to_owned()),
            dataset: default_dataset
                .and_then(|d| d.get("datasetId"))
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
        }
    }

    /// Sets this scope on `catalog` and returns the one it replaces, for `restore`.
    pub(super) fn apply(&self, catalog: &mut Catalog) -> Self {
        let previous = Self {
            project: Some(catalog.default_project().to_owned()),
            dataset: catalog.default_dataset().map(str::to_owned),
        };
        if let Some(project) = &self.project {
            catalog.set_default_project(project.clone());
        }
        if self.dataset.is_some() {
            catalog.set_default_dataset(self.dataset.clone());
        }
        previous
    }

    /// Puts back the scope `apply` returned.
    pub(super) fn restore(self, catalog: &mut Catalog) {
        if let Some(project) = self.project {
            catalog.set_default_project(project);
        }
        catalog.set_default_dataset(self.dataset);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn of_request_takes_the_request_project_and_default_dataset() {
        let ds = json!({"projectId": "p", "datasetId": "d"});
        let scope = QueryScope::of_request("p", Some(&ds));
        assert_eq!(scope.project.as_deref(), Some("p"));
        assert_eq!(scope.dataset.as_deref(), Some("d"));
    }

    #[test]
    fn of_request_without_default_dataset() {
        let scope = QueryScope::of_request("p", None);
        assert_eq!(scope.project.as_deref(), Some("p"));
        assert_eq!(scope.dataset, None);
        let empty = json!({});
        assert_eq!(QueryScope::of_request("p", Some(&empty)).dataset, None);
    }

    #[test]
    fn apply_then_restore_puts_the_catalog_back() {
        let mut catalog = Catalog::new("local");
        catalog.set_default_dataset(Some("before".to_owned()));
        let scope = QueryScope {
            project: Some("p".to_owned()),
            dataset: Some("d".to_owned()),
        };
        let previous = scope.apply(&mut catalog);
        assert_eq!(catalog.default_project(), "p");
        assert_eq!(catalog.default_dataset(), Some("d"));
        previous.restore(&mut catalog);
        assert_eq!(catalog.default_project(), "local");
        assert_eq!(catalog.default_dataset(), Some("before"));
    }

    #[test]
    fn an_empty_scope_changes_nothing() {
        let mut catalog = Catalog::new("local");
        let previous = QueryScope::default().apply(&mut catalog);
        assert_eq!(catalog.default_project(), "local");
        assert_eq!(catalog.default_dataset(), None);
        previous.restore(&mut catalog);
        assert_eq!(catalog.default_project(), "local");
    }
}
