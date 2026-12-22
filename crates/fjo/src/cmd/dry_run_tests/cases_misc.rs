//! Dry-run cases for everything else: `admin`, `quota`, `org`, `team`, `user`, `notification`, `reaction`, `block`, `stopwatch`, `times`, `search`, `status`, `nodeinfo`, `auth`, `alias`, `config`, `completion`, `upgrade` and `browse`. See the module docs in `mod.rs`.

use super::{Case, checkout, no_checkout};

/// Key files for `user ssh-key add` and `user gpg-key add`, which read their material from disk.
const SSH_KEY: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/id_ed25519.pub");
const GPG_KEY: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/key.asc");

/// A detached signature for `user gpg-key verify`, which reads it from disk.
const GPG_SIGNATURE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/token.sig");

/// A picture for `org avatar set` and `user avatar set`.
pub(super) const AVATAR: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/avatar.png");

const ME: &str = r#"{"id":1,"login":"tester","username":"tester"}"#;
const USER: &str = r#"{"id":5,"login":"u"}"#;
const TEAM: &str = r#"[{"id":7,"name":"devs","permission":"write"}]"#;
const ISSUE: &str =
    r#"{"number":4,"title":"t","state":"open","html_url":"https://forge.test/o/r/issues/4"}"#;

const KEYS: &str = r#"[{"id":3,"title":"laptop","key":"ssh-ed25519 AAAA u@laptop"}]"#;
const EMAILS: &str = r#"[{"email":"b@x.test","primary":false,"verified":true}]"#;
const CRON: &str = r#"[{"name":"update_mirrors","schedule":"@every 10m","exec_times":1}]"#;
const RUNNING: &str = r#"[{"issue_index":4,"issue_title":"t","repo_name":"r","repo_owner_name":"o","seconds":60,"duration":"1m0s","created":"2026-01-01T00:00:00Z"}]"#;

const RUNNERS: &str = r#"[{"id":3,"name":"builder"}]"#;

pub const CASES: &[Case] = &[
    // admin
    Case { argv: &["admin", "adopt", "adopt", "o/r"], reads: &[], git: no_checkout },
    Case { argv: &["admin", "adopt", "delete", "o/r", "--yes"], reads: &[], git: no_checkout },
    Case {
        argv: &["admin", "cron", "run", "update_mirrors", "--yes"],
        reads: &[("/api/v1/admin/cron", CRON)],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "org", "create", "--owner", "u", "acme"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["admin", "repo", "create", "--owner", "u", "r"], reads: &[], git: no_checkout },
    Case {
        argv: &["admin", "runner", "delete", "3", "--yes"],
        reads: &[("/api/v1/admin/actions/runners", RUNNERS)],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "user", "create", "--email", "u@forge.test", "--password", "pw", "u"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "user", "create", "--email", "u@forge.test", "--password-file", "-", "u"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["admin", "user", "delete", "u", "--yes"], reads: &[], git: no_checkout },
    Case {
        argv: &["admin", "user", "email", "delete", "u", "b@x.test", "--yes"],
        reads: &[("/api/v1/admin/users/u/emails", EMAILS)],
        git: no_checkout,
    },
    Case { argv: &["admin", "user", "key", "add", "u", SSH_KEY], reads: &[], git: no_checkout },
    Case {
        argv: &["admin", "user", "key", "delete", "u", "3", "--yes"],
        reads: &[("/api/v1/users/u/keys", KEYS)],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "user", "token", "create", "u", "ci", "--scope", "read:user"],
        reads: &[("/api/v1/users/u", USER)],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "user", "token", "delete", "u", "ci", "--yes"],
        reads: &[("/api/v1/admin/users/u/tokens", r#"[{"id":9,"name":"ci"}]"#)],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "user", "rename", "u", "v", "--yes"],
        reads: &[("/api/v1/users/u", USER), ("/api/v1/users/u/repos", "[]")],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "user", "edit", "u", "--full-name", "U"],
        reads: &[],
        git: no_checkout,
    },
    // quota: administrator routes, whichever of the two groups spells them
    Case {
        argv: &["quota", "rules", "create", "small", "--bytes", "1GiB", "--subject", "size:all"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["quota", "rules", "edit", "small", "--bytes", "2GiB"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["quota", "rules", "delete", "small", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["quota", "groups", "create", "team"], reads: &[], git: no_checkout },
    Case { argv: &["quota", "groups", "delete", "team", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["quota", "groups", "add-rule", "team", "small"], reads: &[], git: no_checkout },
    Case {
        argv: &["quota", "groups", "remove-rule", "team", "small"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["quota", "groups", "add-user", "team", "u"], reads: &[], git: no_checkout },
    Case { argv: &["quota", "groups", "remove-user", "team", "u"], reads: &[], git: no_checkout },
    Case {
        argv: &[
            "admin",
            "quota",
            "rule",
            "create",
            "small",
            "--bytes",
            "1024",
            "--subject",
            "size:all",
        ],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "quota", "rule", "edit", "small", "--bytes", "2048"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "quota", "rule", "delete", "small", "--yes"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["admin", "quota", "group", "create", "team"], reads: &[], git: no_checkout },
    Case {
        argv: &["admin", "quota", "group", "delete", "team", "--yes"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "quota", "group", "add-rule", "team", "small"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "quota", "group", "remove-rule", "team", "small"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "quota", "group", "add-user", "team", "u"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["admin", "quota", "group", "remove-user", "team", "u"],
        reads: &[],
        git: no_checkout,
    },
    // org
    Case { argv: &["org", "avatar", "remove", "acme", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["org", "avatar", "set", "acme", AVATAR], reads: &[], git: no_checkout },
    Case { argv: &["org", "create", "acme"], reads: &[], git: no_checkout },
    Case { argv: &["org", "delete", "acme", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["org", "edit", "acme", "-d", "d"], reads: &[], git: no_checkout },
    Case {
        argv: &["org", "member", "add", "acme", "u", "--team", "devs"],
        reads: &[("/api/v1/orgs/acme/teams", TEAM)],
        git: no_checkout,
    },
    Case { argv: &["org", "member", "conceal", "acme", "u"], reads: &[], git: no_checkout },
    Case {
        argv: &["org", "member", "publicize", "acme"],
        reads: &[("/api/v1/user", ME)],
        git: no_checkout,
    },
    Case {
        argv: &["org", "member", "remove", "acme", "u", "--yes"],
        reads: &[("/api/v1/orgs/acme/members/u", "")],
        git: no_checkout,
    },
    Case {
        argv: &["org", "rename", "acme", "corp", "--yes"],
        reads: &[("/api/v1/orgs/acme", r#"{"id":3,"username":"acme"}"#)],
        git: no_checkout,
    },
    // team
    Case {
        argv: &["team", "create", "acme", "devs", "--unit", "code=read"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["team", "delete", "acme", "devs", "--yes"],
        reads: &[("/api/v1/orgs/acme/teams", TEAM)],
        git: no_checkout,
    },
    Case {
        argv: &["team", "edit", "acme", "devs", "-d", "d"],
        reads: &[("/api/v1/orgs/acme/teams", TEAM)],
        git: no_checkout,
    },
    Case {
        argv: &["team", "member", "add", "acme", "devs", "u"],
        reads: &[("/api/v1/orgs/acme/teams", TEAM)],
        git: no_checkout,
    },
    Case {
        argv: &["team", "member", "remove", "acme", "devs", "u"],
        reads: &[("/api/v1/orgs/acme/teams", TEAM), ("/api/v1/teams/7/members/u", USER)],
        git: no_checkout,
    },
    Case {
        argv: &["team", "repo", "add", "acme", "devs", "r"],
        reads: &[("/api/v1/orgs/acme/teams", TEAM)],
        git: no_checkout,
    },
    Case {
        argv: &["team", "repo", "remove", "acme", "devs", "r"],
        reads: &[("/api/v1/orgs/acme/teams", TEAM), ("/api/v1/teams/7/repos/acme/r", "{}")],
        git: no_checkout,
    },
    // user
    Case { argv: &["user", "avatar", "remove", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["user", "avatar", "set", AVATAR], reads: &[], git: no_checkout },
    Case { argv: &["user", "edit", "--full-name", "U"], reads: &[], git: no_checkout },
    Case { argv: &["user", "email", "add", "b@x.test"], reads: &[], git: no_checkout },
    Case {
        argv: &["user", "email", "delete", "b@x.test", "--yes"],
        reads: &[("/api/v1/user/emails", EMAILS)],
        git: no_checkout,
    },
    Case { argv: &["user", "follow", "u"], reads: &[], git: no_checkout },
    Case { argv: &["user", "unfollow", "u"], reads: &[], git: no_checkout },
    Case { argv: &["user", "star", "o/r"], reads: &[], git: no_checkout },
    Case { argv: &["user", "unstar", "o/r"], reads: &[], git: no_checkout },
    Case { argv: &["user", "watch", "o/r"], reads: &[], git: no_checkout },
    Case { argv: &["user", "unwatch", "o/r"], reads: &[], git: no_checkout },
    Case { argv: &["user", "gpg-key", "add", GPG_KEY], reads: &[], git: no_checkout },
    Case { argv: &["user", "gpg-key", "delete", "3", "--yes"], reads: &[], git: no_checkout },
    Case {
        argv: &["user", "gpg-key", "verify", "ABCDEF0123456789", GPG_SIGNATURE],
        reads: &[(
            "/api/v1/user/gpg_keys",
            r#"[{"id":3,"key_id":"ABCDEF0123456789","verified":false}]"#,
        )],
        git: no_checkout,
    },
    Case { argv: &["user", "ssh-key", "add", SSH_KEY], reads: &[], git: no_checkout },
    Case { argv: &["user", "ssh-key", "delete", "3", "--yes"], reads: &[], git: no_checkout },
    // Authenticates with the account's password, which a dry run does not ask for: the POST it
    // would authenticate is withheld (see `user::basic_api`).
    Case {
        argv: &["user", "token", "create", "ci", "--username", "tester"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["user", "token", "delete", "ci", "--yes"],
        reads: &[("/api/v1/user", ME)],
        git: no_checkout,
    },
    // notification
    Case { argv: &["notification", "pin", "5"], reads: &[], git: no_checkout },
    Case { argv: &["notification", "unpin", "5"], reads: &[], git: no_checkout },
    Case { argv: &["notification", "pin", "5", "6"], reads: &[], git: no_checkout },
    Case { argv: &["notification", "unpin", "5", "6"], reads: &[], git: no_checkout },
    // A read made a write by its flag: the viewed thread is marked read.
    Case {
        argv: &["notification", "view", "5", "--mark-read"],
        reads: &[(
            "/api/v1/notifications/threads/5",
            r#"{"id":5,"unread":true,"pinned":false,"subject":{"title":"t","type":"Issue"}}"#,
        )],
        git: no_checkout,
    },
    Case { argv: &["notification", "read", "5"], reads: &[], git: no_checkout },
    Case { argv: &["notification", "unread", "5"], reads: &[], git: no_checkout },
    // A read made a write by its flag: the threads it lists are each marked read.
    Case {
        argv: &["notification", "list", "--mark-read"],
        reads: &[(
            "/api/v1/notifications",
            r#"[{"id":1,"unread":true,"pinned":false},{"id":2,"unread":true,"pinned":false}]"#,
        )],
        git: no_checkout,
    },
    // reaction
    Case {
        argv: &["reaction", "add", "--issue", "4", "+1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    Case {
        argv: &["reaction", "remove", "--issue", "4", "+1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/issues/4", ISSUE)],
        git: checkout,
    },
    // block
    Case { argv: &["block", "add", "u"], reads: &[], git: no_checkout },
    Case { argv: &["block", "remove", "u"], reads: &[], git: no_checkout },
    // stopwatch
    Case {
        argv: &["stopwatch", "start", "4", "-R", "o/r"],
        reads: &[("/api/v1/user/stopwatches", "[]")],
        git: checkout,
    },
    Case {
        argv: &["stopwatch", "stop"],
        reads: &[("/api/v1/user/stopwatches", RUNNING)],
        git: no_checkout,
    },
    Case {
        argv: &["stopwatch", "cancel", "--yes"],
        reads: &[("/api/v1/user/stopwatches", RUNNING)],
        git: no_checkout,
    },
    // times
    Case { argv: &["times", "add", "4", "1h", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["times", "delete", "4", "9", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["times", "reset", "4", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    // auth
    // Not an HTTP write: it records its `git config --global` steps in the dry-run log itself.
    // Its configuration comes from the test seam (`auth::common::Setup::load`).
    Case { argv: &["auth", "setup-git"], reads: &[], git: no_checkout },
    Case { argv: &["auth", "setup-git", "--keep-helpers"], reads: &[], git: no_checkout },
    Case { argv: &["auth", "setup-git", "--local"], reads: &[], git: checkout },
];
