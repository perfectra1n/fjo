//! `--select`: pick one row of a list, see it, and choose what to do with it next.
//!
//! The list runs as usual, inside its runtime, and instead of printing a table it asks which row
//! (a filterable picker: typing narrows it). What happens next is a `fjo` command line built from
//! typed parts: the view first, then a menu of follow-ups ("Clone", "Open in the browser",
//! "Done"). Each runs in-process through [`crate::cli::dispatch_porcelain`] **after the list's
//! runtime has ended**, so a follow-up builds its own runtime as if it had been typed, and the
//! list's `--host`/`--login` travel with it so it reaches the same instance as the same account.
//!
//! What `--select` cannot be combined with is refused by `cmd::policy`, before the leaf runs.
//!
//! A list adopts it with three pieces: flatten [`SelectArg`], `impl Selectable` for its row, and
//! hand the window's rows to [`pick`], running the [`Picked`] it returns once `in_runtime` is
//! done.

use std::ffi::OsString;

use forgejo_core::Result;
use forgejo_core::error::usage;

use super::interact::{self, Needed};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

/// `--select`, flattened into a list command that can offer its rows.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
pub struct SelectArg {
    /// Pick one from the list, see it, and choose what to do with it (terminal only)
    #[arg(long)]
    pub select: bool,
}

/// A `fjo` command line to run next, without the program name, and what the menu calls it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Next {
    pub label: &'static str,
    pub argv: Vec<OsString>,
}

impl Next {
    /// `label`, running `words` (each one argument, never split or quoted).
    pub fn new<I, S>(label: &'static str, words: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        Self { label, argv: words.into_iter().map(Into::into).collect() }
    }
}

/// A row a list can offer under `--select`.
pub trait Selectable {
    /// The picker line, e.g. `acme/core  The core library`.
    fn label(&self) -> String;
    /// How to show it: `repo view acme/core`.
    fn view(&self) -> Next;
    /// What can be done next, in order; "Done" is added by [`Picked::run`].
    fn actions(&self) -> Vec<Next>;
}

/// What the user picked, carried out of the runtime: the view to run, then the follow-ups to
/// offer.
#[derive(Debug)]
pub struct Picked {
    view: Next,
    actions: Vec<Next>,
    carry: Vec<OsString>,
}

/// The menu entry that ends the loop.
const DONE: &str = "Done";

impl Picked {
    /// Run the view, ask what next, run that. Called **after** `in_runtime` returned, so each
    /// command line builds its own runtime.
    pub fn run(self) -> Result<()> {
        self.dispatch(&self.view)?;
        let mut options: Vec<String> = self.actions.iter().map(|n| n.label.to_owned()).collect();
        options.push(DONE.to_owned());
        let chosen = interact::select(Needed::Flag("--select"), "What next?", &options)?;
        match self.actions.get(chosen) {
            Some(next) => self.dispatch(next),
            None => Ok(()),
        }
    }

    /// The command line `fjo <carry> <next>`, as `argv` with the program name first.
    fn argv(&self, next: &Next) -> Vec<OsString> {
        let mut argv: Vec<OsString> = vec!["fjo".into()];
        argv.extend(next.argv.iter().cloned());
        argv.extend(self.carry.iter().cloned());
        argv
    }

    fn dispatch(&self, next: &Next) -> Result<()> {
        crate::cli::dispatch_porcelain(&self.argv(next)).map_err(|fail| match fail {
            crate::exit::Fail::Run(e) => e,
            // The line was built from typed parts, so clap refusing it is a bug in the list's
            // `Selectable`, reported rather than unwrapped.
            crate::exit::Fail::Clap(e) => usage(format!(
                "fjo built a follow-up command it cannot parse ({}): {e}",
                next.argv.iter().map(|w| w.to_string_lossy()).collect::<Vec<_>>().join(" ")
            )),
        })
    }
}

/// What the picker says when the window came back full: the slice it shows, and how to see
/// another. `None` when the list ended inside the window.
fn slice_note(window: super::Window, shown: usize) -> Option<String> {
    if shown < window.cap() {
        return None;
    }
    Some(match window.page().filter(|_| window.skips()) {
        Some(page) => {
            format!("showing {shown} (page {}); narrow with filters, -L or --page", page.get())
        }
        None => format!("showing the first {shown}; narrow with filters, -L or --page"),
    })
}

/// Refuse `--select` where nobody can pick, naming the real reason, before the list is fetched.
pub fn ensure_can_pick(rt: &Runtime) -> Result<()> {
    if super::can_prompt(rt) {
        return Ok(());
    }
    Err(usage(format!(
        "--select needs someone to pick a row, and {}; drop --select to print the list",
        interact::why_not_asked_rt(rt)
    )))
}

/// Ask for one of `items` and build the [`Picked`]. `None` when there was nothing to pick.
/// `window` is what the rows were drained through: when it came back full, the picker says
/// which slice it shows and how to see the rest.
pub fn pick<T: Selectable>(
    rt: &Runtime,
    items: &[T],
    noun: &str,
    window: super::Window,
    carry: Vec<OsString>,
) -> Result<Option<Picked>> {
    if items.is_empty() {
        return Ok(None);
    }
    if let Some(note) = slice_note(window, items.len()) {
        super::note(rt.term(), &note);
    }
    let labels: Vec<String> = items.iter().map(Selectable::label).collect();
    let chosen = interact::select(Needed::Flag("--select"), &format!("Which {noun}?"), &labels)?;
    Ok(items.get(chosen).map(|item| Picked { view: item.view(), actions: item.actions(), carry }))
}

/// The globals every follow-up gets, so it reaches the same instance as the same account, the
/// same way, from the same directory: the instance as saved (which selects it exactly, as every
/// command fjo prints names it) and every identity or transport global
/// ([`GlobalOpts::carried`]).
pub fn carry_globals(rt: &Runtime, globals: &GlobalOpts) -> Vec<OsString> {
    carry(&rt.host().to_string(), globals)
}

fn carry(host: &str, globals: &GlobalOpts) -> Vec<OsString> {
    let mut carry: Vec<OsString> = vec!["--host".into(), host.into()];
    carry.extend(globals.carried());
    carry
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::cmd::support::testing as t;

    fn refused(argv: &[&str]) -> String {
        let fake = Arc::new(t::transport());
        let (r, out) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
        let err = r.expect_err("refused");
        assert_eq!(err.exit_code(), 2, "{argv:?}: {err}");
        assert_eq!(out, "", "{argv:?}");
        assert!(fake.calls().is_empty(), "{argv:?}: {:?}", t::requests(&fake));
        err.to_string()
    }

    #[test]
    fn select_refuses_machine_output_and_web() {
        for (flags, named) in [
            (&["--json", "name"][..], "--json"),
            // A bare `--json` lists fields and stops; with `--select` it is refused first.
            (&["--json"], "--json"),
            (&["--csv", "name"], "--csv"),
            (&["--jq", ".[]"], "--jq"),
            (&["--template", "{{.}}"], "--template"),
            (&["--web"], "--web"),
            (&["--paginate"], "--paginate"),
            (&["--output", "repos.txt"], "--output"),
        ] {
            let mut argv = vec!["repo", "list", "--select"];
            argv.extend_from_slice(flags);
            let said = refused(&argv);
            assert!(said.contains(named) && said.contains("--select"), "{argv:?}: {said}");
        }
    }

    #[test]
    fn select_is_refused_under_dry_run_and_no_input() {
        let said = refused(&["repo", "list", "--select", "--dry-run"]);
        assert!(said.contains("--select"), "{said}");
        let said = refused(&["repo", "list", "--select", "--no-input"]);
        assert!(said.contains("--select"), "{said}");
    }

    /// In a pipe nobody can pick, and the refusal says so before the list is fetched.
    #[test]
    fn select_without_a_terminal_names_the_flag() {
        let said = refused(&["repo", "list", "--select"]);
        assert!(said.contains("--select") && said.contains("not a terminal"), "{said}");
    }

    #[test]
    fn the_slice_note_is_worded_from_the_window() {
        use crate::cmd::support::Window;
        let window = |page: &str| {
            Window::new(&GlobalOpts {
                limit: Some(2),
                page: page.parse().ok(),
                ..GlobalOpts::default()
            })
        };
        let first = window("");
        assert_eq!(slice_note(first, 1), None, "the list ended inside the window");
        assert_eq!(
            slice_note(first, 2).as_deref(),
            Some("showing the first 2; narrow with filters, -L or --page")
        );
        let third = window("3");
        assert_eq!(
            slice_note(third, 2).as_deref(),
            Some("showing 2 (page 3); narrow with filters, -L or --page")
        );
    }

    #[test]
    fn carry_globals_forwards_host_and_login() {
        let host = "git.local:3000/sub";
        assert_eq!(carry(host, &GlobalOpts::default()), ["--host", "git.local:3000/sub"]);
        let globals = GlobalOpts {
            login: Some("ann".into()),
            sudo: Some("bob".into()),
            otp: Some("123456".into()),
            max_retries: Some(1),
            no_retry: true,
            insecure_skip_tls_verify: true,
            cwd: "/tmp".parse().ok(),
            ..GlobalOpts::default()
        };
        assert_eq!(
            carry(host, &globals),
            [
                "--host",
                "git.local:3000/sub",
                "--login=ann",
                "--sudo=bob",
                "--max-retries=1",
                "--cwd=/tmp",
                "--no-retry",
                "--insecure-skip-tls-verify"
            ]
        );
    }

    /// A follow-up is `fjo`, the command the row offers, then the carried globals.
    #[test]
    fn a_follow_up_is_the_offered_command_with_the_carried_globals() {
        let picked = Picked {
            view: Next::new("View", ["repo", "view", "o/r"]),
            actions: Vec::new(),
            carry: vec!["--host".into(), "https://forge.test".into()],
        };
        assert_eq!(
            picked.argv(&picked.view),
            ["fjo", "repo", "view", "o/r", "--host", "https://forge.test"]
        );
    }
}
