//! The Gitea image the integration tests boot. Its own file, apart from `../lib.rs`, so that a
//! Gitea spec bump (which moves the tag below) changes nothing the other forge's tests are
//! built from.

/// The Gitea release these tests — and the vendored specification — target.
pub const FORGE_IMAGE: &str = "docker.io/gitea/gitea:28.4.0";
