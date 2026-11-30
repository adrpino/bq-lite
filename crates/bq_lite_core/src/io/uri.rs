use std::path::{Component, Path, PathBuf};

use crate::error::{BqError, BqResult};

/// Returns the default local directory backing `gs://` URIs.
#[must_use]
pub fn default_gcs_base_dir() -> PathBuf {
    std::env::var("BQ_LITE_GCS_DIR")
        .map_or_else(|_| std::env::temp_dir().join("bq-lite-gcs"), PathBuf::from)
}

/// Returns true when `uri` uses an `http://` or `https://` scheme.
#[must_use]
pub fn is_remote_http_uri(uri: &str) -> bool {
    let lower = uri.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Resolves a `gs://` or local file URI to a filesystem path with cross-platform path-traversal
/// protection. Local (`file://` or bare) paths are rejected unless `allow_local_files` is `true`.
pub fn resolve_safe_uri_path(
    uri: &str,
    gcs_base: &Path,
    allow_local_files: bool,
) -> BqResult<PathBuf> {
    if uri.contains('\0') {
        return Err(BqError::invalid_argument(format!("Invalid URI: '{uri}'")));
    }
    if is_remote_http_uri(uri) {
        return Err(BqError::unimplemented(format!(
            "Remote HTTP/HTTPS external URI '{uri}' is not supported locally"
        )));
    }
    let expanded = uri.replace('*', "000000000000");
    if let Some(rel) = expanded.strip_prefix("gs://") {
        return resolve_gcs_relative(uri, rel, gcs_base);
    }
    if !allow_local_files {
        return Err(BqError::permission_denied(format!(
            "Local file URI '{uri}' is disabled; use gs:// or enable --allow-local-files"
        )));
    }
    let local = expanded.strip_prefix("file://").unwrap_or(&expanded);
    if local.is_empty() {
        return Err(BqError::invalid_argument(format!("Invalid URI: '{uri}'")));
    }
    Ok(PathBuf::from(local))
}

fn resolve_gcs_relative(orig_uri: &str, rel: &str, gcs_base: &Path) -> BqResult<PathBuf> {
    if rel.is_empty() || rel.starts_with('/') || rel.contains('\\') {
        return Err(BqError::invalid_argument(format!(
            "Invalid URI: '{orig_uri}'"
        )));
    }
    let mut dest = gcs_base.to_path_buf();
    for seg in rel.split('/') {
        validate_gcs_segment(orig_uri, seg)?;
        dest.push(seg);
    }
    verify_within_base(orig_uri, gcs_base, &dest)?;
    Ok(dest)
}

fn validate_gcs_segment(orig_uri: &str, seg: &str) -> BqResult<()> {
    if seg.is_empty() || seg == "." || seg == ".." || seg.contains(':') {
        return Err(BqError::invalid_argument(format!(
            "Invalid URI: '{orig_uri}'"
        )));
    }
    let mut comps = Path::new(seg).components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => Ok(()),
        _ => Err(BqError::invalid_argument(format!(
            "Invalid URI: '{orig_uri}'"
        ))),
    }
}

fn verify_within_base(orig_uri: &str, gcs_base: &Path, dest: &Path) -> BqResult<()> {
    if !gcs_base.exists() {
        return Ok(());
    }
    let canon_base = std::fs::canonicalize(gcs_base)
        .map_err(|e| BqError::internal(format!("Failed to canonicalize GCS dir: {e}")))?;
    let mut probe = dest.to_path_buf();
    while !probe.exists() {
        let Some(parent) = probe.parent() else {
            break;
        };
        if parent == probe {
            break;
        }
        probe = parent.to_path_buf();
    }
    if probe.exists() {
        let canon_probe = std::fs::canonicalize(&probe)
            .map_err(|e| BqError::internal(format!("Failed to canonicalize URI path: {e}")))?;
        if !canon_probe.starts_with(&canon_base) {
            return Err(BqError::invalid_argument(format!(
                "Invalid URI: '{orig_uri}'"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::BqErrorKind;

    #[test]
    fn valid_gcs_uri_resolves_inside_base() {
        let base = PathBuf::from("/tmp/bqlite-test-gcs");
        let p = resolve_safe_uri_path("gs://my-bucket/dir/data-*.csv", &base, false).unwrap();
        assert_eq!(
            p,
            base.join("my-bucket")
                .join("dir")
                .join("data-000000000000.csv")
        );
    }

    #[test]
    fn rejects_gcs_traversal_and_cross_platform_escapes() {
        let base = PathBuf::from("/tmp/bqlite-test-gcs");
        let bad_uris = [
            "gs://",
            "gs:///etc/passwd",
            "gs://bucket/../../etc/passwd",
            "gs://bucket/sub/..",
            "gs://bucket/./a.csv",
            "gs://bucket//a.csv",
            "gs://bucket\\a.csv",
            "gs://bucket/..\\secret.csv",
            "gs://C:/Windows/System32/cmd.exe",
            "gs://bucket/file:stream.csv",
            "gs://bucket/a\0b.csv",
        ];
        for uri in bad_uris {
            let err = resolve_safe_uri_path(uri, &base, true).unwrap_err();
            assert_eq!(err.kind, BqErrorKind::InvalidArgument, "uri: {uri}");
        }
    }

    #[test]
    fn local_file_uris_require_opt_in() {
        let base = PathBuf::from("/tmp/bqlite-test-gcs");
        for uri in ["file:///etc/passwd", "/etc/passwd", "relative/file.csv"] {
            let err = resolve_safe_uri_path(uri, &base, false).unwrap_err();
            assert_eq!(err.kind, BqErrorKind::PermissionDenied, "uri: {uri}");
            assert!(
                resolve_safe_uri_path(uri, &base, true).is_ok(),
                "uri: {uri}"
            );
        }
    }

    #[test]
    fn remote_http_uris_return_unimplemented() {
        let base = PathBuf::from("/tmp/bqlite-test-gcs");
        for uri in ["http://example.com/a.csv", "HTTPS://example.com/a.csv"] {
            let err = resolve_safe_uri_path(uri, &base, true).unwrap_err();
            assert_eq!(err.kind, BqErrorKind::Unimplemented, "uri: {uri}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_escape_outside_gcs_base() {
        let base = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let link = base.path().join("bucket");
        std::os::unix::fs::symlink(outside.path(), &link).unwrap();
        let err = resolve_safe_uri_path("gs://bucket/secret.csv", base.path(), false).unwrap_err();
        assert_eq!(err.kind, BqErrorKind::InvalidArgument);
    }
}
