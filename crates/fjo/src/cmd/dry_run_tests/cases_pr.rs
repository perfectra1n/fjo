//! Dry-run cases for what `fjo pr` does beyond the pull request itself: its place on the list, its
//! head branch and its reviews. See the module docs in `mod.rs`.

use super::{Case, checkout};

const PR: &str = r#"{"number":5,"title":"t","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
/// The instance has a place left for one more pin.
pub const ROOM_TO_PIN: &str = r#"{"issues":true,"pull_requests":true}"#;
const UNPINNED: &str = r#"{"number":5,"title":"t","pin_order":0}"#;
const PINNED_PR: &str = r#"{"number":5,"title":"t","state":"open","pin_order":2,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;

const APPROVED: &str = r#"{"id":9,"state":"APPROVED","user":{"login":"bob"}}"#;
const DISMISSED: &str = r#"{"id":9,"state":"APPROVED","dismissed":true,"user":{"login":"bob"}}"#;
const DRAFTS: &str = r#"[{"id":9,"state":"PENDING","body":"nits","user":{"login":"me"}}]"#;

const MERGED: &str = r#"{"number":5,"title":"t","state":"closed","merged":true,"merge_commit_sha":"fed","merge_base":"cab","head":{"ref":"topic","label":"topic","sha":"abc","repo":{"full_name":"o/r","default_branch":"main"}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","default_branch":"main"}}}"#;

/// [`checkout`], where `origin` has what a backport of [`MERGED`] starts from.
fn with_a_release() -> forgejo_core::context::git::FakeGit {
    ["refs/heads/main", "refs/heads/release/1", "refs/pull/5/head"]
        .into_iter()
        .fold(checkout(), |git, name| git.with_advertised(name, name))
        .with_rev("refs/heads/main^{commit}")
        .with_rev("refs/heads/release/1^{commit}")
        .with_rev("refs/pull/5/head^{commit}")
}

pub const CASES: &[Case] = &[
    Case {
        argv: &["pr", "backport", "5", "--to", "release/1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", MERGED)],
        git: with_a_release,
    },
    Case {
        argv: &["pr", "clean", "5", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", MERGED),
            ("/api/v1/repos/o/r/branches/topic", r#"{"name":"topic"}"#),
            (
                "/api/v1/repos/o/r/git/refs/pull/5/head",
                r#"[{"ref":"refs/pull/5/head","object":{"sha":"abc"}}]"#,
            ),
            ("/api/v1/repos/o/r/pulls", "[]"),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "delete", "5", "-R", "o/r", "--yes"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "pin", "5", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/issues/5", UNPINNED),
            ("/api/v1/repos/o/r/new_pin_allowed", ROOM_TO_PIN),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "delete", "5", "-R", "o/r", "--review", "9", "--yes"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews/9", APPROVED),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "dismiss", "5", "-R", "o/r", "--review", "9", "-b", "stale"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews/9", APPROVED),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "submit", "5", "-R", "o/r", "--comment"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews", DRAFTS),
            ("/api/v1/repos/o/r/pulls/5/reviews/9", r#"{"id":9,"state":"PENDING"}"#),
            ("/api/v1/user", r#"{"login":"me"}"#),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "undismiss", "5", "-R", "o/r", "--review", "9"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews/9", DISMISSED),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "unpin", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PINNED_PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "update-branch", "5", "-R", "o/r", "--rebase"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
];
