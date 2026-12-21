//! `fjo man` — manual pages, generated from the same command tree `--help` renders.
//!
//! Packagers want `fjo.1` and a page per command in `share/man/man1`; a user wants `man fjo-pr-create`
//! to work. Both come from [`clap_mangen`] over [`crate::cli::command`], so a page can never
//! describe a flag the binary does not have.

use std::io::Write;
use std::path::PathBuf;

use clap::Args as ClapArgs;
use forgejo_core::Result;

use super::support;
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Write every page, one file per command, into DIR instead of printing one
    #[arg(long, value_name = "DIR", value_hint = clap::ValueHint::DirPath, conflicts_with = "command")]
    pub dir: Option<PathBuf>,

    /// The command whose page to print, e.g. `pr create`; the top-level page when omitted
    #[arg(value_name = "COMMAND", num_args = 0.., trailing_var_arg = true)]
    pub command: Vec<String>,
}

const LONG_HELP: &str = "\
Print a man page as roff, or write all of them to a directory.

  fjo man | man -l -
  fjo man pr create | man -l -
  fjo man --dir ~/.local/share/man/man1

Pages are named after the command: fjo.1, fjo-pr.1, fjo-pr-create.1.
Layer-2 operations (fjo raw) are not included; `fjo raw <group> --help` covers them.";

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    if globals.wants_machine_output() {
        return Err(support::usage(
            "a man page is roff, not a JSON document; drop --json, --jq, --template and --csv",
        ));
    }
    let mut root = crate::cli::command();
    root.build();
    if let Some(dir) = &args.dir {
        if crate::session::dry_run().is_some() {
            return Err(support::usage(
                "--dry-run cannot preview `fjo man --dir`: it writes files. Run it without \
                 --dry-run, or print one page with `fjo man COMMAND`.",
            ));
        }
        std::fs::create_dir_all(dir)?;
        clap_mangen::generate_to(root, dir)?;
        support::note(
            &crate::output::Term::detect(),
            &format!("wrote man pages to {}", dir.display()),
        );
        return Ok(());
    }
    let page = find(&root, &args.command)?;
    let mut out = support::writer(globals)?;
    clap_mangen::Man::new(page).render(&mut out)?;
    out.flush()?;
    Ok(())
}

/// The built subcommand at `path`, whose display name (`fjo-pr-create`) titles its page.
fn find(root: &clap::Command, path: &[String]) -> Result<clap::Command> {
    let mut cmd = root;
    for word in path {
        cmd = cmd.find_subcommand(word).ok_or_else(|| {
            support::usage(format!("no command `fjo {}`; `fjo help` lists them", path.join(" ")))
        })?;
    }
    Ok(cmd.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(path: &[&str]) -> String {
        let mut root = crate::cli::command();
        root.build();
        let words: Vec<String> = path.iter().map(|s| (*s).to_owned()).collect();
        let mut buf = Vec::new();
        clap_mangen::Man::new(find(&root, &words).unwrap()).render(&mut buf).unwrap();
        String::from_utf8(buf).unwrap()
    }

    #[test]
    fn a_page_is_roff_titled_after_its_command_and_lists_its_flags() {
        let text = page(&["pr", "create"]);
        assert!(text.starts_with(".ie \\n(.g"), "roff preamble: {}", &text[..40]);
        assert!(text.contains(".TH fjo-pr-create 1"), "{text}");
        assert!(text.contains("\\-\\-title"), "{text}");
        assert!(page(&[]).contains(".TH fjo 1"));
    }

    #[test]
    fn every_page_is_written_to_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let mut root = crate::cli::command();
        root.build();
        clap_mangen::generate_to(root, dir.path()).unwrap();
        for name in ["fjo.1", "fjo-pr.1", "fjo-pr-create.1", "fjo-issue-list.1"] {
            assert!(dir.path().join(name).exists(), "{name} was not written");
        }
    }

    #[test]
    fn an_unknown_command_is_a_usage_error() {
        let root = crate::cli::command();
        assert_eq!(find(&root, &["nosuch".to_owned()]).unwrap_err().exit_code(), 2);
    }
}
