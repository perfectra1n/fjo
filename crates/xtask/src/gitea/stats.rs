//! The verified counts for Gitea's spec: the half of `../stats.rs` that a spec bump edits.
//!
//! One file per forge, so that bumping Gitea's spec changes nothing the other tool is built
//! from. `../stats.rs` includes the file for the forge this build is for, and holds the rules
//! these numbers were counted by.

use super::Expected;

/// The version these expectations were verified against.
pub const EXPECTED_VERSION: &str = "28.4.0";

/// The independently verified counts for [`EXPECTED_VERSION`].
pub(super) const EXPECTED: Expected = Expected {
    paths: 342,
    operations: 537,
    definitions: 225,
    tags: 9,
    path_params: 1091,
    query_params: 443,
    body_params: 140,
    form_data_params: 3,
    enum_properties: 42,
    date_time_props: 105,
    int64_props: 179,
    uint64_props: 2,
    defs_with_required: 44,
    polymorphism: 0,
    tag_counts: &[
        ("admin", 33),
        ("issue", 72),
        ("miscellaneous", 14),
        ("notification", 7),
        ("organization", 83),
        ("package", 9),
        ("repository", 222),
        ("settings", 4),
        ("user", 93),
    ],
};

/// The first five lines `spec-stats` prints for the counts above, verbatim. A test rather than
/// a comment because the column widths are the sort of thing a well-meaning cleanup silently
/// reflows.
#[cfg(test)]
pub(super) const GOLDEN: &str = "\
paths                342      operations         537      definitions        225
tags                   9      path params       1091      query params       443
body params          140      formData params      3      enum properties     42
date-time props      105      int64 props        179      uint64 props         2
defs with required    44      allOf/oneOf/anyOf/not/discriminator   0
";
