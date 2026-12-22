//! Dry-run cases for `branch` and `tag`. See the module docs in `mod.rs`.

use super::{Case, checkout};

/// The commit a `--source` or a `--target` is looked up as before the write.
const A_COMMIT: &str = r#"{"sha":"f36d1a7c0ffee0ddba11f00dfeedface0b5e55ed"}"#;

const MAIN_RULE: &str = r#"[{"rule_name":"main","required_approvals":1}]"#;

pub const CASES: &[Case] = &[
    // branch
    Case { argv: &["branch", "create", "topic"], reads: &[], git: checkout },
    Case {
        argv: &["branch", "create", "topic", "--source", "v1"],
        reads: &[("/api/v1/repos/o/r/git/commits/v1", A_COMMIT)],
        git: checkout,
    },
    Case { argv: &["branch", "rename", "topic", "topic-2"], reads: &[], git: checkout },
    Case { argv: &["branch", "delete", "topic", "--yes"], reads: &[], git: checkout },
    Case {
        argv: &["branch", "protect", "main"],
        reads: &[("/api/v1/repos/o/r/branch_protections", "[]")],
        git: checkout,
    },
    Case {
        argv: &["branch", "protect", "main", "--required-approvals", "2"],
        reads: &[("/api/v1/repos/o/r/branch_protections", MAIN_RULE)],
        git: checkout,
    },
    Case {
        argv: &["branch", "unprotect", "main", "--yes"],
        reads: &[("/api/v1/repos/o/r/branch_protections", MAIN_RULE)],
        git: checkout,
    },
];
