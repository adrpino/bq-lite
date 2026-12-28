//! Public suffixes such as `com` and `co.uk`, for `NET.PUBLIC_SUFFIX` and `NET.REG_DOMAIN`.

use psl::Type;

/// The suffix as it is written in `host`. Suffixes that companies registered for their users, such
/// as `github.io`, do not count.
pub(super) fn public_suffix(host: &str) -> Option<&str> {
    let lower = host.to_lowercase();
    if lower.len() != host.len() {
        return None;
    }
    let name = lower.strip_suffix('.').unwrap_or(&lower);
    let dots = name.match_indices('.').map(|(dot, _)| dot + 1);
    let start = std::iter::once(0).chain(dots).find_map(|label| {
        let rest = name.get(label..)?;
        let suffix = psl::suffix(rest.as_bytes())?;
        (suffix.typ() == Some(Type::Icann)).then(|| name.len() - suffix.as_bytes().len())
    })?;
    host.get(start..)
}

/// The public suffix and the label before it.
pub(super) fn registered_domain(host: &str) -> Option<&str> {
    let suffix = public_suffix(host)?;
    let before = host.strip_suffix(suffix)?.strip_suffix('.')?;
    let start = before.rfind('.').map_or(0, |dot| dot + 1);
    if start == before.len() {
        return None;
    }
    host.get(start..)
}
