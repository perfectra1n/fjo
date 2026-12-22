//! Dry-run cases for `run`, `ci`, `workflow`, `secret`, `variable` and `package`. See the module docs in `mod.rs`.

use super::{Case, checkout, no_checkout};

/// The one workflow file `workflow enable` and `disable` look up before switching it.
const WORKFLOWS: &[(&str, &str)] = &[(
    "/api/v1/repos/o/r/contents/.forgejo/workflows",
    r#"[{"name":"ci.yml","path":".forgejo/workflows/ci.yml","type":"file"}]"#,
)];

/// Run 6442 of `o/r`: finished, failed, and so eligible for every kind of rerun.
const RUN: &str = r#"{"id":6442,"index_in_repo":12,"workflow_id":"ci.yml","status":"failure","event":"push","commit_sha":"f36d1a7c0ffee0000000000000000000000000aa"}"#;

/// Run 6443, which has not ended and so can be cancelled.
const RUNNING: &str = r#"{"id":6443,"index_in_repo":13,"workflow_id":"ci.yml","status":"running"}"#;

/// The jobs of run 6442: two that failed, one that was cancelled for needing the first, and one
/// that passed.
const JOBS: &str = r#"[
    {"id":901,"run_id":6442,"name":"build","status":"failure","attempt":1},
    {"id":903,"run_id":6442,"name":"deploy","status":"cancelled","attempt":1,"needs":["build"]},
    {"id":902,"run_id":6442,"name":"test","status":"failure","attempt":1},
    {"id":904,"run_id":6442,"name":"lint","status":"success","attempt":1}
]"#;
const JOB_BUILD: &str = r#"{"id":901,"run_id":6442,"name":"build","status":"failure","attempt":1}"#;
const JOB_TEST: &str = r#"{"id":902,"run_id":6442,"name":"test","status":"failure","attempt":1}"#;
const JOB_DEPLOY: &str = r#"{"id":903,"run_id":6442,"name":"deploy","status":"cancelled","attempt":1,"needs":["build"]}"#;

/// What rerunning the failed jobs reads: the jobs, then each again just before its request.
const RERUN_FAILED: &[(&str, &str)] = &[
    ("/api/v1/repos/o/r/actions/runs/6442", RUN),
    ("/api/v1/repos/o/r/actions/runs", RUNS_FOR_SHA),
    ("/api/v1/repos/o/r/actions/runs/6442/jobs", JOBS),
    ("/api/v1/repos/o/r/actions/jobs/901", JOB_BUILD),
    ("/api/v1/repos/o/r/actions/jobs/902", JOB_TEST),
    ("/api/v1/repos/o/r/actions/jobs/903", JOB_DEPLOY),
];

/// The full SHA `fjo ci` resolves to, given as it is so no lookup is needed.
const SHA: &str = "f36d1a7c0ffee0000000000000000000000000aa";

/// The runs for [`SHA`], answering `fjo ci`'s lookup: one failed run.
const RUNS_FOR_SHA: &str = r#"{"total_count":1,"workflow_runs":[{"id":6442,"index_in_repo":12,"workflow_id":"ci.yml","status":"failure","event":"push","commit_sha":"f36d1a7c0ffee0000000000000000000000000aa"}]}"#;

/// Two names, for `--env-file`.
const ENV_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/actions.env");

const PACKAGE: &str = r#"{"id":3,"name":"mycrate","version":"1.0.0","type":"cargo"}"#;

/// The versions of `o`'s cargo package `mycrate`: one, linked to `o/r`.
const LINKED_VERSIONS: &str = r#"[{"id":3,"name":"mycrate","version":"1.0.0","type":"cargo","repository":{"full_name":"o/r","name":"r"}}]"#;

/// The same package before any link.
const UNLINKED_VERSIONS: &str =
    r#"[{"id":3,"name":"mycrate","version":"1.0.0","type":"cargo","repository":null}]"#;

/// A file `package upload` sends; a dry run reports its size and path and never reads it.
const UPLOAD_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/cmd/dry_run_tests/fixtures/tool.bin");

pub const CASES: &[Case] = &[
    // No value at all: a dry run does not ask for one, and previews it masked.
    Case { argv: &["secret", "set", "TOKEN", "-R", "o/r"], reads: &[], git: checkout },
    // ---------------------------------------------------------------------------------- run
    Case {
        argv: &["run", "rerun", "6442", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6442", RUN)],
        git: checkout,
    },
    Case {
        argv: &["run", "rerun", "6442", "--failed", "-R", "o/r"],
        reads: RERUN_FAILED,
        git: checkout,
    },
    Case {
        argv: &["run", "rerun", "6442", "--job", "build", "-R", "o/r"],
        reads: RERUN_FAILED,
        git: checkout,
    },
    Case {
        argv: &["run", "cancel", "6443", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6443", RUNNING)],
        git: checkout,
    },
    Case {
        argv: &["run", "delete", "6442", "--yes", "-R", "o/r"],
        reads: &[("/api/v1/repos/o/r/actions/runs/6442", RUN)],
        git: checkout,
    },
    // ------------------------------------------------------------------------------- runner
    Case { argv: &["runner", "create", "builder", "-R", "o/r"], reads: &[], git: checkout },
    Case {
        argv: &["runner", "delete", "id:3", "--yes", "--user"],
        reads: &[("/api/v1/user/actions/runners/3", r#"{"id":3,"name":"builder","owner_id":1}"#)],
        git: no_checkout,
    },
    // Reading the token makes one when there is none.
    Case { argv: &["runner", "token", "-R", "o/r"], reads: &[], git: checkout },
    // ----------------------------------------------------------------------------------- ci
    Case { argv: &["ci", "rerun", SHA, "-R", "o/r"], reads: RERUN_FAILED, git: checkout },
    // ----------------------------------------------------------------------------- workflow
    Case {
        argv: &["workflow", "run", "ci.yml", "--ref", "main", "-f", "env=staging", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["workflow", "enable", "ci.yml", "-R", "o/r"], reads: WORKFLOWS, git: checkout },
    Case { argv: &["workflow", "disable", "ci.yml", "-R", "o/r"], reads: WORKFLOWS, git: checkout },
    // ------------------------------------------------------------------------------- secret
    Case {
        argv: &["secret", "set", "TOKEN", "--body", "s3cret", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case {
        argv: &["secret", "set", "TOKEN", "--body", "s3cret", "--org", "acme"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["secret", "set", "TOKEN", "--body", "s3cret", "--user"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["secret", "set", "--env-file", ENV_FILE, "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    Case { argv: &["secret", "delete", "TOKEN", "--yes", "-R", "o/r"], reads: &[], git: checkout },
    // ----------------------------------------------------------------------------- variable
    Case {
        argv: &["variable", "set", "REGION", "eu-west", "-R", "o/r"],
        reads: &[(
            "/api/v1/repos/o/r/actions/variables/REGION",
            r#"{"name":"REGION","data":"us"}"#,
        )],
        git: checkout,
    },
    Case {
        argv: &["variable", "set", "REGION", "eu-west", "--user"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["variable", "set", "--env-file", ENV_FILE, "--org", "acme"],
        reads: &[],
        git: no_checkout,
    },
    Case {
        argv: &["variable", "delete", "REGION", "--yes", "-R", "o/r"],
        reads: &[],
        git: checkout,
    },
    // ------------------------------------------------------------------------------ package
    Case {
        argv: &[
            "package", "delete", "mycrate", "1.0.0", "--owner", "o", "--type", "cargo", "--yes",
        ],
        reads: &[("/api/v1/packages/o/cargo/mycrate/1.0.0", PACKAGE)],
        git: no_checkout,
    },
    Case {
        argv: &["package", "delete", "mycrate", "--owner", "o", "--yes"],
        reads: &[(
            "/api/v1/packages/o",
            "[{\"id\":3,\"name\":\"mycrate\",\"version\":\"1.0.0\",\"type\":\"cargo\"}]",
        )],
        git: no_checkout,
    },
    Case {
        argv: &[
            "package", "delete", "mycrate", "--all", "--owner", "o", "--type", "cargo", "--yes",
        ],
        reads: &[("/api/v1/packages/o", UNLINKED_VERSIONS)],
        git: no_checkout,
    },
    Case {
        argv: &["package", "link", "mycrate", "r", "--owner", "o", "--type", "cargo"],
        reads: &[("/api/v1/packages/o", UNLINKED_VERSIONS)],
        git: no_checkout,
    },
    Case {
        argv: &["package", "unlink", "mycrate", "--owner", "o", "--type", "cargo"],
        reads: &[("/api/v1/packages/o", LINKED_VERSIONS)],
        git: no_checkout,
    },
    // The version does not exist yet: its file listing answers `[]`.
    Case {
        argv: &["package", "upload", "tool", "1.0", UPLOAD_FILE, "--owner", "o"],
        reads: &[("/api/v1/packages/o/generic/tool/1.0/files", "[]")],
        git: no_checkout,
    },
];
