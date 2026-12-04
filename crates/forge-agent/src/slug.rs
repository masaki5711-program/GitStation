//! Part slugs and `requires` entries (plan 16 §2.1; namespaced slugs:
//! plan 16 §10, ADR-0032 Amendment 2026-12-04).
//!
//! - An official part's slug is plain: lower-case ASCII letters, digits and
//!   `-`, starting with a letter or digit, not ending in `-`, at most
//!   [`MAX_SLUG`] bytes.
//! - A community part's slug is namespaced: `@<user>/<name>`, both
//!   segments plain slugs. The namespace is its owner's; which tier a slug
//!   belongs to is checked by [`crate::check_tier`].
//! - A `requires` entry is `slug` or `slug@range`; the range starts after
//!   the last `@` that is not the namespace's leading one.

/// Most bytes in one plain slug (or one segment of a namespaced one).
pub const MAX_SLUG: usize = 64;

/// A plain slug (module docs).
pub(crate) fn valid_slug(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty()
        && b.len() <= MAX_SLUG
        && b.first()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && !s.ends_with('-')
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
}

/// `@<user>/<name>` with both segments plain slugs.
pub fn is_namespaced_slug(s: &str) -> bool {
    s.strip_prefix('@')
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(user, name)| valid_slug(user) && valid_slug(name))
}

/// A plain or a namespaced slug.
pub(crate) fn valid_part_slug(s: &str) -> bool {
    valid_slug(s) || is_namespaced_slug(s)
}

/// `slug@range` split into the slug and the range text (`None` for a bare
/// slug). The namespace's leading `@` is never the separator.
pub(crate) fn split_slug_range(s: &str) -> (&str, Option<&str>) {
    let skip = usize::from(s.starts_with('@'));
    match s.get(skip..).and_then(|rest| rest.find('@')) {
        Some(at) => {
            let (slug, range) = s.split_at(skip + at);
            (slug, range.strip_prefix('@'))
        }
        None => (s, None),
    }
}

/// `slug` or `slug@range` (range: semver operators and versions; resolved
/// by the builder, A7).
pub(crate) fn valid_require(s: &str) -> bool {
    let (slug, range) = split_slug_range(s);
    valid_part_slug(slug)
        && range.is_none_or(|r| {
            !r.is_empty()
                && r.len() <= 64
                && r.bytes().all(|c| {
                    c.is_ascii_alphanumeric()
                        || matches!(
                            c,
                            b'.' | b'^' | b'~' | b'<' | b'>' | b'=' | b'*' | b',' | b' ' | b'-'
                        )
                })
        })
}
