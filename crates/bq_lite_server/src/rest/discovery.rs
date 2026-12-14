//! `BigQuery` v2 API discovery document.
//!
//! `bq` CLI (and other discovery-driven clients) download the API description from
//! `{endpoint}/$discovery/rest?version=v2` before their first request. The embedded copy is the
//! Google-published `BigQuery` v2 discovery document with `description` / `enumDescriptions`
//! fields removed; its `rootUrl` / `baseUrl` are rewritten to the address the client used.

use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};

const DISCOVERY_DOC: &str = include_str!("../../assets/bigquery_v2_discovery.json");
const GOOGLE_ROOT_URL: &str = "https://bigquery.googleapis.com/";

pub(super) async fn bigquery_v2_discovery(headers: HeaderMap) -> Response {
    let body = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|host| is_plain_authority(host))
        .map_or_else(
            || DISCOVERY_DOC.to_owned(),
            |host| DISCOVERY_DOC.replace(GOOGLE_ROOT_URL, &format!("http://{host}/")),
        );
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=UTF-8"),
        )],
        body,
    )
        .into_response()
}

/// Host header values safe to splice into a JSON string and a URL: `host`, `host:port`, `[v6]:port`.
fn is_plain_authority(host: &str) -> bool {
    !host.is_empty()
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_document_is_bigquery_v2() {
        let doc: serde_json::Value = serde_json::from_str(DISCOVERY_DOC).unwrap();
        assert_eq!(doc["name"], "bigquery");
        assert_eq!(doc["version"], "v2");
        assert_eq!(doc["rootUrl"], GOOGLE_ROOT_URL);
        assert!(doc["resources"]["jobs"]["methods"]["query"].is_object());
    }

    #[test]
    fn rejects_hosts_that_would_break_the_document() {
        assert!(is_plain_authority("127.0.0.1:9050"));
        assert!(is_plain_authority("[::1]:9050"));
        assert!(is_plain_authority("bq-lite"));
        assert!(!is_plain_authority("evil\"host"));
        assert!(!is_plain_authority("host/path"));
        assert!(!is_plain_authority(""));
    }
}
