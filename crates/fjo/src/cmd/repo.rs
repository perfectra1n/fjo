//! `fjo repo` — repositories: create, clone, fork, view, list, edit, archive, sync.
//!
//! Every command here earns its place by one of the four tests in
//! `docs/porcelain-conventions.md`, and most of them by *orchestration*: `repo create --clone
//! --push` is an API call plus four `git` invocations, `repo fork --clone` is a fork plus a clone
//! plus a remote rename plus a `set-default`, and neither is something anybody should have to
//! type out of `fjo raw`.
//!
//! Two Forgejo-specific things live here and nowhere else:
//!
//! * **`create --mirror-from <url>`.** A *pull* mirror can only be established when the
//!   repository is created — `PATCH /repos/{owner}/{repo}` cannot turn an ordinary repository
//!   into one. So the flag belongs on `create`, and `fjo mirror` (a different group) covers push
//!   mirrors and syncing, which *are* editable afterwards.
//! * **`create --object-format sha256`,** likewise irreversible, and `--trust-model`.
//!
//! # Flag names that differ from `gh`, and why
//!
//! The global flags in [`crate::global`] are `clap` globals: they are propagated into every
//! subcommand, and clap answers a duplicate long or short name with a **panic**. So a layer-3
//! command may not declare `--template`, `--force`, `--color`, `--limit`, `--repo`, `--json`, …
//! nor the shorts `-R`, `-q`, `-t`. Where that collides with a `gh` name it is called out in the
//! flag's own help text, so the difference is discoverable at the point of use rather than only
//! in a changelog. `repo create --from-template` and `repo sync -f` are the two here.

pub mod activity;
mod applied;
pub mod archive;
pub mod clone;
pub mod convert;
pub mod create;
pub mod edit;
pub mod flag;
pub mod fork;
pub mod list;
pub mod migrate;
pub mod protocol;
pub mod set_default;
mod settings;
pub mod sync;
pub mod templates;
pub mod view;

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::config::Instance;
use forgejo_core::context::git::GitCtx;
use forgejo_core::context::{Remote, RemoteOn, Way};
use forgejo_core::types::RepoSlug;

use crate::args::{DefaultOwner, RepoArg};
use crate::cmd::avatar;
use crate::cmd::support::{Emit, FieldTable, Prepared, in_runtime};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "Create a new repository")]
    // Boxed: the largest `Args` in the tree, and every command line is one of these enums.
    Create(Box<create::Args>),
    #[command(about = "Clone a repository locally, wiring up `upstream` for a fork")]
    Clone(clone::Args),
    #[command(about = "Fork a repository, and optionally clone it")]
    Fork(fork::Args),
    #[command(about = "Import a repository from another forge or a git address")]
    Migrate(migrate::Args),
    #[command(about = "Show a repository, with its README on a terminal")]
    View(view::Args),
    #[command(about = "List repositories for a user or organization")]
    List(list::Args),
    #[command(about = "Delete a repository")]
    Delete(archive::DeleteArgs),
    #[command(about = "Rename a repository")]
    Rename(edit::RenameArgs),
    #[command(about = "Change a repository's settings")]
    Edit(edit::Args),
    #[command(about = "Archive a repository, making it read-only")]
    Archive(archive::Args),
    #[command(
        about = "Un-archive a repository",
        long_about = "\
Un-archive a repository, so that it can be written to again.

  fjo repo unarchive
  fjo repo unarchive them/proj --yes"
    )]
    Unarchive(archive::Args),
    #[command(about = "Convert a mirror into an ordinary repository")]
    Convert(convert::Args),
    #[command(about = "Bring a fork's branch up to date with its upstream")]
    Sync(sync::Args),
    #[command(
        about = "Record which remote `fjo` should treat as the repository",
        name = "set-default"
    )]
    SetDefault(set_default::Args),
    #[command(about = "Show what happened in a repository: pushes, issues, reviews, releases")]
    Activity(activity::Args),
    #[command(
        about = "List and change the flags a site administrator marks a repository with",
        long_about = "\
List and change the flags on a repository.

A flag is a name a site administrator marks a repository with; Forgejo and the
instance's own templates may read it. Every one of these commands needs a site
administrator's login, and an instance with [repository] ENABLE_FLAGS set.

  fjo repo flag list -R them/proj
  fjo repo flag add featured -R them/proj"
    )]
    Flag {
        #[command(subcommand)]
        command: flag::Cmd,
    },
    /// Set or remove a repository's avatar
    #[command(subcommand)]
    Avatar(avatar::Cmd),
    /// List and view the licence templates `repo create --license` takes
    License {
        #[command(subcommand)]
        command: templates::LicenseCmd,
    },
    /// List and view the .gitignore templates `repo create --gitignore` takes
    Gitignore {
        #[command(subcommand)]
        command: templates::GitignoreCmd,
    },
    /// List and view the label sets `repo create --label-set` takes
    #[command(name = "label-set")]
    LabelSet {
        #[command(subcommand)]
        command: templates::LabelSetCmd,
    },
}

impl Cmd {
    /// What the verb's `--json` selects from, answered before anything is built.
    fn fields(&self) -> FieldTable {
        match self {
            Self::Create(_)
            | Self::Fork(_)
            | Self::Migrate(_)
            | Self::View(_)
            | Self::List(_)
            | Self::Convert(_)
            | Self::Edit(_) => FieldTable::Model(forgejo_client::fields::FIELDS_REPOSITORY),
            Self::Clone(_)
            | Self::Delete(_)
            | Self::Archive(_)
            | Self::Unarchive(_)
            | Self::Sync(_)
            | Self::Avatar(_) => FieldTable::REPORTS,
            // The new address, and the name recorded.
            Self::Rename(_) | Self::SetDefault(_) => FieldTable::MESSAGE,
            Self::Activity(_) => FieldTable::Model(forgejo_client::fields::FIELDS_ACTIVITY),
            Self::Flag { .. } => FieldTable::Local(flag::FIELDS),
            Self::License { command } => command.fields(),
            Self::Gitignore { command } => command.fields(),
            Self::LabelSet { command } => command.fields(),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Before the runtime, so a bad `--json` or `--jq` is a usage error rather than a
    // configuration complaint, and bare `--json` needs neither token nor network.
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    // The checks below read only the command line, and run before the runtime exists.
    match &args.command {
        Cmd::Create(a) => {
            create::check(a)?;
            in_runtime(globals, emit, async |rt, out| create::run(rt, a, out).await)
        }
        Cmd::Clone(a) => in_runtime(globals, emit, async |rt, _| clone::run(rt, a).await),
        Cmd::Fork(a) => {
            in_runtime(globals, emit, async |rt, out| fork::run(rt, globals, a, out).await)
        }
        Cmd::Migrate(a) => {
            migrate::check(a)?;
            in_runtime(globals, emit, async |rt, out| migrate::run(rt, a, out).await)
        }
        Cmd::View(a) => {
            in_runtime(globals, emit, async |rt, out| view::run(rt, globals, a, out).await)
        }
        Cmd::List(a) => {
            let mut picked = None;
            in_runtime(globals, emit, async |rt, out| {
                picked = list::run(rt, globals, a, out).await?;
                Ok(())
            })?;
            // After the list's runtime has ended: each follow-up builds its own.
            picked.map_or(Ok(()), crate::cmd::support::select::Picked::run)
        }
        Cmd::Delete(a) => {
            in_runtime(globals, emit, async |rt, _| archive::run_delete(rt, globals, a).await)
        }
        Cmd::Rename(a) => {
            let target = edit::rename_target(globals, a)?;
            in_runtime(globals, emit, async |rt, out| {
                edit::run_rename(rt, globals, target, out).await
            })
        }
        Cmd::Edit(a) => {
            let body = edit::build(a)?;
            in_runtime(globals, emit, async |rt, out| edit::run(rt, globals, a, &body, out).await)
        }
        Cmd::Archive(a) => {
            in_runtime(globals, emit, async |rt, _| archive::run(rt, globals, a, true).await)
        }
        Cmd::Unarchive(a) => {
            in_runtime(globals, emit, async |rt, _| archive::run(rt, globals, a, false).await)
        }
        Cmd::Convert(a) => {
            in_runtime(globals, emit, async |rt, out| convert::run(rt, globals, a, out).await)
        }
        Cmd::Flag { command } => {
            in_runtime(globals, emit, async |rt, out| flag::run(rt, globals, command, out).await)
        }
        Cmd::Sync(a) => in_runtime(globals, emit, async |rt, _| sync::run(rt, globals, a).await),
        Cmd::SetDefault(a) => {
            in_runtime(globals, emit, async |rt, out| set_default::run(rt, globals, a, out).await)
        }
        Cmd::Activity(a) => {
            in_runtime(globals, emit, async |rt, out| activity::run(rt, globals, a, out).await)
        }
        Cmd::Avatar(cmd) => in_runtime(globals, emit, async |rt, out| {
            let image = cmd.image()?;
            let slug = rt.repo(globals)?.slug.clone();
            avatar::run(&crate::cmd::support::api(rt), out, &avatar::Of::Repo(&slug), cmd, image)
                .await
        }),
        Cmd::License { command } => in_runtime(globals, emit, async |rt, out| {
            templates::run_license(rt, globals, command, out).await
        }),
        Cmd::Gitignore { command } => in_runtime(globals, emit, async |rt, out| {
            templates::run_gitignore(rt, globals, command, out).await
        }),
        Cmd::LabelSet { command } => in_runtime(globals, emit, async |rt, out| {
            templates::run_label_set(rt, globals, command, out).await
        }),
    }
}

// --------------------------------------------------------------------------------- shared helpers

/// The repository a command is about: an argument if given, otherwise resolved context.
///
/// A bare `name` with no `/` is resolved against the authenticated user, which is what makes
/// `fjo repo view fjo` work — and is the one case that costs an extra request, so it is only
/// paid when the argument really has no owner.
pub async fn target(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    arg: Option<&RepoArg>,
) -> Result<RepoSlug> {
    match arg {
        Some(arg) => arg.complete(rt.host_of(arg)?, api, DefaultOwner::Me).await,
        None => Ok(rt.repo(globals)?.slug.clone()),
    }
}

/// The name of the git remote that fetches from `slug`, if this checkout has one.
///
/// Used by `repo set-default`, `repo sync` and `pr checkout`: they need to talk to the
/// *repository the command is about* through git, and guessing `origin` is wrong in exactly the
/// fork workflow those commands exist for.
pub fn remote_for(rt: &Runtime, slug: &RepoSlug) -> Result<Option<String>> {
    remote_in(rt.git(), rt.host(), slug)
}

/// [`remote_for`], for a push: `origin` may fetch from `slug` and push to a fork of it.
pub fn push_remote_for(rt: &Runtime, slug: &RepoSlug) -> Result<Option<String>> {
    push_remote_in(rt.git(), rt.host(), slug)
}

/// The name of every git remote that fetches from `slug`, as `git remote` lists them.
pub(crate) fn remotes_in(
    git: &dyn GitCtx,
    host: &Instance,
    slug: &RepoSlug,
) -> Result<Vec<String>> {
    remotes_of(git, host, slug, Way::Fetch)
}

fn remotes_of(git: &dyn GitCtx, host: &Instance, slug: &RepoSlug, way: Way) -> Result<Vec<String>> {
    let names_it = |remote: &Remote| {
        host.remote_on_for(remote, way).iter().any(|(_, on)| is_for_certain(on, slug))
    };
    Ok(git.remotes()?.into_iter().filter(names_it).map(|remote| remote.name).collect())
}

/// Whether that is `slug`, on this instance.
fn is_for_certain(on: &RemoteOn, slug: &RepoSlug) -> bool {
    matches!(on, RemoteOn::This(Some(there)) if there.same_repo(slug))
}

/// Say where else a push to `remote` goes, when `slug` is only one of the repositories git pushes
/// to through it (several `pushurl`).
pub(crate) fn say_where_else_it_pushes(
    git: &dyn GitCtx,
    host: &Instance,
    remote: &str,
    slug: &RepoSlug,
) -> Result<()> {
    let remotes = git.remotes()?;
    let Some(remote) = remotes.iter().find(|r| r.name == remote) else { return Ok(()) };
    let others: Vec<_> = host
        .remote_on_for(remote, Way::Push)
        .into_iter()
        .filter(|(_, on)| !is_for_certain(on, slug))
        .map(|(url, _)| forgejo_core::http::redact::url(url))
        .collect();
    if !others.is_empty() {
        crate::cmd::support::warn(&format!(
            "{} pushes to {} as well as to {slug}, and git pushes to them all",
            remote.name,
            others.join(" and ")
        ));
    }
    Ok(())
}

/// [`remote_for`] against an explicit git and host, so it can be tested without a runtime.
///
/// When several remotes name the repository, the current branch's upstream wins over the first
/// one `git remote -v` lists. That order is alphabetical, and an `aaa` remote fetched once and
/// forgotten would otherwise be chosen over the `origin` the user pulls through — and its stale
/// remote-tracking refs are what `pr create --fill` once measured "my commits" against.
pub(crate) fn remote_in(
    git: &dyn GitCtx,
    host: &Instance,
    slug: &RepoSlug,
) -> Result<Option<String>> {
    preferred(git, remotes_in(git, host, slug)?, Way::Fetch)
}

/// [`push_remote_for`] as [`remote_in`] is [`remote_for`].
pub(crate) fn push_remote_in(
    git: &dyn GitCtx,
    host: &Instance,
    slug: &RepoSlug,
) -> Result<Option<String>> {
    preferred(git, remotes_of(git, host, slug, Way::Push)?, Way::Push)
}

/// The one of `matching` that git would use for the current branch, or else the first.
fn preferred(git: &dyn GitCtx, matching: Vec<String>, way: Way) -> Result<Option<String>> {
    if matching.len() > 1
        && let Some(branch) = git.current_branch()?
    {
        let upstream = format!("branch.{branch}.remote");
        let for_a_push = [format!("branch.{branch}.pushRemote"), "remote.pushDefault".to_owned()];
        let keys = for_a_push.into_iter().filter(|_| way == Way::Push).chain([upstream]);
        for key in keys {
            if let Some(remote) = git.config_get(&key)?
                && matching.contains(&remote)
            {
                return Ok(Some(remote));
            }
        }
    }
    Ok(matching.into_iter().next())
}

/// Whether the checkout `git` is in is one of `repo`, so that its branches and commits are that
/// repository's: it was resolved from the remotes, or some remote is it ([`RemoteOn::is`]), as
/// `upstream` is in the checkout of a fork.
pub(crate) fn is_checkout_of(
    git: &dyn GitCtx,
    repo: &forgejo_core::context::RepoContext,
) -> Result<bool> {
    Ok(repo.source.is_checkout()
        || git.remotes()?.iter().any(|remote| repo.host.remote_on(remote).is(&repo.slug)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host() -> Instance {
        Instance::alone("git.example.com").unwrap()
    }

    /// Bug this prevents: `fjo repo set-default p/q` in a checkout of o/r making the branch and
    /// the commits here p/q's, for `browse`, `workflow run` and `ci`.
    #[test]
    fn a_checkout_is_of_what_its_remotes_name_not_of_what_was_saved_for_them() {
        use forgejo_core::context::{FakeGit, RepoContext, RepoSource};
        let pinned = |value: &str| RepoSource::GitConfig {
            remote: "origin".to_owned(),
            value: value.to_owned(),
        };
        let remote = || RepoSource::Remote { remote: "origin".to_owned(), score: 1 };
        for (url, source, expected) in [
            ("https://git.example.com/o/r.git", pinned("base"), true),
            ("https://git.example.com/o/r.git", remote(), true),
            ("https://git.example.com/O/R.git", RepoSource::Flag, true),
            ("https://git.example.com/me/r.git", RepoSource::Flag, false),
            ("https://git.example.com/me/r.git", pinned("o/r"), false),
            ("https://git.example.com/o/r.git", pinned("o/r"), true),
            // An SSH alias, which `set-default` cannot read, so it saves the name.
            ("git@work-forge:o/r.git", pinned("o/r"), true),
            ("git@work-forge:me/r.git", pinned("o/r"), false),
            ("https://github.com/o/r.git", pinned("o/r"), false),
            // Whatever named the repository, `-R` or `$FJO_REPO` as well.
            ("git@work-forge:o/r.git", RepoSource::Flag, true),
            ("git@work-forge:o/r.git", RepoSource::Env { var: "FJO_REPO" }, true),
            ("git@work-forge:me/r.git", RepoSource::Flag, false),
            ("git@github.com:o/r.git", RepoSource::Flag, true),
            ("https://github.com/o/r.git", RepoSource::Flag, false),
        ] {
            let git = FakeGit::repo().with_branch("feat").with_remote("origin", url);
            let repo = RepoContext {
                host: forgejo_core::config::Instance::alone("git.example.com").unwrap(),
                login: None,
                slug: RepoSlug::new("o", "r"),
                source: source.clone(),
            };
            assert_eq!(is_checkout_of(&git, &repo).unwrap(), expected, "{url} {source:?}");
        }
    }

    /// Bug this prevents: `fjo pr merge -R x/y` in a checkout of o/r on `feature` merging x/y's
    /// pull request for its own `feature`.
    #[test]
    fn a_branch_checked_out_elsewhere_selects_nothing_in_the_repository_named() {
        use crate::cmd::support::testing;
        use forgejo_core::http::FakeTransport;
        use forgejo_core::http::transport::Canned;
        use std::sync::Arc;
        for argv in [
            &["pr", "merge", "-R", "x/y"][..],
            &["pr", "view", "-R", "x/y"],
            &["pr", "create", "-R", "x/y", "--title", "t", "--body", "b"],
            &["pr", "create", "-R", "x/y", "--web"],
            &["ci", "status", "-R", "x/y"],
            &["ci", "rerun", "-R", "x/y"],
            &["api", "-X", "DELETE", "repos/{owner}/{repo}/branches/{branch}", "-R", "x/y"],
        ] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "[]")));
            let err = testing::run_argv(argv, fake.clone(), testing::checkout).unwrap_err();
            assert_eq!(err.exit_code(), 2, "{argv:?}: {err}");
            assert!(err.to_string().contains("not a checkout of x/y"), "{argv:?}: {err}");
            assert_eq!(fake.call_count(), 0, "{argv:?}: {:?}", fake.calls());
        }
        // `-R` naming the repository checked out here is no other.
        let fake = Arc::new(FakeTransport::new().fallback(Canned::json(200, "[]")));
        let _ = testing::run_argv(&["pr", "view", "-R", "O/R"], fake.clone(), testing::checkout);
        assert!(fake.call_count() > 0);
    }

    /// Bug this prevents (fjo#30, gea#2): two remotes on the same URL, and the alphabetically
    /// first one — fetched once, never again — chosen over the upstream the branch tracks.
    #[test]
    fn the_branchs_upstream_wins_when_several_remotes_name_the_repository() {
        let url = "https://git.example.com/me/proj.git";
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_remote("aaa", url)
            .with_remote("origin", url)
            .with_branch("topic")
            .with_config("branch.topic.remote", "origin");
        assert_eq!(remote_in(&git, &host(), &slug).unwrap().as_deref(), Some("origin"));
    }

    /// Bug this prevents: a remote that fetches from the repository and pushes to a fork chosen to
    /// push to the repository.
    #[test]
    fn what_a_remote_is_wanted_for_decides_which_one_it_is() {
        let (base, fork) =
            ("https://git.example.com/me/proj.git", "https://git.example.com/you/proj.git");
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let fakes = || forgejo_core::context::git::FakeGit::repo().with_branch("topic");
        let of = |git: &dyn GitCtx| {
            let fetch = remote_in(git, &host(), &slug).unwrap();
            (fetch, push_remote_in(git, &host(), &slug).unwrap())
        };
        let origin = || Some("origin".to_owned());

        let triangle = fakes().with_split_remote("origin", base, fork);
        assert_eq!(of(&triangle), (origin(), None));
        let triangle = triangle.with_split_remote("up", fork, base);
        assert_eq!(of(&triangle), (origin(), Some("up".to_owned())));

        let two = fakes().with_remote("aaa", base).with_remote("origin", base);
        let two = two.with_config("branch.topic.remote", "origin");
        assert_eq!(of(&two), (origin(), origin()));
        let two = two.with_config("remote.pushDefault", "aaa");
        assert_eq!(of(&two), (origin(), Some("aaa".to_owned())));

        // Whichever of the URLs it pushes to is the repository.
        for urls in [[base, fork], [fork, base]] {
            let both = fakes().with_push_urls("origin", fork, &urls);
            assert_eq!(of(&both), (None, origin()), "{urls:?}");
        }
    }

    /// Bug this prevents: a branch pushed to a mirror as well, without a word.
    #[test]
    fn a_remote_that_pushes_elsewhere_too_is_said_to() {
        const BASE: &str = "https://git.example.com/me/proj.git";
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let said = |urls: &[&str]| {
            let git = forgejo_core::context::git::FakeGit::repo();
            let git = git.with_push_urls("origin", BASE, urls);
            let (_, said) = crate::output::capture::said_by(|| {
                say_where_else_it_pushes(&git, &host(), "origin", &slug).unwrap();
            });
            said
        };
        assert_eq!(said(&[BASE]), "");
        let two = said(&[BASE, "https://me:secret@mirror.example.org/p.git"]);
        assert!(two.contains("mirror.example.org/p.git as well as to me/proj"), "{two}");
        assert!(!two.contains("secret"), "{two}");
    }

    /// An upstream that is some *other* repository — the fork a topic branch is pushed to —
    /// says nothing about which remote names this one, so the first match still stands.
    #[test]
    fn an_upstream_on_another_repository_does_not_override_the_match() {
        let slug: RepoSlug = "me/proj".parse().unwrap();
        let git = forgejo_core::context::git::FakeGit::repo()
            .with_remote("fork", "https://git.example.com/you/proj.git")
            .with_remote("upstream", "https://git.example.com/me/proj.git")
            .with_branch("topic")
            .with_config("branch.topic.remote", "fork");
        assert_eq!(remote_in(&git, &host(), &slug).unwrap().as_deref(), Some("upstream"));
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const REPO: &str = r#"{"id":1,"name":"r","full_name":"o/r","description":"The thing","owner":{"login":"o"},"private":false,"fork":false,"archived":false,"stars_count":3,"forks_count":1,"open_issues_count":2,"open_pr_counter":1,"default_branch":"main","html_url":"https://forge.test/o/r","clone_url":"https://forge.test/o/r.git","ssh_url":"git@forge.test:o/r.git"}"#;
    const NEW: &str = r#"{"id":2,"name":"n","full_name":"me/n","owner":{"login":"me"},"default_branch":"main","html_url":"https://forge.test/me/n","clone_url":"https://forge.test/me/n.git"}"#;
    const FORK: &str = r#"{"id":3,"name":"r","full_name":"me/r","owner":{"login":"me"},"fork":true,"default_branch":"main","html_url":"https://forge.test/me/r","clone_url":"https://forge.test/me/r.git"}"#;

    fn fake() -> Arc<forgejo_core::http::FakeTransport> {
        let fake = t::on(
            t::transport(),
            "GET",
            "/api/v1/settings/api",
            Canned::json(200, r#"{"max_response_items":50}"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/user/repos", t::one_page(&format!("[{REPO}]")));
        let fake = t::on(fake, "GET", "/api/v1/users/nobody/repos", t::one_page("[]"));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", Canned::json(200, REPO));
        let fake = t::on(fake, "PATCH", "/api/v1/repos/o/r", Canned::json(200, REPO));
        let fake = t::on(fake, "POST", "/api/v1/user/repos", Canned::json(201, NEW));
        let fake = t::on(fake, "POST", "/api/v1/repos/o/r/forks", Canned::json(202, FORK));
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r", t::empty());
        let fake =
            t::on(fake, "GET", "/api/v1/user", Canned::json(200, r#"{"id":7,"login":"me"}"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/licenses",
            Canned::json(200, r#"[{"key":"MIT","name":"MIT License","url":"u"}]"#),
        );
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/licenses/MIT",
            Canned::json(
                200,
                r#"{"key":"MIT","name":"MIT License","url":"u","implementation":"","body":"MIT License\n"}"#,
            ),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/gitignore/templates", Canned::json(200, r#"["Rust"]"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/gitignore/templates/Rust",
            Canned::json(200, r#"{"name":"Rust","source":"/target\n"}"#),
        );
        let fake =
            t::on(fake, "GET", "/api/v1/label/templates", Canned::json(200, r#"["Default"]"#));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/label/templates/Default",
            Canned::json(
                200,
                r#"[{"name":"Kind/Bug","color":"ee0701","exclusive":true,"description":"Broken"}]"#,
            ),
        );
        Arc::new(fake)
    }

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf
    /// that prints on stdout; and that the leaves which print nothing there still print nothing.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let runs: &[&[&str]] = &[
            &["repo", "list"],
            &["repo", "list", "--json", "full_name,private"],
            &["repo", "list", "--jq", ".[].name"],
            &["repo", "list", "--json"],
            &["repo", "list", "nobody"],
            &["repo", "list", "nobody", "--json", "name"],
            &["repo", "view", "o/r"],
            &["repo", "view", "o/r", "--json", "full_name,stars_count"],
            &["repo", "view", "o/r", "--jq", ".default_branch"],
            &["repo", "view", "o/r", "--json"],
            &["repo", "create", "n", "--private"],
            &["repo", "create", "n", "--private", "--json", "full_name"],
            &["repo", "create", "n", "--private", "--jq", ".clone_url"],
            &["repo", "create", "n", "--private", "--json"],
            &["repo", "fork", "o/r"],
            &["repo", "fork", "o/r", "--json", "full_name,fork"],
            &["repo", "fork", "o/r", "--jq", ".html_url"],
            &["repo", "fork", "o/r", "--json"],
            &["repo", "edit", "o/r", "--description", "The thing"],
            &["repo", "edit", "o/r", "--description", "The thing", "--json", "description"],
            &["repo", "edit", "o/r", "--description", "The thing", "--jq", ".name"],
            &["repo", "edit", "o/r", "--json"],
            &["repo", "rename", "o/r", "r2"],
            &["repo", "rename", "o/r", "r2", "--json"],
            &["repo", "set-default", "--view"],
            &["repo", "set-default", "--view", "--json"],
            &["repo", "archive", "o/r", "--yes"],
            &["repo", "unarchive", "o/r", "--yes", "--json"],
            &["repo", "delete", "o/r", "--yes"],
            &["repo", "license", "list"],
            &["repo", "license", "list", "--json", "key"],
            &["repo", "license", "list", "--jq", ".[].name"],
            &["repo", "license", "list", "--json"],
            &["repo", "license", "view", "MIT"],
            &["repo", "license", "view", "MIT", "--json", "key,name"],
            &["repo", "gitignore", "list"],
            &["repo", "gitignore", "list", "--json", "name"],
            &["repo", "gitignore", "list", "--json"],
            &["repo", "gitignore", "view", "Rust"],
            &["repo", "gitignore", "view", "Rust", "--jq", ".source"],
            &["repo", "label-set", "list"],
            &["repo", "label-set", "list", "--jq", ".[].name"],
            &["repo", "label-set", "view", "Default"],
            &["repo", "label-set", "view", "Default", "--json", "name,exclusive"],
            &["repo", "label-set", "view", "Default", "--json"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake(), t::checkout));
    }

    /// Bug this prevents: the human view landing on stdout when `--output` named a file, so
    /// `--output` worked only for `--json`. Each leaf writes the file exactly what it would
    /// have printed.
    #[test]
    fn the_human_view_honours_output() {
        let fake = fake();
        let runs: &[&[&str]] = &[
            &["repo", "list"],
            &["repo", "view", "o/r"],
            &["repo", "create", "n", "--private"],
            &["repo", "fork", "o/r"],
            &["repo", "rename", "o/r", "r2"],
            &["repo", "set-default", "--view"],
        ];
        for argv in runs {
            let (printed, saved) = t::printed_and_saved(argv, &fake, t::checkout);
            assert!(!printed.is_empty(), "{argv:?} printed nothing to compare");
            assert_eq!(saved, printed, "{argv:?}");
        }
    }
}
