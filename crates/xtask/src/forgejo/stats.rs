//! The verified counts for Forgejo's spec: the half of `../stats.rs` that a spec bump edits.
//!
//! One file per forge, so that bumping Forgejo's spec changes nothing the other tool is built
//! from. `../stats.rs` includes the file for the forge this build is for, and holds the rules
//! these numbers were counted by.

use super::Expected;

/// The version these expectations were verified against.
pub const EXPECTED_VERSION: &str = "17.0.3";

/// The independently verified counts for [`EXPECTED_VERSION`].
pub(super) const EXPECTED: Expected = Expected {
    paths: 331,
    operations: 512,
    definitions: 248,
    tags: 10,
    path_params: 960,
    query_params: 386,
    body_params: 126,
    form_data_params: 4,
    enum_properties: 17,
    date_time_props: 96,
    int64_props: 172,
    uint64_props: 2,
    defs_with_required: 38,
    polymorphism: 0,
    tag_counts: &[
        ("activitypub", 11),
        ("admin", 51),
        ("issue", 69),
        ("miscellaneous", 14),
        ("notification", 7),
        ("organization", 69),
        ("package", 6),
        ("repository", 201),
        ("settings", 4),
        ("user", 81),
    ],
};

/// The first five lines `spec-stats` prints for the counts above, verbatim. A test rather than
/// a comment because the column widths are the sort of thing a well-meaning cleanup silently
/// reflows.
#[cfg(test)]
pub(super) const GOLDEN: &str = "\
paths                331      operations         512      definitions        248
tags                  10      path params        960      query params       386
body params          126      formData params      4      enum properties     17
date-time props       96      int64 props        172      uint64 props         2
defs with required    38      allOf/oneOf/anyOf/not/discriminator   0
";
