//! The Forgejo image the integration tests boot. Its own file, apart from `../lib.rs`, so that a
//! Forgejo spec bump (which moves the tag below) changes nothing the other forge's tests are
//! built from.

/// The Forgejo release these tests — and the vendored specification — target.
pub const FORGE_IMAGE: &str = "codeberg.org/forgejo/forgejo:17.0.2";
