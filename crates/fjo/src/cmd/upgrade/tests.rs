//! The whole upgrade, against a fake transport and a real temporary directory.
//!
//! These drive [`perform`] — everything `run` does between reading the environment and writing
//! the summary — so the invariants that matter are checked on real files: what is at the
//! binary's path afterwards, and what else is in its directory. The "binary" is a shell script,
//! which is why most of this is Unix-only; the process-level end-to-end test in
//! `crates/fjo/tests/upgrade.rs` covers the same ground through the real executable.

use forgejo_core::http::FakeTransport;
use forgejo_core::http::Method;
use forgejo_core::http::transport::Canned;

use super::*;

const TRIPLE: &str = "x86_64-unknown-linux-gnu";
const OLD: &[u8] = b"#!/bin/sh\necho 'fjo 0.3.4 (Forgejo API 17.0.3)'\n";

fn v(s: &str) -> Version {
    Version::parse(s).unwrap()
}

fn endpoints() -> Endpoints {
    Endpoints {
        api: "https://api.example.test/releases".to_owned(),
        download: "https://dl.example.test/download".to_owned(),
        overridden: false,
    }
}

/// A stand-in release binary: a script that answers `--version` as that release would.
fn binary(version: &str) -> Vec<u8> {
    format!("#!/bin/sh\necho 'fjo {version} (Forgejo API 17.0.3)'\n").into_bytes()
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

fn listing(tags: &[&str]) -> String {
    let entries: Vec<String> = tags
        .iter()
        .map(|t| format!(r#"{{"tag_name":"{t}","draft":false,"prerelease":false}}"#))
        .collect();
    format!("[{}]", entries.join(","))
}

/// A transport serving a release list and, for each `(version, bytes, checksum)`, the binary and
/// its checksum file in `shasum` format.
fn serving(tags: &[&str], assets: &[(&str, Vec<u8>, String)]) -> FakeTransport {
    let mut t = FakeTransport::new().on(Method::GET, "/releases", Canned::json(200, listing(tags)));
    for (version, bytes, checksum) in assets {
        let name = format!("fjo-v{version}-{TRIPLE}");
        t = t
            .on(
                Method::GET,
                &format!("/download/v{version}/{name}"),
                Canned::bytes(200, "application/octet-stream", bytes.clone()),
            )
            .on(
                Method::GET,
                &format!("/download/v{version}/{name}.sha256"),
                Canned::text(200, format!("{checksum}  {name}\n")),
            );
    }
    t
}

struct Install {
    _dir: tempfile::TempDir,
    exe: PathBuf,
}

impl Install {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let exe = std::fs::canonicalize(dir.path()).unwrap().join("fjo");
        std::fs::write(&exe, OLD).unwrap();
        Self { _dir: dir, exe }
    }

    fn job(&self) -> Job {
        Job {
            current: v("0.3.4"),
            wanted: None,
            triple: TRIPLE,
            exe: self.exe.clone(),
            check: false,
            force: false,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        std::fs::read(&self.exe).unwrap()
    }

    /// Every file in the binary's directory. One entry, `fjo`, is the only acceptable answer
    /// after any run, successful or not.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.exe.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

fn go(job: &Job, t: &FakeTransport) -> Result<Outcome> {
    let e = endpoints();
    let source = Source { transport: t, endpoints: &e, debug: false };
    crate::runtime::block_on_value(perform(job, &source, &Term::piped()))
}

fn upgrade_problem(e: &Error) -> &UpgradeProblem {
    match e.kind() {
        ErrorKind::Upgrade(p) => p,
        other => panic!("expected an upgrade problem, got {other:?}"),
    }
}

fn paths(t: &FakeTransport) -> Vec<String> {
    t.calls().into_iter().map(|c| c.path).collect()
}

#[test]
#[cfg(unix)]
fn a_newer_release_replaces_the_binary_and_leaves_nothing_else_behind() {
    use std::os::unix::fs::PermissionsExt;
    let new = binary("0.3.5");
    let t = serving(&["gea-v9.9.9", "v0.3.5", "v0.3.4"], &[("0.3.5", new.clone(), sha256(&new))]);
    let inst = Install::new();

    let outcome = go(&inst.job(), &t).unwrap();
    assert_eq!(outcome, Outcome { target: v("0.3.5"), decision: Decision::Install, updated: true });
    assert_eq!(inst.bytes(), new);
    assert_eq!(std::fs::metadata(&inst.exe).unwrap().permissions().mode() & 0o777, 0o755);
    assert_eq!(inst.files(), ["fjo"]);
}

/// Bug this prevents: installing bytes that are not the released ones. The original must be
/// byte-identical afterwards and the staging file must be gone.
#[test]
#[cfg(unix)]
fn a_checksum_mismatch_leaves_the_original_untouched_and_no_temp_file() {
    let new = binary("0.3.5");
    let t = serving(&["v0.3.5"], &[("0.3.5", new, "0".repeat(64))]);
    let inst = Install::new();

    let err = go(&inst.job(), &t).unwrap_err();
    let UpgradeProblem::ChecksumMismatch { expected, actual, asset } = upgrade_problem(&err) else {
        panic!("{err:?}")
    };
    assert_eq!(expected, &"0".repeat(64));
    assert_eq!(actual, &sha256(&binary("0.3.5")));
    assert_eq!(asset, &format!("fjo-v0.3.5-{TRIPLE}"));
    assert_eq!(inst.bytes(), OLD);
    assert_eq!(inst.files(), ["fjo"]);
}

/// Bug this prevents: a mislabelled asset. It hashes correctly and is still the wrong program,
/// which only running it can show.
#[test]
#[cfg(unix)]
fn a_binary_that_reports_the_wrong_version_is_not_installed() {
    let wrong = binary("0.3.3");
    let t = serving(&["v0.3.5"], &[("0.3.5", wrong.clone(), sha256(&wrong))]);
    let inst = Install::new();

    let err = go(&inst.job(), &t).unwrap_err();
    let UpgradeProblem::Unusable { expected_version, cause, .. } = upgrade_problem(&err) else {
        panic!("{err:?}")
    };
    assert_eq!(expected_version, "0.3.5");
    assert!(cause.contains("fjo 0.3.3"), "{cause}");
    assert_eq!(inst.bytes(), OLD);
    assert_eq!(inst.files(), ["fjo"]);
}

#[test]
fn check_reads_the_list_and_downloads_nothing() {
    let t = serving(&["v0.3.5", "v0.3.4"], &[]);
    let inst = Install::new();
    let job = Job { check: true, ..inst.job() };

    let outcome = go(&job, &t).unwrap();
    assert_eq!(
        outcome,
        Outcome { target: v("0.3.5"), decision: Decision::Install, updated: false }
    );
    assert_eq!(paths(&t), ["/releases"], "--check must not fetch an asset");
    assert_eq!(inst.bytes(), OLD);
    assert_eq!(inst.files(), ["fjo"]);

    let err = verdict(&job, &outcome).unwrap_err();
    assert_eq!(err.exit_code(), 3);
    assert!(
        matches!(err.kind(), ErrorKind::UpdateAvailable { current, latest } if current == "0.3.4" && latest == "0.3.5")
    );
}

#[test]
fn being_current_is_success_and_fetches_no_asset() {
    let t = serving(&["v0.3.4", "v0.3.3"], &[]);
    let inst = Install::new();
    for check in [false, true] {
        let job = Job { check, ..inst.job() };
        let outcome = go(&job, &t).unwrap();
        assert_eq!(
            outcome,
            Outcome { target: v("0.3.4"), decision: Decision::Current, updated: false }
        );
        verdict(&job, &outcome).unwrap();
    }
    assert_eq!(paths(&t), ["/releases", "/releases"]);
    assert_eq!(inst.bytes(), OLD);
}

/// Bug this prevents: a build from `main` being "upgraded" to an older release because that is
/// what the list ends at.
#[test]
fn a_build_newer_than_every_release_is_left_alone_even_with_force() {
    let t = serving(&["v0.3.3"], &[]);
    let inst = Install::new();
    for force in [false, true] {
        let job = Job { force, ..inst.job() };
        let outcome = go(&job, &t).unwrap();
        assert_eq!(outcome.decision, Decision::Ahead);
        assert!(!outcome.updated);
        verdict(&Job { check: true, ..job }, &outcome).unwrap();
    }
    assert_eq!(inst.bytes(), OLD);
}

/// A rollback: the version is named, so the release list is not consulted at all — which is
/// also what makes "pass a version" a real way round a rate-limited API.
#[test]
#[cfg(unix)]
fn a_named_older_version_is_installed_without_asking_the_api() {
    let old = binary("0.3.3");
    let t = serving(&[], &[("0.3.3", old.clone(), sha256(&old))]);
    let inst = Install::new();
    let job = Job { wanted: Some(v("v0.3.3")), ..inst.job() };

    let outcome = go(&job, &t).unwrap();
    assert!(outcome.updated);
    assert_eq!(inst.bytes(), old);
    assert!(!paths(&t).contains(&"/releases".to_owned()), "{:?}", paths(&t));
    assert_eq!(inst.files(), ["fjo"]);
}

#[test]
#[cfg(unix)]
fn the_same_version_is_reinstalled_only_with_force() {
    let same = binary("0.3.4");
    let t = serving(&["v0.3.4"], &[("0.3.4", same.clone(), sha256(&same))]);
    let inst = Install::new();

    let job = Job { wanted: Some(v("0.3.4")), ..inst.job() };
    let outcome = go(&job, &t).unwrap();
    assert_eq!(outcome.decision, Decision::Current);
    assert_eq!(inst.bytes(), OLD, "without --force nothing is fetched or written");
    assert!(paths(&t).is_empty());

    for wanted in [Some(v("0.3.4")), None] {
        std::fs::write(&inst.exe, OLD).unwrap();
        let outcome = go(&Job { wanted, force: true, ..inst.job() }, &t).unwrap();
        assert!(outcome.updated);
        assert_eq!(inst.bytes(), same);
    }
    assert_eq!(inst.files(), ["fjo"]);
}

/// Bug this prevents: a failed listing read as "nothing newer". Each of these must be an
/// error, and none may touch the binary.
#[test]
fn a_failed_listing_is_an_error_and_never_up_to_date() {
    let inst = Install::new();
    for canned in [
        Canned::json(403, r#"{"message":"API rate limit exceeded"}"#)
            .with_header("x-ratelimit-remaining", "0"),
        Canned::text(500, "oops"),
        Canned::json(200, "{}"),
        Canned::json(200, "[]"),
    ] {
        let t = FakeTransport::new().on(Method::GET, "/releases", canned);
        for check in [false, true] {
            let err = go(&Job { check, ..inst.job() }, &t).unwrap_err();
            assert!(
                matches!(
                    upgrade_problem(&err),
                    UpgradeProblem::ReleaseList { .. } | UpgradeProblem::NoRelease { .. }
                ),
                "{err:?}"
            );
            assert_ne!(err.exit_code(), 0);
            assert_ne!(err.exit_code(), 3, "a failed check must not read as an available update");
        }
    }
    assert_eq!(inst.bytes(), OLD);
    assert_eq!(inst.files(), ["fjo"]);
}

/// Every release up to v0.3.4: archives, no bare binary. The error has to carry the directory,
/// so the installer command it prints replaces this copy and not one in `~/.local/bin`.
#[test]
fn a_release_without_a_bare_binary_points_at_the_installer_for_this_directory() {
    let t = FakeTransport::new()
        .on(
            Method::GET,
            &format!("/download/v0.3.2/fjo-v0.3.2-{TRIPLE}.tar.gz.sha256"),
            Canned::text(200, format!("{}  x\n", "a".repeat(64))),
        )
        .fallback(Canned::text(404, "Not Found"));
    let inst = Install::new();
    let err = go(&Job { wanted: Some(v("0.3.2")), ..inst.job() }, &t).unwrap_err();
    let UpgradeProblem::PredatesSelfUpdate { tag, install_dir, .. } = upgrade_problem(&err) else {
        panic!("{err:?}")
    };
    assert_eq!(tag, "v0.3.2");
    assert_eq!(install_dir.as_path(), inst.exe.parent().unwrap());
    let text = forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
    assert!(text.contains("FJO_VERSION=v0.3.2"), "{text}");
    assert_eq!(inst.files(), ["fjo"]);
}

#[test]
fn the_summary_says_what_happened_and_where() {
    let inst = Install::new();
    let job = inst.job();
    let path = inst.exe.display().to_string();
    let done =
        |target: &str| Outcome { target: v(target), decision: Decision::Install, updated: true };

    assert_eq!(
        summary(&job, &done("0.3.5"), None),
        format!("upgraded fjo 0.3.4 -> 0.3.5 at {path}")
    );
    assert_eq!(
        summary(&job, &done("0.3.3"), None),
        format!("downgraded fjo 0.3.4 -> 0.3.3 at {path}")
    );
    assert_eq!(summary(&job, &done("0.3.4"), None), format!("reinstalled fjo 0.3.4 at {path}"));

    let linked = summary(&job, &done("0.3.5"), Some(Path::new("/home/u/bin/fjo")));
    assert!(linked.starts_with(&format!("upgraded fjo 0.3.4 -> 0.3.5 at {path}\n")), "{linked}");
    assert!(linked.contains("/home/u/bin/fjo is a symlink to that file"), "{linked}");

    let found = |target: &str, decision| Outcome { target: v(target), decision, updated: false };
    assert_eq!(
        summary(&Job { check: true, ..job.clone() }, &found("0.3.5", Decision::Install), None),
        "fjo 0.3.5 is available; this is 0.3.4"
    );
    assert_eq!(
        summary(&job, &found("0.3.4", Decision::Current), None),
        "fjo 0.3.4 is the newest release"
    );
    let named = Job { wanted: Some(v("0.3.4")), ..job.clone() };
    assert!(summary(&named, &found("0.3.4", Decision::Current), None).contains("pass --force"));
    assert!(summary(&job, &found("0.3.3", Decision::Ahead), None).contains("fjo upgrade v0.3.3"));
}

#[test]
fn the_json_document_has_exactly_the_documented_fields() {
    let inst = Install::new();
    let job = inst.job();
    let outcome = Outcome { target: v("0.3.5"), decision: Decision::Install, updated: true };
    let doc = document(&job, &outcome, None);
    let keys: Vec<&str> = doc.as_object().unwrap().keys().map(String::as_str).collect();
    let declared: Vec<&str> = FIELDS.iter().map(|f| f.name).collect();
    assert_eq!(keys, declared, "FIELDS and the document must name the same fields, in order");
    for field in &declared {
        assert!(LONG_HELP.contains(field), "--help does not list the {field} field");
    }
    assert_eq!(doc["current_version"], "0.3.4");
    assert_eq!(doc["target_version"], "0.3.5");
    assert_eq!(doc["tag"], "v0.3.5");
    assert_eq!(doc["update_available"], true);
    assert_eq!(doc["updated"], true);
    assert_eq!(doc["symlink"], Value::Null);
    assert_eq!(doc["platform"], TRIPLE);
}

#[test]
fn the_running_build_has_a_version_and_a_bad_argument_is_a_usage_error() {
    assert_eq!(running_version().unwrap().to_string(), env!("CARGO_PKG_VERSION"));
    assert_eq!(parse_wanted(" v0.3.4 ").unwrap(), v("0.3.4"));
    for bad in ["latest", "../x", "0.3"] {
        assert_eq!(parse_wanted(bad).unwrap_err().exit_code(), 2, "{bad}");
    }
}

/// What the help owes the reader, in the words the reader will search for.
#[test]
fn the_help_is_honest_about_trust_and_documents_the_exit_codes() {
    assert!(LONG_HELP.contains("not a compromised release"), "{LONG_HELP}");
    assert!(LONG_HELP.contains("the same as install.sh"), "{LONG_HELP}");
    assert!(
        LONG_HELP.contains("exits 0") && LONG_HELP.contains("3 when a newer one"),
        "{LONG_HELP}"
    );
    assert!(LONG_HELP.contains("only when you run this command"), "{LONG_HELP}");
    assert!(!LONG_HELP.contains("sudo"));
}
