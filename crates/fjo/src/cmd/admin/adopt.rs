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
use forgejo_core::config::Instance;
use forgejo_core::error::Result;
use forgejo_core::http::redact;
use forgejo_core::types::{RepoRef, RepoSlug};

use crate::args::{Refusal, YesArg};
use crate::cmd::support::{self, Emit, FieldTable};
use crate::global::GlobalOpts;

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
    pub path: RepoRef,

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
    host: &Instance,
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
            let RepoSlug { owner, name } = &host.slug_of(&a.path.to_string(), &a.path)?;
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
            let RepoSlug { owner, name } = &host.slug_of(&a.path.to_string(), &a.path)?;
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
fn owner_name(path: &str) -> std::result::Result<RepoRef, Refusal> {
    path.trim().trim_matches('/').parse().map_err(|_| {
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
    use forgejo_core::http::FakeTransport;
    use std::sync::Arc;

    #[test]
    fn an_owner_name_pair_is_validated_before_anything_is_sent() {
        let host = Instance::alone(testing::BASE).unwrap();
        let on_it = |given: &str| {
            let repo = owner_name(given)?;
            host.slug_of(given, &repo)
        };
        for given in ["ada/widget", " /ada/widget/ ", "https://me:s3cret@forge.test/ada/widget"] {
            assert_eq!(on_it(given).unwrap(), RepoSlug::new("ada", "widget"), "{given}");
        }
        for bad in ["widget", "ada/", "/widget", "a/b/c", "", "https://me:s3cret@forge.test/ada"] {
            let e = on_it(bad).unwrap_err();
            assert_eq!(e.exit_code(), 2, "{bad:?} should be a usage error");
            assert!(!e.to_string().contains("s3cret"), "{e}");
        }
    }

    #[tokio::test]
    async fn list_prints_one_path_per_line() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/unadopted",
            testing::one_page(r#"["ada/restored","acme/leftover"]"#),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                &buf,
            );
            run(
                &Instance::alone(testing::BASE).unwrap(),
                &api,
                &globals,
                &mut emit,
                &Cmd::List(ListArgs { pattern: None }),
            )
            .await
            .unwrap();
        }
        assert_eq!(buf.text(), "ada/restored\nacme/leftover\n");
    }

    /// Bug this prevents: `adopt` and `delete` sharing a path or a method. They differ only by
    /// verb on the same URL, so a copy-paste slip turns "register this repository" into "erase it".
    #[tokio::test]
    async fn adopt_and_delete_differ_only_by_method_and_both_are_asserted() {
        let fake = testing::on(
            FakeTransport::new(),
            "POST",
            "/api/v1/admin/unadopted/ada/restored",
            testing::empty(),
        );
        let fake = Arc::new(testing::on(
            fake,
            "DELETE",
            "/api/v1/admin/unadopted/ada/restored",
            testing::empty(),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );

        let one = |yes| OneArgs { path: "ada/restored".parse().unwrap(), yes: YesArg { yes } };
        run(
            &Instance::alone(testing::BASE).unwrap(),
            &api,
            &globals,
            &mut emit,
            &Cmd::Adopt(one(true)),
        )
        .await
        .unwrap();
        run(
            &Instance::alone(testing::BASE).unwrap(),
            &api,
            &globals,
            &mut emit,
            &Cmd::Delete(one(true)),
        )
        .await
        .unwrap();

        let seen: Vec<String> =
            fake.calls().into_iter().map(|c| format!("{} {}", c.method.as_str(), c.path)).collect();
        assert_eq!(
            seen,
            vec![
                "POST /api/v1/admin/unadopted/ada/restored".to_owned(),
                "DELETE /api/v1/admin/unadopted/ada/restored".to_owned(),
            ]
        );
    }

    /// The most destructive command in this wave must not run unconfirmed off a terminal, and the
    /// refusal has to say what would have been erased.
    #[tokio::test]
    async fn delete_refuses_without_yes_when_there_is_no_terminal() {
        let api = testing::api(Arc::new(FakeTransport::new()));
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        let mut emit = testing::emit_into(
            &globals,
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            &buf,
        );
        let cmd =
            Cmd::Delete(OneArgs { path: "ada/restored".parse().unwrap(), yes: YesArg::default() });
        let e = run(&Instance::alone(testing::BASE).unwrap(), &api, &globals, &mut emit, &cmd)
            .await
            .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("ada/restored"), "{e}");
        assert!(e.to_string().contains("--yes"), "{e}");
    }
}
