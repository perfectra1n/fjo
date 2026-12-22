//! When self-update is the wrong tool, and saying so before anything is fetched.
//!
//! Three installs are not `fjo upgrade`'s to change. Each is refused with what to do instead,
//! and none of the three messages mentions `sudo`: the installer never uses it, and a binary
//! that needs root to replace was put there by something that should be the one to replace it.
//!
//! Only `fjo upgrade` itself is refused. `fjo upgrade --check` changes nothing, so it answers
//! everywhere — including inside the container image, where "is this image stale?" is a
//! perfectly good question.

use std::path::{Path, PathBuf};

use forgejo_core::error::UpgradeProblem;
use forgejo_core::{Error, ErrorKind, Result};

use super::place;

/// The environment variable the official container image sets, and the whole of how fjo knows
/// it is inside one.
///
/// An explicit marker, set by `ENV FJO_CONTAINER=1` in the `Dockerfile`, rather than a guess
/// from the surroundings. The usual guesses are each wrong somewhere: `/.dockerenv` exists
/// under Docker and not under Podman or containerd; `/proc/1/cgroup` stopped naming the runtime
/// with cgroup v2; and the path `/usr/local/bin/fjo` is also where a person puts a binary on an
/// ordinary machine. The image is ours, so it can simply say what it is.
///
/// Read as a switch ([`crate::env::switch`]): any value but `0` counts, even an empty one.
/// Somebody building their own image on top can set `FJO_CONTAINER=0` to take responsibility
/// for updates themselves.
pub const CONTAINER_MARKER: &str = "FJO_CONTAINER";

/// The facts about this machine that the refusals and the completion refresh depend on, read
/// from the environment once so that everything using them can be tested without touching it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Host {
    /// [`CONTAINER_MARKER`] is set.
    pub container: bool,
    /// `$CARGO_HOME`, when set.
    pub cargo_home: Option<PathBuf>,
    pub home: Option<PathBuf>,
    /// `$XDG_DATA_HOME`, when set and not empty.
    pub xdg_data_home: Option<PathBuf>,
    /// `$XDG_CONFIG_HOME`, when set and not empty.
    pub xdg_config_home: Option<PathBuf>,
}

impl Host {
    pub fn from_env() -> Self {
        use forgejo_core::config::Env as _;
        let path = |k: &str| crate::env::PROCESS.get_os(k).map(PathBuf::from);
        Self {
            container: crate::env::switch(CONTAINER_MARKER),
            cargo_home: path("CARGO_HOME"),
            home: std::env::home_dir().filter(|h| !h.as_os_str().is_empty()),
            xdg_data_home: path("XDG_DATA_HOME"),
            xdg_config_home: path("XDG_CONFIG_HOME"),
        }
    }

    /// The directories `cargo install` puts binaries in: `$CARGO_HOME/bin`, and `~/.cargo/bin`,
    /// which is where it goes when `CARGO_HOME` is unset. Both are checked even when the
    /// variable is set — it may be set in this shell and not in the one that ran `cargo`.
    fn cargo_bin_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = Vec::new();
        if let Some(c) = &self.cargo_home {
            dirs.push(c.join("bin"));
        }
        if let Some(h) = &self.home {
            dirs.push(h.join(".cargo").join("bin"));
        }
        dirs
    }
}

fn refusal(p: UpgradeProblem) -> Error {
    Error::new(ErrorKind::Upgrade(p))
}

/// Refuse to replace `exe` (its real path) where something else owns it.
///
/// In this order, most specific first: inside the image the directory is also unwritable for a
/// non-root user, and "pull a newer image" is the answer either way.
pub fn refuse(exe: &Path, host: &Host) -> Result<()> {
    if host.container {
        return Err(refusal(UpgradeProblem::ContainerImage { path: exe.to_path_buf() }));
    }
    let dir = exe.parent().unwrap_or(Path::new("."));
    if host.cargo_bin_dirs().iter().any(|d| same_dir(d, dir)) {
        return Err(refusal(UpgradeProblem::CargoManaged { path: exe.to_path_buf() }));
    }
    place::probe_writable(dir).map_err(|e| {
        refusal(UpgradeProblem::NotWritable { dir: dir.to_path_buf(), cause: e.to_string() })
    })
}

/// Whether two paths name one directory, through any symlinks. `dir` is already resolved.
fn same_dir(candidate: &Path, dir: &Path) -> bool {
    candidate == dir || place::real_path(candidate).is_ok_and(|c| c == dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(r: Result<()>) -> UpgradeProblem {
        match r.expect_err("should have been refused").kind() {
            ErrorKind::Upgrade(p) => p.clone(),
            other => panic!("{other:?}"),
        }
    }

    fn binary_in(dir: &Path) -> PathBuf {
        std::fs::create_dir_all(dir).unwrap();
        let exe = dir.join("fjo");
        std::fs::write(&exe, b"bin").unwrap();
        std::fs::canonicalize(exe).unwrap()
    }

    #[test]
    fn an_ordinary_writable_install_is_not_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = binary_in(&tmp.path().join(".local/bin"));
        let host = Host { home: Some(tmp.path().to_path_buf()), ..Host::default() };
        refuse(&exe, &host).unwrap();
        assert_eq!(
            std::fs::read_dir(exe.parent().unwrap()).unwrap().count(),
            1,
            "the probe is gone"
        );
    }

    /// Bug this prevents: an upgrade "succeeding" inside a container and vanishing with it.
    #[test]
    fn the_container_image_is_refused_even_where_the_directory_is_writable() {
        let tmp = tempfile::tempdir().unwrap();
        let exe = binary_in(tmp.path());
        let host = Host { container: true, ..Host::default() };
        assert_eq!(problem(refuse(&exe, &host)), UpgradeProblem::ContainerImage { path: exe });
    }

    /// Bug this prevents: replacing a binary cargo installed, leaving `cargo install --list`
    /// naming a version that is no longer there.
    #[test]
    fn a_cargo_bin_directory_is_refused_by_cargo_home_and_by_the_default() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();

        let exe = binary_in(&root.join("home/.cargo/bin"));
        let host = Host { home: Some(root.join("home")), ..Host::default() };
        assert_eq!(problem(refuse(&exe, &host)), UpgradeProblem::CargoManaged { path: exe });

        let exe = binary_in(&root.join("elsewhere/cargo/bin"));
        let host = Host {
            cargo_home: Some(root.join("elsewhere/cargo")),
            home: Some(root.join("home")),
            ..Host::default()
        };
        assert_eq!(problem(refuse(&exe, &host)), UpgradeProblem::CargoManaged { path: exe });
    }

    /// `CARGO_HOME` reached through a symlink is still `CARGO_HOME`.
    #[test]
    #[cfg(unix)]
    fn a_cargo_home_behind_a_symlink_is_still_recognised() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let exe = binary_in(&root.join("real-cargo/bin"));
        std::os::unix::fs::symlink(root.join("real-cargo"), root.join("cargo-link")).unwrap();
        let host = Host { cargo_home: Some(root.join("cargo-link")), ..Host::default() };
        assert_eq!(problem(refuse(&exe, &host)), UpgradeProblem::CargoManaged { path: exe });
    }

    /// Bug this prevents: discovering the directory is read-only *after* the download, or
    /// answering with advice to use `sudo`.
    #[test]
    #[cfg(unix)]
    fn a_directory_this_user_cannot_write_is_refused_before_anything_is_fetched() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ro");
        let exe = binary_in(&dir);
        let dir = exe.parent().unwrap().to_path_buf();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        // root ignores mode bits, so there is nothing to refuse and nothing to test.
        let writable_anyway = std::fs::write(dir.join("probe"), b"").is_ok();
        let result = refuse(&exe, &Host::default());
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        if writable_anyway {
            return;
        }
        let UpgradeProblem::NotWritable { dir: reported, cause } = problem(result) else {
            panic!("expected NotWritable")
        };
        assert_eq!(reported, dir);
        assert!(!cause.is_empty());
        let rendered = forgejo_core::error::render::render(
            &refusal(UpgradeProblem::NotWritable { dir: reported, cause }),
            forgejo_core::error::render::Color::Never,
        );
        assert!(!rendered.contains("sudo"), "{rendered}");
    }
}
