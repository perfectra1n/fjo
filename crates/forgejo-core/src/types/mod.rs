//! Shared domain types used by both the hand-written runtime and the generated code.

pub mod color;
pub mod decimal;
pub mod duration;
pub mod ids;
pub mod instance_url;
pub mod scope;
pub mod sha;
pub mod slug;
pub mod timestamp;
pub mod typed_url;

pub use color::{HexColor, ParseColorError};
pub use duration::{DurationError, HttpTimeout};
pub use instance_url::{InstanceUrl, OnInstance, written_as_ssh_remote, written_as_url};
pub use scope::{Access, Scope};
pub use sha::{AbbrevSha, CommitSha, ParseShaError};
pub use slug::{RepoRef, RepoSlug, same_name_ci};
pub use timestamp::{Timestamp, opt_timestamp};
pub use typed_url::{TypedUrl, is_scheme};
