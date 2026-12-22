//! Running the downloaded binary before trusting it with the user's `PATH`.
//!
//! A checksum proves the bytes are the ones that were published. It does not prove they are a
//! working `fjo` for *this* machine — and the one thing worse than a failed upgrade is a
//! successful one that installs something that cannot start, because the tool that would fix it
//! is the tool that is now broken. So the staged file is asked for its version, and is installed
//! only if it exits 0 and names the release that was requested.
//!
//! This is never skipped. The asset is always the same target triple as the binary doing the
//! asking, staged in the directory that binary is itself running from, so there is no platform
//! where it legitimately cannot run; a failure to start is a finding, not an inconvenience.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `--version` answers in about a millisecond. This is only the bound on a binary that hangs.
const LIMIT: Duration = Duration::from_secs(20);

/// The version a `fjo --version` line names: `fjo 0.3.5 (Forgejo API 17.0.3)` gives `0.3.5`.
pub fn reported_version(stdout: &str) -> Option<&str> {
    let mut words = stdout.lines().next()?.split_whitespace();
    (words.next()? == "fjo").then(|| words.next()).flatten()
}

/// Run `<binary> --version` and require it to report `expected`. The error is the sentence the
/// user is shown under `cause:`.
pub fn runs_as(binary: &Path, expected: &str) -> Result<(), String> {
    let stdout = version_output(binary)?;
    match reported_version(&stdout) {
        Some(v) if v == expected => Ok(()),
        _ => Err(format!("`--version` printed {:?}", stdout.lines().next().unwrap_or(""))),
    }
}

fn version_output(binary: &Path) -> Result<String, String> {
    let mut child = spawn(
        Command::new(binary)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null()),
    )
    .map_err(|e| format!("it could not be started: {e}"))?;
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() > LIMIT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("`--version` did not finish within {}s", LIMIT.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => return Err(format!("waiting for it failed: {e}")),
        }
    };
    // Read after exit: one line of output cannot fill a pipe, so there is nothing to deadlock on.
    let mut stdout = String::new();
    if let Some(mut pipe) = child.stdout.take() {
        let _ = pipe.read_to_string(&mut stdout);
    }
    if !status.success() {
        return Err(format!("`--version` exited with {status}"));
    }
    Ok(stdout)
}

/// Start a binary this process has just written, retrying "text file busy".
///
/// The file was open for writing a moment ago. This process has closed it, but any child
/// forked in that window by another thread still holds the descriptor until its own `exec`, and
/// until then the kernel refuses to run the file. It clears in milliseconds.
pub(super) fn spawn(cmd: &mut Command) -> std::io::Result<std::process::Child> {
    let mut tries = 0;
    loop {
        match cmd.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 40 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(25));
            }
            other => return other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_version_is_the_second_word_of_the_first_line() {
        assert_eq!(reported_version("fjo 0.3.5 (Forgejo API 17.0.3)\n"), Some("0.3.5"));
        assert_eq!(reported_version("fjo 0.3.5"), Some("0.3.5"));
        assert_eq!(reported_version("gea 0.2.4 (Gitea API 1.24)\n"), None, "a different program");
        assert_eq!(reported_version(""), None);
        assert_eq!(reported_version("fjo\n"), None);
    }

    #[cfg(unix)]
    fn script(dir: &Path, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join("candidate");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Bug this prevents: installing a binary that passed its checksum and is still wrong — a
    /// mislabelled release asset, or one that cannot start here.
    #[test]
    #[cfg(unix)]
    fn a_binary_is_accepted_only_if_it_runs_and_names_the_expected_version() {
        let dir = tempfile::tempdir().unwrap();
        let good = script(dir.path(), "echo 'fjo 0.3.5 (Forgejo API 17.0.3)'");
        runs_as(&good, "0.3.5").unwrap();

        let e = runs_as(&good, "0.3.6").unwrap_err();
        assert!(e.contains("fjo 0.3.5 (Forgejo API 17.0.3)"), "what it said is quoted: {e}");

        let failing = script(dir.path(), "echo 'fjo 0.3.5'; exit 3");
        let e = runs_as(&failing, "0.3.5").unwrap_err();
        assert!(e.contains("exited with"), "{e}");

        std::fs::write(dir.path().join("garbage"), b"\x00\x01not a program").unwrap();
        let e = runs_as(&dir.path().join("garbage"), "0.3.5").unwrap_err();
        assert!(e.contains("could not be started"), "{e}");
    }
}
