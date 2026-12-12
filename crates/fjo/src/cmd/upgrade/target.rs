//! Which published build this binary is.
//!
//! `fjo upgrade` replaces a binary with the **same** build of a newer version: a glibc build
//! with a glibc build, a musl build with a musl build. That is a fact about how this executable
//! was compiled, not about the machine it is running on — a static musl binary runs happily on a
//! glibc host, and probing the host the way `install.sh` does would quietly swap it for the
//! other flavour. So the triple is derived from the compiler's own `cfg`, at compile time.
//!
//! There is deliberately no `build.rs` capturing `$TARGET`. The workspace has no build scripts,
//! and the seven published targets are told apart by three `cfg` values that are already
//! constants in every build.

use forgejo_core::error::UpgradeProblem;
use forgejo_core::{Error, ErrorKind, Result};

/// Every target `release.yaml` builds, in its matrix order.
///
/// A copy, and one that has to be kept in step by hand: the workflow cannot be read at compile
/// time. The cost of drift is bounded — a target added there and not here is refused with "no
/// published build for this platform", and the test below fails on a CI platform that is not
/// in this list.
pub const PUBLISHED: [&str; 7] = [
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-pc-windows-msvc",
];

/// The C library flavour this binary was built against, as rustc's `target_env` spells it.
fn target_env() -> &'static str {
    if cfg!(target_env = "musl") {
        "musl"
    } else if cfg!(target_env = "gnu") {
        "gnu"
    } else if cfg!(target_env = "msvc") {
        "msvc"
    } else {
        ""
    }
}

/// The published triple for an `(os, arch, env)`, or `None` when no release is built for it.
///
/// `os` and `arch` are `std::env::consts::{OS, ARCH}`, which are themselves `cfg!(target_os)` and
/// `cfg!(target_arch)` as strings. Taking them as arguments is what lets the whole table be
/// tested from one host.
fn triple_for(os: &str, arch: &str, env: &str) -> Option<&'static str> {
    let wanted = match (os, env) {
        ("linux", "gnu") => format!("{arch}-unknown-linux-gnu"),
        ("linux", "musl") => format!("{arch}-unknown-linux-musl"),
        ("macos", _) => format!("{arch}-apple-darwin"),
        ("windows", "msvc") => format!("{arch}-pc-windows-msvc"),
        _ => return None,
    };
    PUBLISHED.iter().copied().find(|t| *t == wanted)
}

/// The triple of the running binary.
pub fn triple() -> Result<&'static str> {
    let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
    triple_for(os, arch, target_env()).ok_or_else(|| {
        Error::new(ErrorKind::Upgrade(UpgradeProblem::UnsupportedPlatform {
            os: os.to_owned(),
            arch: arch.to_owned(),
        }))
    })
}

/// The bare-binary asset for one release and target: `fjo-v0.3.5-x86_64-unknown-linux-gnu`.
///
/// Windows carries `.exe`, as `release.yaml` publishes it.
pub fn binary_asset(tag: &str, triple: &str) -> String {
    let exe = if triple.contains("windows") { ".exe" } else { "" };
    format!("fjo-{tag}-{triple}{exe}")
}

/// The archive every release has always published for a target, used only to tell "this release
/// predates self-update" from "this release does not exist".
pub fn archive_asset(tag: &str, triple: &str) -> String {
    let ext = if triple.contains("windows") { "zip" } else { "tar.gz" };
    format!("fjo-{tag}-{triple}.{ext}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Bug this prevents: a glibc build fetching the musl asset, or the reverse. The flavour is
    /// part of the identity of the binary being replaced.
    #[test]
    fn every_published_target_maps_back_to_itself() {
        let table = [
            ("linux", "x86_64", "gnu", "x86_64-unknown-linux-gnu"),
            ("linux", "aarch64", "gnu", "aarch64-unknown-linux-gnu"),
            ("linux", "x86_64", "musl", "x86_64-unknown-linux-musl"),
            ("linux", "aarch64", "musl", "aarch64-unknown-linux-musl"),
            ("macos", "aarch64", "", "aarch64-apple-darwin"),
            ("macos", "x86_64", "", "x86_64-apple-darwin"),
            ("windows", "x86_64", "msvc", "x86_64-pc-windows-msvc"),
        ];
        assert_eq!(table.len(), PUBLISHED.len());
        for (os, arch, env, want) in table {
            assert_eq!(triple_for(os, arch, env), Some(want), "{os}/{arch}/{env}");
            assert!(PUBLISHED.contains(&want));
        }
    }

    /// Bug this prevents: inventing an asset name for a platform no release is built for, and
    /// reporting the resulting 404 as "that version does not exist".
    #[test]
    fn a_platform_with_no_release_is_refused_rather_than_guessed() {
        for (os, arch, env) in [
            ("freebsd", "x86_64", ""),
            ("linux", "riscv64", "gnu"),
            ("linux", "x86_64", ""),
            ("windows", "aarch64", "msvc"),
            ("windows", "x86_64", "gnu"),
        ] {
            assert_eq!(triple_for(os, arch, env), None, "{os}/{arch}/{env}");
        }
    }

    /// The platforms CI builds and tests on are all published ones, so on any of them the
    /// running test binary has to name one of the seven.
    #[test]
    #[cfg(any(
        all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")),
        all(target_os = "macos", any(target_arch = "x86_64", target_arch = "aarch64")),
        all(target_os = "windows", target_arch = "x86_64", target_env = "msvc"),
    ))]
    fn the_running_build_is_one_of_the_seven_published_targets() {
        let triple = triple().expect("CI platforms are published platforms");
        assert!(PUBLISHED.contains(&triple), "{triple}");
        assert!(triple.starts_with(std::env::consts::ARCH), "{triple}");
    }

    #[test]
    fn asset_names_match_what_the_release_workflow_publishes() {
        assert_eq!(
            binary_asset("v0.3.5", "x86_64-unknown-linux-musl"),
            "fjo-v0.3.5-x86_64-unknown-linux-musl"
        );
        assert_eq!(
            binary_asset("v0.3.5", "x86_64-pc-windows-msvc"),
            "fjo-v0.3.5-x86_64-pc-windows-msvc.exe"
        );
        assert_eq!(
            archive_asset("v0.3.5", "aarch64-apple-darwin"),
            "fjo-v0.3.5-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(
            archive_asset("v0.3.5", "x86_64-pc-windows-msvc"),
            "fjo-v0.3.5-x86_64-pc-windows-msvc.zip"
        );
    }
}
