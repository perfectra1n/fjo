//! Dry-run cases for what `fjo pr` does beyond the pull request itself: its place on the list, its
//! head branch and its reviews. See the module docs in `mod.rs`.

use super::{Case, checkout};

const PR: &str = r#"{"number":5,"title":"t","state":"open","merged":false,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;
/// The instance has a place left for one more pin.
pub const ROOM_TO_PIN: &str = r#"{"issues":true,"pull_requests":true}"#;
const UNPINNED: &str = r#"{"number":5,"title":"t","pin_order":0}"#;
const PINNED_PR: &str = r#"{"number":5,"title":"t","state":"open","pin_order":2,"html_url":"https://forge.test/o/r/pulls/5","head":{"ref":"feature","label":"feature","sha":"abc"},"base":{"ref":"main","label":"main","sha":"def"}}"#;

pub const CASES: &[Case] = &[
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
