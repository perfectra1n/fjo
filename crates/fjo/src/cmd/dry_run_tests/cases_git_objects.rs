//! Dry-run cases for `branch`, `commit` and `tag`. See the module docs in `mod.rs`.

use super::{Case, checkout};

/// The commit a `--source` or a `--target` is looked up as before the write.
const A_COMMIT: &str = r#"{"sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"}"#;

const NOTE_AT: &str = "/api/v1/repos/o/r/git/notes/f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed";
const NOTE: &str = r#"{"message":"text\n"}"#;

const MAIN: &str = "/api/v1/repos/o/r/branches/main";
const PROTECTED: &str = r#"{"name":"main","protected":true}"#;
const MAIN_RULE: &str = r#"[{"rule_name":"main","required_approvals":1}]"#;

const V_RULE: &str = r#"[{"id":7,"name_pattern":"v*","whitelist_usernames":["tester"]}]"#;

pub const CASES: &[Case] = &[
    // branch
    Case { argv: &["branch", "create", "topic"], reads: &[], git: checkout },
    Case {
        argv: &["branch", "create", "topic", "--source", "v1"],
        reads: &[("/api/v1/repos/o/r/git/commits/v1", A_COMMIT)],
        git: checkout,
    },
    Case { argv: &["branch", "rename", "topic", "topic-2"], reads: &[], git: checkout },
    Case {
        argv: &["branch", "delete", "topic", "--yes"],
        reads: &[("/api/v1/repos/o/r/pulls", "[]")],
        git: checkout,
    },
    Case {
        argv: &["branch", "protect", "main"],
        reads: &[("/api/v1/repos/o/r/branch_protections", "[]"), (MAIN, PROTECTED)],
        git: checkout,
    },
    Case {
        argv: &["branch", "protect", "main", "--required-approvals", "2"],
        reads: &[("/api/v1/repos/o/r/branch_protections", MAIN_RULE), (MAIN, PROTECTED)],
        git: checkout,
    },
    Case {
        argv: &["branch", "unprotect", "main", "--yes"],
        reads: &[("/api/v1/repos/o/r/branch_protections", MAIN_RULE)],
        git: checkout,
    },
    // commit
    Case {
        argv: &["commit", "note", "remove", "v1", "--yes"],
        reads: &[("/api/v1/repos/o/r/git/commits/v1", A_COMMIT), (NOTE_AT, NOTE)],
        git: checkout,
    },
    Case {
        argv: &["commit", "note", "set", "v1", "-m", "text"],
        reads: &[("/api/v1/repos/o/r/git/commits/v1", A_COMMIT)],
        git: checkout,
    },
    // tag
    Case { argv: &["tag", "create", "v1"], reads: &[], git: checkout },
    Case {
        argv: &["tag", "create", "v1", "--target", "main", "--message", "one"],
        reads: &[("/api/v1/repos/o/r/git/commits/main", A_COMMIT)],
        git: checkout,
    },
    Case {
        argv: &["tag", "delete", "v1", "--yes"],
        reads: &[("/api/v1/repos/o/r/git/refs/tags", "[]"), ("/api/v1/repos/o/r/releases", "[]")],
        git: checkout,
    },
    Case {
        argv: &["tag", "protect", "v*", "--add-allowed", "alice"],
        reads: &[("/api/v1/repos/o/r/tag_protections", "[]")],
        git: checkout,
    },
    Case {
        argv: &["tag", "protect", "v*", "--add-allowed", "alice"],
        reads: &[("/api/v1/repos/o/r/tag_protections", V_RULE)],
        git: checkout,
    },
    Case {
        argv: &["tag", "unprotect", "v*", "--yes"],
        reads: &[("/api/v1/repos/o/r/tag_protections", V_RULE)],
        git: checkout,
    },
];
