//! Keeping installed shell completions in step with the binary.
//!
//! `install.sh` installs a completion script for the user's shell, generated from the version
//! it installed. After an upgrade that script describes the old command tree, so it is
//! regenerated from the **new** binary — the only thing that knows what the new tree is.
//!
//! Only files that already exist are touched. Somebody who declined completions
//! (`FJO_NO_COMPLETIONS=1`), or who loads them some other way, must not find a file they never
//! asked for; and the locations below are exactly the ones `install.sh` and `install.ps1`
//! write, so an existing file there is one of ours.
//!
//! Every failure here is a warning. The upgrade has already happened and worked; a stale
//! completion script is a nuisance, not a reason to report failure.

use crate::cmd::completion::{Kind, origin, read_script, regenerate_args};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use super::guard::Host;

/// A completion file an installer put in place, and the shell to regenerate it for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The argument to `fjo completion`.
    pub shell: &'static str,
    pub path: PathBuf,
}

/// Where the installers write completions, whether or not anything is there.
///
/// Kept in step with `install.sh` (bash, zsh, fish) and `install.ps1` (PowerShell, beside the
/// executable) by hand. Both treat an empty `XDG_*` variable as unset, and [`Host`] has already
/// done the same.
fn locations(host: &Host, exe_dir: &Path) -> Vec<Installed> {
    let mut out = Vec::new();
    let data =
        host.xdg_data_home.clone().or_else(|| host.home.as_ref().map(|h| h.join(".local/share")));
    let config =
        host.xdg_config_home.clone().or_else(|| host.home.as_ref().map(|h| h.join(".config")));
    if let Some(data) = data {
        out.push(Installed { shell: "bash", path: data.join("bash-completion/completions/fjo") });
        out.push(Installed { shell: "zsh", path: data.join("zsh/site-functions/_fjo") });
    }
    if let Some(config) = config {
        out.push(Installed { shell: "fish", path: config.join("fish/completions/fjo.fish") });
    }
    out.push(Installed { shell: "powershell", path: exe_dir.join("fjo.completion.ps1") });
    out
}

/// The completion files that are actually installed.
pub fn installed(host: &Host, exe_dir: &Path) -> Vec<Installed> {
    locations(host, exe_dir).into_iter().filter(|c| c.path.is_file()).collect()
}

/// Regenerate each file from `binary`. One result per file, in order.
pub fn refresh(binary: &Path, files: &[Installed]) -> Vec<(Installed, Result<(), String>)> {
    files.iter().map(|f| (f.clone(), regenerate(binary, f))).collect()
}

/// The words after `fjo` that print a script of the kind `file` is, for when it was not refreshed.
pub fn again(file: &Installed) -> Vec<&'static str> {
    let script = read_script(&file.path);
    let kind = script.map_or(Kind::Dynamic, |s| origin(&s).kind);
    regenerate_args(file.shell, kind)
}

fn regenerate(binary: &Path, file: &Installed) -> Result<(), String> {
    // A script stays the kind it is, which its marker says. One fjo cannot read says nothing,
    // and is left as it is; so is one with somebody's own lines in it, which would be lost.
    let Some(script) = read_script(&file.path) else {
        return Err("it cannot be read, so it is as it was".to_owned());
    };
    let origin = origin(&script);
    if origin.edited {
        return Err("it was changed since fjo wrote it, so it is as it was".to_owned());
    }
    let kind = origin.kind;
    let mut cmd = Command::new(binary);
    cmd.args(regenerate_args(file.shell, kind))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let output = super::verify::spawn(&mut cmd)
        .and_then(std::process::Child::wait_with_output)
        .map_err(|e| format!("could not run the new binary: {e}"))?;
    // Checked before the file is opened: a failed generation must not truncate a script that
    // was working.
    if !output.status.success() || output.stdout.is_empty() {
        return Err(format!(
            "the new binary printed no {} script for {} ({})",
            if kind == Kind::Static { "static" } else { "dynamic" },
            file.shell,
            output.status
        ));
    }
    // Written through, not renamed over: a completion file that is a symlink into somebody's
    // dotfiles should stay one.
    std::fs::write(&file.path, &output.stdout).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(root: &Path) -> Host {
        Host { home: Some(root.to_path_buf()), ..Host::default() }
    }

    #[test]
    fn the_locations_are_the_ones_the_installers_write() {
        let h = Host { home: Some(PathBuf::from("/home/u")), ..Host::default() };
        let paths: Vec<(&str, PathBuf)> = locations(&h, Path::new("/home/u/.local/bin"))
            .into_iter()
            .map(|c| (c.shell, c.path))
            .collect();
        assert_eq!(
            paths,
            [
                ("bash", PathBuf::from("/home/u/.local/share/bash-completion/completions/fjo")),
                ("zsh", PathBuf::from("/home/u/.local/share/zsh/site-functions/_fjo")),
                ("fish", PathBuf::from("/home/u/.config/fish/completions/fjo.fish")),
                ("powershell", PathBuf::from("/home/u/.local/bin/fjo.completion.ps1")),
            ]
        );

        // XDG overrides, as in `${XDG_DATA_HOME:-$HOME/.local/share}`.
        let h = Host {
            home: Some(PathBuf::from("/home/u")),
            xdg_data_home: Some(PathBuf::from("/data")),
            xdg_config_home: Some(PathBuf::from("/cfg")),
            ..Host::default()
        };
        let paths: Vec<PathBuf> =
            locations(&h, Path::new("/b")).into_iter().map(|c| c.path).collect();
        assert_eq!(paths[0], PathBuf::from("/data/bash-completion/completions/fjo"));
        assert_eq!(paths[2], PathBuf::from("/cfg/fish/completions/fjo.fish"));
    }

    #[cfg(unix)]
    fn fake_binary(dir: &Path, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("new-fjo");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Bug this prevents: an upgrade scattering completion files for shells the user does not
    /// use. Only the fish file exists here, so only the fish file may exist afterwards.
    #[test]
    #[cfg(unix)]
    fn only_completion_files_that_already_exist_are_refreshed() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/fjo.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "# old fish completions").unwrap();
        // The bash directory exists, as it would on most machines, but holds no fjo file.
        std::fs::create_dir_all(root.join(".local/share/bash-completion/completions")).unwrap();

        let bin = fake_binary(root, r##"[ "$1" = completion ] && echo "# new $2 completions""##);
        let found = installed(&host(root), root);
        assert_eq!(found, [Installed { shell: "fish", path: fish.clone() }]);

        let results = refresh(&bin, &found);
        assert!(results.iter().all(|(_, r)| r.is_ok()), "{results:?}");
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# new fish completions\n");
        assert!(!root.join(".local/share/bash-completion/completions/fjo").exists());
        assert!(!root.join(".local/share/zsh").exists());
        assert!(!root.join("fjo.completion.ps1").exists());
    }

    /// Bug this prevents: "text file busy" reported for a new binary that something still held
    /// open for writing at the instant its completions were asked for.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_binary_still_open_for_writing_is_waited_for() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("fjo.fish");
        std::fs::write(&path, "# old").unwrap();
        let bin = fake_binary(tmp.path(), "echo '# new'");
        let writer = std::fs::OpenOptions::new().append(true).open(&bin).unwrap();
        let closing = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(writer);
        });
        let results = refresh(&bin, &[Installed { shell: "fish", path: path.clone() }]);
        closing.join().unwrap();
        assert!(results[0].1.is_ok(), "{results:?}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# new\n");
    }

    /// Bug this prevents: a `--static` script someone chose replaced by the dynamic one on
    /// upgrade. The new binary is asked for the kind the installed script's marker names.
    #[test]
    #[cfg(unix)]
    fn a_static_script_is_regenerated_static() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/fjo.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        let older = |kind| {
            let script = "complete -c fjo\n";
            let marker = crate::cmd::completion::marker(kind, script);
            format!("{script}{}\n", marker.replace(env!("CARGO_PKG_VERSION"), "0.0.1"))
        };
        std::fs::write(&fish, older(Kind::Static)).unwrap();
        let bin = fake_binary(root, r##"echo "# args: $*""##);
        let results = refresh(&bin, &installed(&host(root), root));
        assert!(results.iter().all(|(_, r)| r.is_ok()), "{results:?}");
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# args: completion fish --static\n");
        // One with no marker was written by a fjo that wrote only static scripts: static too.
        std::fs::write(&fish, "old\n").unwrap();
        refresh(&bin, &installed(&host(root), root));
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# args: completion fish --static\n");
        // A dynamic one stays dynamic.
        std::fs::write(&fish, older(Kind::Dynamic)).unwrap();
        refresh(&bin, &installed(&host(root), root));
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# args: completion fish\n");
        // One with a line of somebody's own is left as it is, and said.
        let mine = format!("{}alias f=fjo\n", older(Kind::Dynamic));
        std::fs::write(&fish, &mine).unwrap();
        let results = refresh(&bin, &installed(&host(root), root));
        assert!(results[0].1.as_ref().is_err_and(|e| e.contains("was changed")), "{results:?}");
        assert_eq!(std::fs::read_to_string(&fish).unwrap(), mine);
        assert_eq!(again(&results[0].0), ["completion", "fish"]);
    }

    /// A script that cannot be read (not UTF-8 or UTF-16) is left as it is, and said: its kind
    /// cannot be told, so writing either would be a guess.
    #[test]
    #[cfg(unix)]
    fn an_unreadable_script_is_left_and_said() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/fjo.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, [0xC3, 0x28, 0xFF]).unwrap();
        let bin = fake_binary(root, r##"echo "# args: $*""##);
        let results = refresh(&bin, &installed(&host(root), root));
        assert!(results[0].1.as_ref().is_err_and(|e| e.contains("cannot be read")), "{results:?}");
        assert_eq!(std::fs::read(&fish).unwrap(), [0xC3, 0x28, 0xFF]);
    }

    /// Bug this prevents: a new binary whose `completion` fails emptying a script that worked.
    #[test]
    #[cfg(unix)]
    fn a_failed_generation_reports_itself_and_leaves_the_old_script() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let fish = root.join(".config/fish/completions/fjo.fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "# old").unwrap();

        for body in ["exit 1", "true"] {
            let bin = fake_binary(root, body);
            let results = refresh(&bin, &installed(&host(root), root));
            assert_eq!(results.len(), 1);
            assert!(results[0].1.is_err(), "{body}: {results:?}");
            assert_eq!(std::fs::read_to_string(&fish).unwrap(), "# old", "{body}");
        }
    }
}
