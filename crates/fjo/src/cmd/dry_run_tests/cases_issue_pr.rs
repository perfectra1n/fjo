//! Dry-run cases for `issue` and `pr`. See the module docs in `mod.rs`.

use super::{Case, checkout};

const ISSUE: &str =
    r#"{"number":4,"title":"t","state":"open","html_url":"https://forge.test/o/r/issues/4"}"#;
const CLOSED_ISSUE: &str =
    r#"{"number":4,"title":"t","state":"closed","html_url":"https://forge.test/o/r/issues/4"}"#;
const LOCKED_ISSUE: &str = r#"{"number":4,"title":"t","state":"open","is_locked":true,"html_url":"https://forge.test/o/r/issues/4"}"#;
const PR: &str = r#"{"number":5,"title":"WIP: t","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}},"base":{"ref":"main","label":"main","sha":"def","repo":{"full_name":"o/r","name":"r","owner":{"login":"o"},"clone_url":"https://forge.test/o/r.git"}}}"#;
const CLOSED_PR: &str = r#"{"number":5,"title":"t","state":"closed","merged":false,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
const LOCKED_PR: &str = r#"{"number":5,"title":"t","state":"open","is_locked":true,"html_url":"https://forge.test/o/r/pulls/5"}"#;
const COMMENT: &str = r#"{"id":1,"body":"x","issue_url":"https://forge.test/o/r/issues/4"}"#;
const REVIEWS: &str = r#"[{"id":9,"state":"COMMENT","comments_count":1}]"#;
const REVIEW_COMMENTS: &str = r#"[{"id":123,"pull_request_review_id":9,"path":"a.rs","position":1,"original_position":0,"body":"x","html_url":"https://forge.test/o/r/pulls/5#issuecomment-123"}]"#;
const RESOLVED_COMMENTS: &str = r#"[{"id":123,"pull_request_review_id":9,"path":"a.rs","position":1,"original_position":0,"body":"x","resolver":{"login":"o"},"html_url":"https://forge.test/o/r/pulls/5#issuecomment-123"}]"#;

/// [`checkout`], on `feature`, the head branch of [`PR`], whose `refs/pull/5/head` the remote
/// advertises at a commit the clone has.
fn on_the_head_branch() -> forgejo_core::context::git::FakeGit {
    checkout()
        .with_advertised("refs/pull/5/head", "abc")
        .with_rev("abc^{commit}")
        .with_ancestor("refs/heads/feature", "abc^{commit}")
}
const ATTACHED: &str = r#"[{"id":3,"name":"a.txt"},{"id":6,"name":"Cargo.toml"}]"#;
/// What the instance says it takes.
pub const TAKES: (&str, &str) = ("/api/v1/settings/attachment", r#"{"enabled":true}"#);
const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");

pub const CASES: &[Case] = &[
    // ------------------------------------------------------------------------------------ issue
    Case {
        argv: &["issue", "attachment", "delete", "4", "a.txt", "-R", "o/r", "--yes"],
        reads: &[("/api/v1/repos/o/r/issues/4/assets", ATTACHED)],
        git: checkout,
    },
    Case {
        argv: &["issue", "attachment", "edit", "4", "a.txt", "--name", "b.txt", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4/assets", ATTACHED)],
        git: checkout,
    },
    Case {
        argv: &["issue", "attachment", "upload", "4", FILE, "--clobber", "-R", "o/r"],
        reads: &[TAKES, ("/api/v1/repos/o/r/issues/4/assets", ATTACHED)],
        git: checkout,
    },
    Case {
        argv: &["issue", "close", "4", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "comment", "4", "-R", "o/r", "-b", "hi"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "comment", "4", "-R", "o/r", "--delete", "1", "--yes"],
        reads: &[("/api/v1/repos/o/r/issues/comments/1", COMMENT)],
        git: checkout,
    },
    Case {
        argv: &["issue", "create", "-R", "o/r", "--title", "t", "--body", "b"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["issue", "delete", "4", "-R", "o/r", "--yes"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "depends", "add", "4", "-R", "o/r", "--blocked-by", "7"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "depends", "remove", "4", "-R", "o/r", "--blocks", "7"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "edit", "4", "-R", "o/r", "--title", "new"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "edit", "4", "-R", "o/r", "--add-blocked-by", "7", "--add-blocks", "8"],
        reads: &[
            ("/api/v1/repos/o/r/issues/7", ISSUE),
            ("/api/v1/repos/o/r/issues/8", ISSUE),
            ("/api/v1/repos/o/r/issues/4", ISSUE),
            ("/api/v1/repos/o/r/issues/4/dependencies", "[]"),
            ("/api/v1/repos/o/r/issues/4/blocks", "[]"),
        ],
        git: checkout,
    },
    Case {
        argv: &["issue", "edit", "4", "-R", "o/r", "--remove-project"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "lock", "4", "-R", "o/r", "-r", "resolved"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "pin", "4", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/issues/4", ISSUE),
            ("/api/v1/repos/o/r/new_pin_allowed", super::cases_pr::ROOM_TO_PIN),
        ],
        git: checkout,
    },
    Case {
        argv: &["issue", "reopen", "4", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4", CLOSED_ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "unlock", "4", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4", LOCKED_ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["issue", "unpin", "4", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    // --------------------------------------------------------------------------------------- pr
    Case {
        argv: &["pr", "attachment", "delete", "5", "a.txt", "-R", "o/r", "--yes"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/issues/5/assets", ATTACHED),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "attachment", "edit", "5", "a.txt", "--name", "b.txt", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/issues/5/assets", ATTACHED),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "attachment", "upload", "5", FILE, "--clobber", "-R", "o/r"],
        reads: &[
            TAKES,
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/issues/5/assets", ATTACHED),
        ],
        git: checkout,
    },
    // On the pull request's own branch: the first write is the fast-forward.
    Case {
        argv: &["pr", "checkout", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: on_the_head_branch,
    },
    // Under another name: the first write is the new branch, made at the fetched head.
    Case {
        argv: &["pr", "checkout", "5", "-R", "o/r", "-b", "review"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: on_the_head_branch,
    },
    Case {
        argv: &["pr", "close", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "comment", "5", "-R", "o/r", "-b", "hi"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "create", "-R", "o/r", "--title", "t", "--body", "b", "--base", "main"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &[
            "pr", "create", "-R", "o/r", "--agit", "--title", "t", "--body", "b", "--base", "main",
        ],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["pr", "edit", "5", "-R", "o/r", "--title", "new"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "edit", "5", "-R", "o/r", "--remove-project"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR), ("/api/v1/repos/o/r/issues/5", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["pr", "lock", "5", "-R", "o/r", "-r", "resolved"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "merge", "5", "-R", "o/r", "--merge"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "merge", "5", "-R", "o/r", "--squash", "-d"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/branches/feature", r#"{"name":"feature"}"#),
            ("/api/v1/repos/o/r/pulls", "[]"),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "merge", "5", "-R", "o/r", "--disable-auto"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "ready", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "reopen", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", CLOSED_PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "reply", "5", "-R", "o/r", "--to", "123", "-b", "done"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews", REVIEWS),
            ("/api/v1/repos/o/r/pulls/5/reviews/9/comments", REVIEW_COMMENTS),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "resolve", "5", "-R", "o/r", "--comment", "123"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews", REVIEWS),
            ("/api/v1/repos/o/r/pulls/5/reviews/9/comments", REVIEW_COMMENTS),
        ],
        git: checkout,
    },
    Case {
        argv: &["pr", "review", "5", "-R", "o/r", "--approve"],
        reads: &[("/api/v1/repos/o/r/pulls/5", PR), ("/api/v1/repos/o/r/pulls/5/reviews", "[]")],
        git: checkout,
    },
    Case {
        argv: &["pr", "unlock", "5", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/pulls/5", LOCKED_PR)],
        git: checkout,
    },
    Case {
        argv: &["pr", "unresolve", "5", "-R", "o/r", "--comment", "123"],
        reads: &[
            ("/api/v1/repos/o/r/pulls/5", PR),
            ("/api/v1/repos/o/r/pulls/5/reviews", REVIEWS),
            ("/api/v1/repos/o/r/pulls/5/reviews/9/comments", RESOLVED_COMMENTS),
        ],
        git: checkout,
    },
];
