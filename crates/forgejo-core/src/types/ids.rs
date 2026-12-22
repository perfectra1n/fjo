//! Newtyped identifiers.
//!
//! These exist to prevent one specific, expensive bug. Forgejo objects carry *both* a global
//! database `id` and a per-repository `index`/`number`, and the API is inconsistent about
//! which one a path parameter wants:
//!
//! ```text
//! GET    /repos/{owner}/{repo}/issues/{index}            <- the number users see, e.g. #42
//! DELETE /repos/{owner}/{repo}/issues/comments/{id}      <- a global row id, e.g. 918273
//! ```
//!
//! Passing the wrong one either 404s or — far worse — silently operates on a *different,
//! real* issue. That is the most common class of Gitea/Forgejo API bug, and here it is a
//! compile error.
//!
//! Note the deliberate absence of `Deref` and of `From<Id> for i64`: the friction is the
//! point. Use `.get()` when you genuinely need the integer.

use std::fmt;
use std::str::FromStr;

/// Failed to parse an identifier from a string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseIdError {
    /// What was given, with any credentials masked.
    pub input: String,
    /// `#42`, where a database id is wanted: a number in a repository, which this is not.
    pub hashed: bool,
}

impl fmt::Display for ParseIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?} is not {}", self.input, if self.hashed { "an id" } else { "a number" })?;
        if self.hashed {
            f.write_str("; an id has no `#`, which marks an issue, pull request or run number")?;
        }
        Ok(())
    }
}

impl std::error::Error for ParseIdError {}

macro_rules! int_id {
    ($(#[$m:meta])* $name:ident) => {
        int_id!(@ $(#[$m])* $name, "Digits alone: `#` marks a number in a repository, not this.",
            |t: &str| t.parse().ok());
    };
    ($(#[$m:meta])* #$name:ident) => {
        int_id!(@ $(#[$m])* $name, "Accepts one leading `#`, so `fjo issue view '#42'` works.",
            |t: &str| t.strip_prefix('#').unwrap_or(t).parse().ok());
    };
    (@ $(#[$m:meta])* $name:ident, $doc:literal, $read:expr) => {
        $(#[$m])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default,
            serde::Serialize, serde::Deserialize,
        )]
        #[serde(transparent)]
        pub struct $name(i64);

        impl $name {
            pub const fn new(v: i64) -> Self {
                Self(v)
            }

            pub const fn get(self) -> i64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(&self.0, f)
            }
        }

        impl From<i64> for $name {
            fn from(v: i64) -> Self {
                Self(v)
            }
        }

        impl FromStr for $name {
            type Err = ParseIdError;

            #[doc = $doc]
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                let read: fn(&str) -> Option<i64> = $read;
                let t = s.trim();
                read(t).map(Self).ok_or_else(|| ParseIdError {
                    input: crate::http::redact::typed(s),
                    hashed: t.strip_prefix('#').is_some_and(|n| n.parse::<i64>().is_ok()),
                })
            }
        }
    };
}

int_id!(
    /// Global database id of an issue. **Not** the number users see — that is [`IssueIndex`].
    IssueId
);
int_id!(
    /// Per-repository issue or pull-request number. This is what `#42` means, and what
    /// `/issues/{index}` and `/pulls/{index}` want.
    #IssueIndex
);
int_id!(
    /// Global database id of a pull request. Differs from the pull request's [`IssueIndex`].
    PullRequestId
);
int_id!(/// Global database id of a repository.
    RepoId);
int_id!(/// Global database id of a user.
    UserId);
int_id!(/// Global database id of an organization.
    OrgId);
int_id!(/// Global database id of a team.
    TeamId);
int_id!(/// Global database id of a comment.
    CommentId);
int_id!(/// Global database id of a label.
    LabelId);
int_id!(/// Global database id of a milestone.
    MilestoneId);
int_id!(/// Global database id of a release.
    ReleaseId);
int_id!(/// Global database id of an attachment.
    AttachmentId);
int_id!(/// Global database id of an Actions run.
    RunId);
int_id!(/// Global database id of an Actions job.
    JobId);
int_id!(/// Global database id of an Actions artifact.
    ArtifactId);
int_id!(/// Global database id of a webhook.
    HookId);
int_id!(/// Global database id of an SSH or deploy key.
    KeyId);
int_id!(/// Global database id of a tracked-time entry.
    TrackedTimeId);
int_id!(/// Global database id of a pull-request review.
    ReviewId);
int_id!(/// Global database id of a project board.
    ProjectId);
int_id!(/// Global database id of a column on a project board.
    ColumnId);
int_id!(/// Global database id of a notification thread.
    NotificationId);
int_id!(
    /// Per-repository Actions run number, the `#3623` the web UI shows. **Not** the id the
    /// run routes take; that is [`RunId`].
    #RunNumber
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_hashed() {
        assert_eq!("42".parse::<IssueIndex>().unwrap(), IssueIndex::new(42));
        assert_eq!("#42".parse::<IssueIndex>().unwrap(), IssueIndex::new(42));
        assert_eq!(" #42 ".parse::<IssueIndex>().unwrap(), IssueIndex::new(42));
    }

    #[test]
    fn project_notification_and_run_number_ids_parse_and_serialize_bare() {
        assert_eq!("#3623".parse::<RunNumber>().unwrap(), RunNumber::new(3623));
        assert_eq!(RunNumber::new(3623).to_string(), "3623");
        assert_eq!("12".parse::<ProjectId>().unwrap().get(), 12);
        assert_eq!(serde_json::to_string(&ColumnId::new(4)).unwrap(), "4");
        assert_eq!(serde_json::from_str::<NotificationId>("9").unwrap(), NotificationId::new(9));
    }

    #[test]
    fn rejects_nonsense() {
        assert!("abc".parse::<IssueIndex>().is_err());
        assert!("".parse::<IssueIndex>().is_err());
    }

    /// Bug this prevents: `#3`, which names an issue, taken for the database id 3 of a
    /// notification, a comment or a key, which is some other object; and `##3` taken for `#3`.
    #[test]
    fn only_a_number_in_a_repository_takes_a_hash_and_only_one() {
        assert_eq!("3".parse::<NotificationId>().unwrap().get(), 3);
        let e = "#3".parse::<NotificationId>().unwrap_err().to_string();
        assert!(e.contains("\"#3\" is not an id") && e.contains("no `#`"), "{e}");
        for s in ["#3", "##3"] {
            assert!(s.parse::<CommentId>().is_err(), "{s}");
            assert!(s.parse::<KeyId>().is_err(), "{s}");
        }
        assert!("##3".parse::<IssueIndex>().is_err());
        assert!("##3".parse::<RunNumber>().is_err());
    }

    #[test]
    fn serializes_transparently() {
        // The wire format must be a bare integer, not {"0": 42}.
        assert_eq!(serde_json::to_string(&RepoId::new(7)).unwrap(), "7");
        assert_eq!(serde_json::from_str::<RepoId>("7").unwrap(), RepoId::new(7));
    }
}
