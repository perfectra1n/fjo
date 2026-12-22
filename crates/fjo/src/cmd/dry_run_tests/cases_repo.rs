//! Dry-run cases for `repo`, `release`, `label`, `milestone`, `project`, `wiki`, `topic`, `mirror`, `deploy-key`, `webhook`, `git-hook` and `transfer`. See the module docs in `mod.rs`.

use super::{Case, checkout, no_checkout};

/// A one-line OpenSSH public key for `deploy-key add`.
const KEY_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/deploy_key.pub");

/// A label file for `label import`.
const LABEL_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/labels.txt");

/// Any readable file will do as a release asset; nothing is uploaded.
const ASSET: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml");

const REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","clone_url":"https://forge.test/o/r.git","owner":{"login":"o"}}"#;
const MIRRORED: &str = r#"{"id":1,"name":"r","full_name":"o/r","mirror":true}"#;
const FLAGS: &str = r#"["featured"]"#;
const WIKI_REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","has_wiki":true,"has_wiki_contents":true,"wiki_clone_url":"https://forge.test/o/r.wiki.git"}"#;
const RELEASE: &str = r#"{"id":5,"tag_name":"v1","name":"v1","assets":[{"id":9,"name":"a.bin"}]}"#;
const LABELS: &str =
    r#"[{"id":1,"name":"bug","color":"ff0000"},{"id":2,"name":"docs","color":"00ff00"}]"#;
const MILESTONES: &str = r#"[{"id":1,"title":"v1","state":"open"}]"#;
/// The board every `project` case names: the one in the captured page [`BOARD_PAGE`].
pub const BOARD_TITLE: &str = "Fixture Kanban Board";

/// The projects index, one open board, in the shape `templates/projects/list.tmpl` renders.
const PROJECTS_PAGE: &str = r##"<div class="milestone-list"><li class="milestone-card">
    <h3><a class="muted tw-break-anywhere" href="/o/r/projects/1">Fixture Kanban Board</a></h3>
    <a class="link-action flex-text-inline" href data-url="/o/r/projects/1/close">Close</a>
    </li></div>"##;

/// The index of the closed ones, and every page past the first.
const NO_PROJECTS: &str = r#"<div class="milestone-list"></div>"#;

/// The board itself, as a real Forgejo rendered it. See `cmd::project::parse`.
const BOARD_PAGE: &str = include_str!("../../../tests/fixtures/projects/view-16.0.5.html");

/// An issue's page, for the internal id the board routes want.
const ISSUE_PAGE: &str = r#"<div class="issue-title-header" data-issue-id="4"></div>"#;

/// What every command that finds the board by title and then reads it needs. These are web pages:
/// Forgejo has no API for projects.
pub const BOARD: &[(&str, &str)] = &[
    ("/o/r/projects?state=open&page=1", PROJECTS_PAGE),
    ("/o/r/projects", NO_PROJECTS),
    ("/o/r/projects/1", BOARD_PAGE),
    ("/o/r/issues/4", ISSUE_PAGE),
];

/// An issue's page that names the board it is on.
const CARD_PAGE: &str = r#"<div class="issue-title-header" data-issue-id="4"></div>
    <div class="ui jump select-project dropdown"></div>
    <div class="ui select-project list"><div class="selected">
    <a class="item muted sidebar-item-link" href="/o/r/projects/1"><svg></svg>Fixture Kanban Board</a>
    </div></div>"#;

/// A board's edit form, in the shape `templates/projects/new.tmpl` renders.
const BOARD_FORM: &str = r#"<input name="title" placeholder="Title" value="Fixture Kanban Board" autofocus required>
    <textarea name="content" placeholder="Description">what it is for</textarea>
    <input type="hidden" name="card_type" value="images_and_text">"#;

/// A hook whose stored `Authorization` header Forgejo returns, and which an edit sends back.
pub const HOOK: &str = r#"{"id":3,"type":"forgejo","active":true,"events":["push"],
    "config":{"url":"https://hook.test/old","content_type":"json"},
    "authorization_header":"Bearer stored-header"}"#;

pub const CASES: &[Case] = &[
    // ---------------------------------------------------------------------------- repo
    Case { argv: &["repo", "archive", "o/r", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "unarchive", "o/r", "--yes"], reads: &[], git: no_checkout },
    Case {
        argv: &["repo", "avatar", "remove", "-R", "o/r", "--yes"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["repo", "avatar", "set", super::cases_misc::AVATAR, "-R", "o/r"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["repo", "clone", "o/r"],
        reads: &[("/api/v1/repos/o/r", REPO)],
        git: no_checkout,
    },
    Case {
        argv: &["repo", "convert", "o/r", "--yes"],
        reads: &[("/api/v1/repos/o/r", MIRRORED)],
        git: no_checkout,
    },
    Case { argv: &["repo", "create", "o/n", "--private"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "delete", "o/r", "--yes"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "edit", "o/r", "--description", "d"], reads: &[], git: no_checkout },
    Case {
        argv: &["repo", "flag", "add", "new", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/flags", FLAGS)],
        git: no_checkout,
    },
    Case {
        argv: &["repo", "flag", "clear", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/flags", FLAGS)],
        git: no_checkout,
    },
    Case {
        argv: &["repo", "flag", "remove", "featured", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/flags", FLAGS)],
        git: no_checkout,
    },
    Case {
        argv: &["repo", "flag", "set", "new", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/flags", FLAGS)],
        git: no_checkout,
    },
    Case { argv: &["repo", "fork", "o/r"], reads: &[], git: no_checkout },
    Case {
        argv: &["repo", "migrate", "https://example.com/a/b.git", "o/b", "--private"],
        reads: &[],
        git: no_checkout,
    },
    Case { argv: &["repo", "rename", "o/r", "n2"], reads: &[], git: no_checkout },
    Case { argv: &["repo", "set-default", "o/r"], reads: &[], git: checkout },
    Case {
        argv: &["repo", "sync", "o/r"],
        reads: &[("/api/v1/repos/o/r/sync_fork", r#"{"allowed":true,"commits_behind":2}"#)],
        git: no_checkout,
    },
    // ------------------------------------------------------------------------- release
    Case { argv: &["release", "create", "v1", "-R", "o/r"], reads: &[], git: checkout },
    Case {
        argv: &["release", "delete", "v1", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "delete-asset", "v1", "a.bin", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "edit", "v1", "--title", "t", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "edit-asset", "v1", "a.bin", "--name", "b.bin", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    Case {
        argv: &["release", "upload", "v1", ASSET, "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/releases/tags/v1", RELEASE)],
        git: checkout,
    },
    // --------------------------------------------------------------------------- label
    Case {
        argv: &["label", "clone", "a/b", "-R", "o/r"],
        reads: &[("/api/v1/repos/a/b/labels", LABELS), ("/api/v1/repos/o/r/labels", "[]")],
        git: checkout,
    },
    Case {
        argv: &["label", "create", "bug", "-c", "ff0000", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", "[]")],
        git: checkout,
    },
    Case {
        argv: &["label", "create", "bug", "-c", "00ff00", "--update-existing", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", LABELS)],
        git: checkout,
    },
    Case {
        argv: &["label", "delete", "bug", "docs", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", LABELS)],
        git: checkout,
    },
    Case {
        argv: &["label", "edit", "bug", "--name", "x", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", LABELS)],
        git: checkout,
    },
    Case {
        argv: &["label", "import", LABEL_FILE, "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/labels", "[]")],
        git: checkout,
    },
    // ----------------------------------------------------------------------- milestone
    Case {
        argv: &["milestone", "close", "v1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "create", "v2", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "delete", "v1", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "edit", "v1", "--title", "v2", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    Case {
        argv: &["milestone", "issue", "add", "v1", "4", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/milestones", MILESTONES),
            ("/api/v1/repos/o/r/issues/4", r#"{"number":4}"#),
        ],
        git: checkout,
    },
    Case {
        argv: &["milestone", "issue", "remove", "v1", "4", "-R", "o/r"],
        reads: &[
            ("/api/v1/repos/o/r/milestones", MILESTONES),
            ("/api/v1/repos/o/r/issues/4", r#"{"number":4,"milestone":{"id":1}}"#),
        ],
        git: checkout,
    },
    Case {
        argv: &["milestone", "reopen", "v1", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/milestones", MILESTONES)],
        git: checkout,
    },
    // ------------------------------------------------------------------------- project
    Case { argv: &["project", "create", "B", "-R", "o/r"], reads: BOARD, git: checkout },
    Case {
        argv: &["project", "edit", BOARD_TITLE, "--title", "X", "-R", "o/r"],
        reads: &[
            ("/o/r/projects?state=open&page=1", PROJECTS_PAGE),
            ("/o/r/projects", NO_PROJECTS),
            ("/o/r/projects/1/edit", BOARD_FORM),
        ],
        git: checkout,
    },
    Case { argv: &["project", "close", BOARD_TITLE, "-R", "o/r"], reads: BOARD, git: checkout },
    Case { argv: &["project", "reopen", BOARD_TITLE, "-R", "o/r"], reads: BOARD, git: checkout },
    Case {
        argv: &["project", "delete", BOARD_TITLE, "--yes", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "card", "add", "4", "--project", BOARD_TITLE, "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &[
            "project",
            "card",
            "move",
            "4",
            "--project",
            BOARD_TITLE,
            "--to",
            "Done",
            "-R",
            "o/r",
        ],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "card", "remove", "4", "-R", "o/r"],
        reads: &[("/o/r/issues/4", CARD_PAGE)],
        git: checkout,
    },
    Case {
        argv: &["project", "column", "add", BOARD_TITLE, "New", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "column", "delete", BOARD_TITLE, "Done", "--yes", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "column", "edit", BOARD_TITLE, "Done", "--title", "X", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    Case {
        argv: &["project", "column", "move", BOARD_TITLE, "Done", "--first", "-R", "o/r"],
        reads: BOARD,
        git: checkout,
    },
    // ---------------------------------------------------------------------------- wiki
    Case {
        argv: &["wiki", "clone", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r", WIKI_REPO)],
        git: no_checkout,
    },
    Case { argv: &["wiki", "create", "P", "-b", "x", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["wiki", "delete", "P", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["wiki", "edit", "P", "-b", "x", "-R", "o/r"], reads: &[], git: checkout },
    // --------------------------------------------------------------------------- topic
    Case { argv: &["topic", "add", "x", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["topic", "remove", "x", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["topic", "set", "x", "-R", "o/r"], reads: &[], git: checkout },
    // -------------------------------------------------------------------------- mirror
    Case {
        argv: &["mirror", "add", "https://elsewhere.test/r.git", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["mirror", "delete", "m1", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case {
        argv: &["mirror", "sync", "-R", "o/r"],
        reads: &[(
            "/api/v1/repos/o/r/push_mirrors",
            r#"[{"remote_name":"m1","remote_address":"https://elsewhere.test/r.git"}]"#,
        )],
        git: checkout,
    },
    // ---------------------------------------------------------------------- deploy-key
    Case { argv: &["deploy-key", "add", KEY_FILE, "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["deploy-key", "delete", "3", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    // ------------------------------------------------------------------------- webhook
    Case {
        argv: &["webhook", "create", "--url", "https://hook.test", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["webhook", "delete", "3", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case {
        argv: &["webhook", "edit", "3", "--url", "https://hook.test", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/hooks/3", HOOK)],
        git: checkout,
    },
    Case { argv: &["webhook", "test", "3", "-R", "o/r"], reads: &[], git: checkout },
    // Neither file exists: a dry run reads no secret, so reaching the write proves it.
    Case {
        argv: &[
            "webhook",
            "create",
            "--url",
            "https://hook.test",
            "--secret-file",
            "/nonexistent/fjo/secret",
            "--authorization-header-file",
            "/nonexistent/fjo/header",
            "-R",
            "o/r",
        ],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &[
            "webhook",
            "edit",
            "3",
            "--authorization-header-file",
            "/nonexistent/fjo/header",
            "-R",
            "o/r",
        ],
        reads: &[],
        git: checkout,
    },
    // ------------------------------------------------------------------------ git-hook
    Case {
        argv: &["git-hook", "disable", "pre-receive", "--yes", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["git-hook", "edit", "pre-receive", "-b", "x", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    // ------------------------------------------------------------------------ transfer
    Case { argv: &["transfer", "accept", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["transfer", "reject", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    Case { argv: &["transfer", "start", "bob", "--yes", "-R", "o/r"], reads: &[], git: checkout },
];
