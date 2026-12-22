//! `fjo admin adopt` — git directories on disk that the instance has no record of.
//!
//! **There is no equivalent to this anywhere else** — not in `gh`, not in `tea`. It exists because
//! Forgejo's repositories are ordinary bare git directories under its data root, so they can get
//! out of step with the database: a restore that copied files but not rows, a `git clone --bare`
//! somebody dropped in by hand, a repository deleted from the database while its files stayed.
//! Forgejo calls those *unadopted*, and gives an admin two ways out:
//!
//! * **adopt** — register the directory as a real repository owned by an existing account.
//! * **delete** — erase the directory.
//!
//! `delete` removes files from the server's disk and nothing in Forgejo will undo it, so it
//! confirms on a terminal and demands `--yes` off one. It is the most destructive command in this
//! whole wave, and it is the reason the confirmation names the path rather than asking "are you
//! sure?".
//!
//! # Why the listing has no `--json <fields>`
//!
//! `GET /admin/unadopted` answers with a bare JSON array of `owner/name` strings — there is no
//! object and therefore nothing to select. `--json` says so and points at `--jq`, which works;
//! inventing an `{"owner": …, "name": …}` shape would break the promise that `--json` field names
//! are the API's own (`docs/output.md`).

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::Result;
use forgejo_core::http::redact;
use forgejo_core::types::RepoSlug;

use crate::args::{DefaultOwner, Refusal, RepoArg, YesArg};
use crate::cmd::support::{self, Emit, FieldTable};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Show git directories on the server's disk that Forgejo has no record of
    List(ListArgs),

    /// Register an unadopted directory as a repository owned by an existing account
    ///
    /// The owner in OWNER/NAME must already exist as an account or organization; adoption does
    /// not create one.
    Adopt(OneArgs),

    /// Delete an unadopted directory from the server's disk
    ///
    /// This erases files. Nothing in Forgejo undoes it.
    Delete(OneArgs),
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Only paths matching this substring
    #[arg(value_name = "PATTERN")]
    pub pattern: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct OneArgs {
    /// The directory, as `fjo admin adopt list` prints it: owner/name
    #[arg(value_name = "OWNER/NAME", value_parser = owner_name)]
    pub path: RepoArg,

    #[command(flatten)]
    pub yes: YesArg,
}

/// What `--json` selects from, per subcommand.
pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        // The listing is an untyped array of strings: `--jq` works on it, `--json` has nothing
        // to select and says so.
        Cmd::List(_) => FieldTable::Op("adminUnadoptedList"),
        // The two mutations answer 204.
        Cmd::Adopt(_) | Cmd::Delete(_) => FieldTable::REPORTS,
    }
}

pub fn writes(cmd: &Cmd) -> bool {
    !matches!(cmd, Cmd::List(_))
}

pub async fn run(
    rt: &Runtime,
    api: &Api,
    globals: &GlobalOpts,
    emit: &mut Emit,
    cmd: &Cmd,
) -> Result<()> {
    match cmd {
        Cmd::List(a) => {
            let mut q = forgejo_client::query::AdminUnadoptedListQuery::default();
            if let Some(p) = &a.pattern {
                q = q.with_pattern(p);
            }
            let ops = api.admin();
            let paths = support::fetch(
                globals,
                support::Window::new(globals),
                ops.unadopted_list(&q),
                |p| ops.unadopted_list_page(&q, p),
            )
            .await?;
            let shown = paths.counted("unadopted directories");
            let paths = paths.items;
            emit.list(&paths, shown, |table| {
                for p in &paths {
                    table.row([p.clone()]);
                }
            })
        }

        Cmd::Adopt(a) => {
            let slug = a.path.complete(rt.host_of(&a.path)?, api, DefaultOwner::Me).await?;
            let RepoSlug { owner, name } = &slug;
            support::confirm(
                a.yes,
                support::Action::Fragment(&format!(
                    "adopt the directory {}/{} as a repository owned by {}",
                    owner, name, owner
                )),
            )?;
            api.admin().adopt_repository(owner, name).await?;
            emit.done(&format!("adopted repository {owner}/{name}"));
            Ok(())
        }

        Cmd::Delete(a) => {
            let slug = a.path.complete(rt.host_of(&a.path)?, api, DefaultOwner::Me).await?;
            let RepoSlug { owner, name } = &slug;
            support::confirm(
                a.yes,
                support::Action::Fragment(&format!(
                    "permanently delete the git directory {owner}/{name} from this server's disk"
                )),
            )?;
            api.admin().delete_unadopted_repository(owner, name).await?;
            emit.done(&format!("deleted the unadopted directory {owner}/{name}"));
            Ok(())
        }
    }
}

/// `owner/name`, split once and validated.
///
/// The API takes the two halves as separate path segments, so a value with no `/` would be
/// silently mis-routed. Refusing it by name is the difference between "that is not a
/// repository path" and a 404 nobody can explain.
fn owner_name(path: &str) -> std::result::Result<RepoArg, Refusal> {
    crate::args::with_owner(path.trim().trim_matches('/')).map_err(|_| {
        Refusal::new(format!(
            "{:?} is not an owner/name pair; `fjo admin adopt list` prints them in exactly the \
             form this command wants",
            redact::typed(path)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::FakeTransport;
    use std::sync::Arc;

    /// What `admin adopt <argv>` asked for, how it ended and what it printed.
    fn adopt(argv: &[&str]) -> (Vec<String>, Result<()>, String) {
        let listed = testing::one_page(r#"["ada/restored","acme/leftover"]"#);
        let fake = testing::on(FakeTransport::new(), "GET", "/api/v1/admin/unadopted", listed);
        let fake = Arc::new(fake.fallback(testing::empty()));
        let argv = [&["admin", "adopt"], argv].concat();
        let (result, out) = testing::run_captured(&argv, fake.clone(), FakeGit::not_a_repo);
        (testing::requests(&fake), result, out)
    }

    #[test]
    fn an_owner_name_pair_is_validated_before_anything_is_sent() {
        for given in ["ada/widget", " /ada/widget/ ", "https://me:s3cret@forge.test/ada/widget"] {
            let (asked, result, _) = adopt(&["adopt", given, "--yes"]);
            result.unwrap();
            assert_eq!(asked, ["POST /api/v1/admin/unadopted/ada/widget"], "{given}");
        }
        for bad in ["widget", "ada/", "/widget", "a/b/c", "", "https://me:s3cret@forge.test/ada"] {
            let e = match owner_name(bad) {
                Err(e) => e.into(),
                Ok(_) => adopt(&["adopt", bad, "--yes"]).1.unwrap_err(),
            };
            assert_eq!(e.exit_code(), 2, "{bad:?} should be a usage error");
            assert!(!e.to_string().contains("s3cret"), "{e}");
        }
        let (asked, result, _) = adopt(&["delete", "https://other.test/ada/widget", "--yes"]);
        assert_eq!((result.unwrap_err().exit_code(), asked), (2, vec![]));
    }

    #[test]
    fn list_prints_one_path_per_line() {
        let (_, result, out) = adopt(&["list"]);
        result.unwrap();
        assert_eq!(out, "ada/restored\nacme/leftover\n");
    }

    /// Bug this prevents: `adopt` and `delete` sharing a path or a method. They differ only by
    /// verb on the same URL, so a copy-paste slip turns "register this repository" into "erase it".
    #[test]
    fn adopt_and_delete_differ_only_by_method_and_both_are_asserted() {
        for (verb, method) in [("adopt", "POST"), ("delete", "DELETE")] {
            let (asked, result, _) = adopt(&[verb, "ada/restored", "--yes"]);
            result.unwrap();
            assert_eq!(asked, [format!("{method} /api/v1/admin/unadopted/ada/restored")]);
        }
    }

    /// The most destructive command in this wave must not run unconfirmed off a terminal, and the
    /// refusal has to say what would have been erased.
    #[test]
    fn delete_refuses_without_yes_when_there_is_no_terminal() {
        let (asked, result, _) = adopt(&["delete", "ada/restored"]);
        let e = result.unwrap_err();
        assert_eq!((e.exit_code(), asked), (2, vec![]));
        assert!(e.to_string().contains("ada/restored"), "{e}");
        assert!(e.to_string().contains("--yes"), "{e}");
    }
}
