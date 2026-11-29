#![cfg_attr(feature = "forgejo", doc = "Runtime for Forgejo API clients.")]
#![cfg_attr(feature = "gitea", doc = "Runtime for Gitea API clients.")]
//!
//! This crate is hand-written and never generated. It supplies everything the generated
//! client cannot express from the spec alone: authentication, pagination (the spec declares
//! zero response headers, yet the API paginates via `Link` and `x-total-count`), retry
//! policy, error classification, and the configuration and git context a CLI needs.
//!
//! It is built twice from one source tree, as `forgejo-core` and as `gitea-core`; see
//! [`identity`] for how the two builds differ.
#![forbid(unsafe_code)]

// One source, two packages: this code is compiled once as the Forgejo package and once as
// the Gitea package, and exactly one of the two features says which (each package's
// Cargo.toml turns its own on by default).
#[cfg(all(feature = "forgejo", feature = "gitea"))]
compile_error!("the `forgejo` and `gitea` features are mutually exclusive: enable exactly one");
#[cfg(not(any(feature = "forgejo", feature = "gitea")))]
compile_error!("enable exactly one of the `forgejo` and `gitea` features");

pub mod capabilities;
pub mod config;
pub mod context;
pub mod error;
pub mod http;
pub mod identity;
pub mod oauth;
pub mod types;
pub mod web;

pub use error::{Error, ErrorKind, Result};
