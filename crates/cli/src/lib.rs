//! Library half of the `fjo` binary.
//!
//! `src/main.rs` is the binary; everything it needs lives here so that the pieces are
//! integration-testable from `tests/`. A `#[cfg(test)]` module inside a `bin` target cannot be
//! reached by an integration test, and `tests/output_*.rs` needs a library to `use`.
//!
//! `main.rs` should reach this code as `fjo::output::…` rather than declaring `mod output;`
//! of its own, which would compile the module a second time into the binary.
//! `main.rs` is the one place that may contain `unsafe`, for the single
//! `signal(SIGPIPE, SIG_DFL)` call that has to happen before anything writes to stdout. It is a
//! separate crate root, so the `forbid` below does not reach it and does not have to be relaxed
//! for everything else.
// This crate is `publish = false`, so its rustdoc exists for contributors, who read it with
// `--document-private-items`. Module docs here deliberately link to the private helpers they
// describe — that is the useful thing to link to when explaining how a module works — and those
// links resolve under that flag. Suppressing the lint keeps the links navigable rather than
// demoting them to inert code spans. The published crates (forgejo-core, -model, -client) do
// NOT carry this allow: docs.rs renders no private items, so there a link to one is genuinely
// broken for the only audience that sees it.
#![allow(rustdoc::private_intra_doc_links)]
#![forbid(unsafe_code)]
// `forge_core::Error` is 16 bytes but `ErrorKind` behind it is not, and clippy measures the
// enum rather than the handle on some paths. The right fix is upstream in `error/mod.rs`; the
// same allow already sits at the top of `forgejo-core`'s `config` and `context` modules.
#![allow(clippy::result_large_err)]

// One source, two packages: this code is compiled once as the Forgejo package and once as
// the Gitea package, and exactly one of the two features says which (each package's
// Cargo.toml turns its own on by default).
#[cfg(all(feature = "forgejo", feature = "gitea"))]
compile_error!("the `forgejo` and `gitea` features are mutually exclusive: enable exactly one");
#[cfg(not(any(feature = "forgejo", feature = "gitea")))]
compile_error!("enable exactly one of the `forgejo` and `gitea` features");

pub mod api;
pub mod cmd;
pub mod exit;
pub mod global;
pub mod oauth_refresh;
pub mod output;
pub mod raw;
pub mod runtime;
pub mod web;

use forge_core::identity::FORGE;

/// The one-line description, shared by both parse phases so `fjo --help` and
/// `fjo raw … --help` cannot describe two different tools.
pub const ABOUT: &str = concat!("A command-line interface for ", forge_core::forge!());

#[rustfmt::skip]
pub const LONG_ABOUT: &str = concat!(
    "A command-line interface for ", forge_core::forge!(), ".\n",
    "\n",
    "Choose a command:\n",
    "\n",
    "  ", forge_core::tool!(), " api <endpoint>        any REST endpoint, by path\n",
    "  ", forge_core::tool!(), " raw <group> <op>      commands generated from the API specification\n",
    "  ", forge_core::tool!(), " <noun> <verb>         common tasks such as pr list and repo clone\n",
    "\n",
    "`", forge_core::tool!(), " raw search <words>` finds an operation when you do not know its name.",
);

/// The forge release the vendored API description came from, e.g. `16.0.4` for Forgejo or
/// `1.27.3` for Gitea.
///
/// A re-export of the constant `cargo xtask codegen` emits into the generated client, so the
/// version in `fjo --version` and in the `User-Agent` is the same value that stamped the generated
/// tree. It used to be parsed out of an `include_str!` of the spec's `lock.toml`, which only worked
/// because this crate is `publish = false` — `cargo package` drops files outside the package
/// root, so the same trick in a published crate would break the publish.
pub fn spec_version() -> &'static str {
    forge_client::SPEC_VERSION
}

/// `fjo 0.2.6 (Forgejo API 16.0.5)` or `gea 0.1.2 (Gitea API 1.27.3)` — the version string both
/// parse phases hand to clap.
pub fn version_string() -> String {
    format!("{} ({FORGE} API {})", env!("CARGO_PKG_VERSION"), spec_version())
}

#[cfg(test)]
mod tests {
    /// Bug this prevents: `--version` reporting an API version that is not the one the client
    /// was generated against. The value now comes from the generator rather than from a parse
    /// of the spec's `lock.toml`, so the failure mode is a stale regenerate, not a stale parser.
    #[test]
    fn the_spec_version_comes_from_the_generated_client() {
        let v = super::spec_version();
        assert!(v.chars().next().is_some_and(|c| c.is_ascii_digit()), "{v}");
        assert!(
            std::fs::read_to_string(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../spec/",
                forge_core::forge_lower!(),
                "/lock.toml"
            ))
            .is_ok_and(|lock| lock.contains(&format!("version = \"{v}\""))),
            "the generated SPEC_VERSION ({v}) disagrees with spec/lock.toml; re-run \
             `cargo xtask codegen`"
        );
    }

    /// Which release-please manifest owns this package's version. gea is released from the same
    /// repository as fjo, with its own release-please configuration beside fjo's.
    #[cfg(feature = "forgejo")]
    const MANIFEST: &str = ".release-please-manifest.json";
    #[cfg(feature = "gitea")]
    const MANIFEST: &str = ".release-please-manifest-gea.json";

    /// Bug this prevents: `fjo --version` printing 0.1.0 on the v0.2.6 release. release-please
    /// owns the version in its manifest ([`MANIFEST`]), and the crate version only follows it
    /// because the matching release-please configuration lists this Cargo.toml (and its
    /// Cargo.lock entry) under `extra-files`. Drop that and every release PR goes red here.
    #[test]
    fn the_crate_version_is_the_release_version() {
        let path = format!("{}/../../../{MANIFEST}", env!("CARGO_MANIFEST_DIR"));
        let manifest =
            std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {MANIFEST}: {e}"));
        let manifest: serde_json::Value =
            serde_json::from_str(&manifest).expect("parse the manifest");
        assert_eq!(
            Some(env!("CARGO_PKG_VERSION")),
            manifest["."].as_str(),
            "crates/cli/{}/Cargo.toml disagrees with {MANIFEST}",
            forge_core::identity::FORGE_LOWER
        );
    }

    /// Bug this prevents: a test file nobody compiles. The sources live one directory above
    /// the package, so Cargo discovers no target on its own (`autotests = false`) and a new
    /// file in `crates/cli/tests/` runs only once this package's manifest names it. Both
    /// packages run this test, so the file has to be declared in both.
    #[test]
    fn every_test_file_is_a_declared_target() {
        let dir = env!("CARGO_MANIFEST_DIR");
        let manifest =
            std::fs::read_to_string(format!("{dir}/Cargo.toml")).expect("read Cargo.toml");
        let mut files: Vec<String> = std::fs::read_dir(format!("{dir}/../tests"))
            .expect("read crates/cli/tests")
            .map(|entry| entry.expect("directory entry").file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".rs"))
            .collect();
        files.sort();
        assert!(!files.is_empty(), "crates/cli/tests has no test files; has it moved?");
        for file in files {
            assert!(
                manifest.contains(&format!("path = \"../tests/{file}\"")),
                "crates/cli/tests/{file} has no [[test]] entry in crates/cli/{}/Cargo.toml, so it \
                 is never compiled. Add one to both crates/cli/forgejo/Cargo.toml and \
                 crates/cli/gitea/Cargo.toml.",
                forge_core::identity::FORGE_LOWER
            );
        }
    }
}
