//! `fjo mirror` — push and pull mirrors.
//!
//! # Two different features with one name
//!
//! Forgejo calls both of these "mirroring" and they behave nothing alike:
//!
//! | | pull mirror | push mirror |
//! | --- | --- | --- |
//! | direction | remote → here | here → remote |
//! | how many | **one**, and only settable **when the repository is created** | any number |
//! | the repository | read-only; you cannot push to it | a normal repository |
//! | API | `POST /repos/migrate` with `mirror: true` | `POST …/push_mirrors` |
//!
//! The asymmetry is the thing to communicate, because it is not a limitation anyone expects:
//! **a pull mirror cannot be added to an existing repository.** There is no endpoint for it. It
//! belongs to `fjo repo create --mirror-from`, which is another wave's file — so this group's
//! help names that command rather than leaving the user to conclude the feature is missing.
//!
//! # What a push mirror actually does
//!
//! Four behaviours that are not obvious from the API's field names, all surfaced in `--help` and
//! in the `list` table:
//!
//! * **It is a force push.** The remote's history is replaced, not merged. A push mirror pointed
//!   at a repository someone else commits to will discard their commits.
//! * **No branch filter means `git push --mirror`**: every branch and every tag, and refs deleted
//!   here are deleted there. A filter narrows it to a comma-separated list of globs
//!   (`main, release/*`), and then only those refs are touched.
//! * **`--sync-on-commit`** pushes on every commit instead of only on the interval.
//! * **LFS is not mirrored over SSH.** Forgejo's LFS transfer needs the HTTP endpoint, so a
//!   mirror configured with `--ssh` silently leaves LFS objects behind. That is a data-loss
//!   surprise for anyone using a push mirror as a backup, so `add --ssh` says so out loud.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::{Error, ErrorKind, NotFound, Result};
use forgejo_core::types::RepoSlug;
use forgejo_model::{PushMirror, Repository};
use futures::StreamExt;

use crate::args::{MirrorInterval, YesArg, credential_risks};
use crate::cmd::support::render::YesNo;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Shown, Window};
use crate::global::GlobalOpts;
use crate::output::{Table, Term};
use crate::runtime::Runtime;

const MIRROR_FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_PUSH_MIRROR);

const LONG_ABOUT: &str = "\
Manage push mirrors and sync existing pull mirrors.

A push mirror copies this repository to a remote. It force-pushes changes and can
overwrite remote history. Without --branch-filter, it mirrors all branches, tags,
and deletions. Filters are comma-separated globs, such as 'main, release/*'.
--sync-on-commit syncs on each commit as well as at the configured interval.
Use HTTPS to mirror LFS objects; SSH mirroring does not include them.

A pull mirror is read-only and must be set up when creating the repository:
`fjo repo create NAME --mirror-from URL`. Once created, use `mirror sync`
and `mirror status` to manage it.

  fjo repo create NAME --mirror-from URL
  fjo mirror list
  fjo mirror add https://github.com/me/proj.git --username me --interval 8h
  fjo mirror add https://codeberg.org/me/proj.git --branch-filter 'main, release/*'
  fjo mirror sync
  fjo mirror status";

#[derive(Debug, ClapArgs)]
#[command(long_about = LONG_ABOUT)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List this repository's push mirrors
    List,
    #[command(about = "Add a push mirror")]
    Add(AddArgs),
    /// Remove a push mirror
    Delete(DeleteArgs),
    #[command(about = "Sync now, rather than waiting for the interval")]
    Sync(SyncArgs),
    /// Mirror configuration and the last result for each
    Status,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Add a push mirror.

Syncs force-push this repository to the remote. Commits that exist only on the
remote will be lost. Without --branch-filter, all branches, tags, and deletions
are mirrored. Use comma-separated globs to filter branches.

Pass --username and enter the password at the prompt. Forgejo refuses an http
address with a user or password in it, and your shell keeps it in its history.
Use HTTPS for LFS support.

  fjo mirror add https://github.com/me/proj.git --username me
  fjo mirror add git@codeberg.org:me/proj.git --ssh
  fjo mirror add https://git.example.org/me/proj.git --branch-filter 'main, release/*'  --interval 30m --sync-on-commit")]
pub struct AddArgs {
    /// Where to push: an https:// or ssh:// URL, or git@host:owner/name
    #[arg(value_name = "ADDRESS")]
    pub address: String,

    /// How often to sync: 30m, 10m0s, 24h. `0` disables scheduled syncing
    // Forgejo's own default for a mirror, sent because this route answers 400 without one.
    #[arg(long, value_name = "DURATION", default_value = "8h")]
    pub interval: MirrorInterval,

    /// Comma-separated globs; omit to mirror every branch and tag
    #[arg(long, value_name = "GLOBS")]
    pub branch_filter: Option<String>,

    /// Also push whenever a commit arrives, not only on the interval
    #[arg(long)]
    pub sync_on_commit: bool,

    /// Authenticate with the repository's SSH key rather than a password. LFS is not mirrored
    /// over SSH
    #[arg(long)]
    pub ssh: bool,

    /// Username on the remote
    #[arg(long, value_name = "USER")]
    pub username: Option<String>,

    /// Password or token; prompted for when --username is given and this is not
    #[arg(long, value_name = "SECRET")]
    pub password: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct DeleteArgs {
    /// The mirror's remote name, from the REMOTE column of `fjo mirror list`
    #[arg(value_name = "REMOTE")]
    pub remote: String,

    #[command(flatten)]
    pub yes: YesArg,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Sync mirrors now.

Without flags, syncs both pull and push mirrors for this repository.
Forgejo syncs all push mirrors together; individual mirrors cannot be selected.")]
pub struct SyncArgs {
    /// Only the push mirrors (this repository → remotes)
    #[arg(long)]
    pub push: bool,

    /// Only the pull mirror (remote → this repository)
    #[arg(long, conflicts_with = "push")]
    pub pull: bool,
}

impl Cmd {
    fn fields(&self) -> FieldTable {
        match self {
            Self::List | Self::Add(_) | Self::Status => MIRROR_FIELDS,
            // Both are 204s.
            Self::Delete(_) | Self::Sync(_) => FieldTable::REPORTS,
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let Prepared::Ready(emit) = Emit::prepare(globals, args.command.fields())? else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let slug = rt.repo(globals)?.slug.clone();
        match &args.command {
            Cmd::List => list(&api, globals, &slug, emit).await,
            Cmd::Add(a) => add(rt, &api, &slug, a, emit).await,
            Cmd::Delete(a) => delete(rt, &api, &slug, a).await,
            Cmd::Sync(a) => sync(rt, &api, support::Reach::of(globals), &slug, a).await,
            Cmd::Status => status(&api, support::Reach::of(globals), &slug, emit).await,
        }
    })
}

// -------------------------------------------------------------------------------------- list

async fn list(api: &Api, globals: &GlobalOpts, slug: &RepoSlug, emit: &mut Emit) -> Result<()> {
    let window = Window::new(globals);
    let reach = support::Reach::of(globals);
    let mirrors = fetch(api, window, slug).await?;
    let shown = Shown::counted("push mirrors")
        .when_empty(format!(
            "{slug} has no push mirrors. Add one with `{}`. For a new pull mirror, use `{}`.",
            reach.in_repo("mirror add ADDRESS", slug),
            reach.command("repo create NAME --mirror-from URL"),
        ))
        .window(window);
    emit.list(&mirrors, shown, |t| fill_list(t, &mirrors))?;
    if !emit.machine() && mirrors.iter().any(|m| !m.last_error.trim().is_empty()) {
        emit.done(&format!(
            "A mirror with an ERROR is not retrying on its own schedule until the cause is fixed; \
             `{}` retries now.",
            reach.in_repo("mirror sync --push", slug)
        ));
    }
    Ok(())
}

/// The `list` table.
pub(crate) fn fill_list(t: &mut Table, mirrors: &[PushMirror]) {
    t.headers(["REMOTE", "ADDRESS", "BRANCHES", "INTERVAL", "ON COMMIT", "LAST SYNC", "ERROR"]);
    for m in mirrors {
        t.row([
            support::render::dash(&m.remote_name),
            support::render::dash(&m.remote_address),
            branches(&m.branch_filter),
            support::render::dash(&m.interval),
            support::render::yes_no(m.sync_on_commit, YesNo::YesNo).to_owned(),
            support::render::when(m.last_update),
            support::render::dash(&first_line(&m.last_error)),
        ]);
    }
}

/// `(all branches and tags)` rather than an empty cell.
///
/// An empty `branch_filter` is not "no branches" — it is *every* branch and tag, which is the
/// opposite reading and the one a blank cell invites.
fn branches(filter: &str) -> String {
    if filter.trim().is_empty() { "(all, --mirror)".to_owned() } else { filter.to_owned() }
}

// --------------------------------------------------------------------------------------- add

async fn add(
    rt: &Runtime,
    api: &Api,
    slug: &RepoSlug,
    args: &AddArgs,
    emit: &mut Emit,
) -> Result<()> {
    // Forgejo refuses a user in an http address, and stores the rest of any address as typed and
    // shows it to every administrator of the repository. `--username`/`--password` keep a
    // credential out of that and out of the shell's history.
    for risk in credential_risks(&args.address) {
        support::warn(&format!("warning: {}.", risk.advice()));
    }
    if args.ssh {
        // Said before the call, not after: someone mirroring an LFS repository as a backup needs
        // to know this while they can still choose an https:// address.
        support::warn(
            "warning: SSH mirroring excludes LFS objects. Use an https:// address to include them.",
        );
    }

    let password = match (&args.username, &args.password) {
        (Some(user), None) => Some(ask_secret(
            rt,
            &format!("Password or token for {user} on the remote"),
            "--password (or omit --username for an unauthenticated remote)",
        )?),
        (_, given) => given.clone(),
    };

    let body = forgejo_model::CreatePushMirrorOption {
        branch_filter: args.branch_filter.clone(),
        interval: Some(args.interval.as_go()),
        remote_address: Some(args.address.clone()),
        remote_password: password,
        remote_username: args.username.clone(),
        sync_on_commit: Some(args.sync_on_commit),
        use_ssh: Some(args.ssh),
    };
    let mirror = api
        .repo()
        .add_push_mirror(&slug.owner, &slug.name, &body)
        .await
        .map_err(|e| explain_added(e, args.interval))?;

    support::note(
        rt.term(),
        &format!(
            "Mirroring {slug} to {} as {}: {}, every {}",
            support::render::dash(&mirror.remote_address),
            support::render::dash(&mirror.remote_name),
            if mirror.branch_filter.trim().is_empty() {
                "all branches and tags (force push, like git push --mirror)".to_owned()
            } else {
                format!("branches matching {} (force push)", mirror.branch_filter)
            },
            support::render::dash(&mirror.interval)
        ),
    );
    // The note above is the human's answer; the document is a machine's.
    if emit.machine() { emit.json(&mirror) } else { Ok(()) }
}

// ------------------------------------------------------------------------------------ delete

async fn delete(rt: &Runtime, api: &Api, slug: &RepoSlug, args: &DeleteArgs) -> Result<()> {
    support::confirm(
        args.yes,
        support::Action::Question(&format!("Stop mirroring {slug} to {}?", args.remote)),
    )?;
    api.repo()
        .delete_push_mirror(&slug.owner, &slug.name, &args.remote)
        .await
        .map_err(|e| explain_named(e, slug, &args.remote))?;
    support::note(rt.term(), &format!("Removed push mirror {}", args.remote));
    Ok(())
}

// -------------------------------------------------------------------------------------- sync

async fn sync(
    rt: &Runtime,
    api: &Api,
    reach: support::Reach<'_>,
    slug: &RepoSlug,
    args: &SyncArgs,
) -> Result<()> {
    // Which endpoints apply is a property of the repository, so read it first rather than making
    // the user know. `mirror-sync` on a repository that is not a pull mirror is an error, and
    // `push_mirrors-sync` on one with no push mirrors does nothing quietly.
    let (repo, has_push) = sync_state(api, slug).await?;

    let do_pull = args.pull || (!args.push && repo.mirror);
    let do_push = args.push || (!args.pull && has_push);

    if !do_pull && !do_push {
        return Err(support::usage(format!(
            "{slug} has no mirrors to sync. Add a push mirror with `{}`. Pull mirrors must be \
             created with `{}`.",
            reach.in_repo("mirror add ADDRESS", slug),
            reach.command("repo create NAME --mirror-from URL"),
        )));
    }

    let mut steps = Steps::default();
    if do_pull {
        if !repo.mirror {
            return Err(support::usage(format!(
                "{slug} is not a pull mirror. Pull mirroring must be enabled when creating the repository."
            )));
        }
        api.repo().mirror_sync(&slug.owner, &slug.name).await.map_err(explain)?;
        steps.done(format!("a pull-mirror sync of {slug} was queued"));
        support::note(
            rt.term(),
            &format!(
                "Queued a pull-mirror sync of {slug} from {}",
                support::render::dash(&repo.original_url)
            ),
        );
    }
    if do_push {
        api.repo().push_mirror_sync(&slug.owner, &slug.name).await.map_err(|e| {
            let retry = reach.in_repo("mirror sync --push", slug);
            steps.failed("push to the push mirrors", explain(e), [retry.into()])
        })?;
        support::note(
            rt.term(),
            &format!(
                "Queued a push to all mirrors of {slug}. Check results with `{}`.",
                reach.in_repo("mirror list", slug)
            ),
        );
    }
    Ok(())
}

// ------------------------------------------------------------------------------------ status

async fn status(
    api: &Api,
    reach: support::Reach<'_>,
    slug: &RepoSlug,
    emit: &mut Emit,
) -> Result<()> {
    let (repo, mirrors) = status_state(api, slug).await?;
    emit.one_text(&mirrors, |term| render_status(term, reach, slug, &repo, &mirrors))
}

/// The `status` detail view: the pull mirror (or the fact that there is none, and why one cannot
/// be added), then every push mirror with the four behaviours that surprise people.
pub(crate) fn render_status(
    term: &Term,
    reach: support::Reach<'_>,
    slug: &RepoSlug,
    repo: &Repository,
    mirrors: &[PushMirror],
) -> String {
    // `let _ =` throughout: `fmt::Write` on a `String` cannot fail.
    use std::fmt::Write as _;
    let mut o = String::new();

    if !term.tty {
        // One line per mirror, prefixed by direction, so both kinds share one stable shape:
        // `direction<TAB>name<TAB>address<TAB>branches<TAB>interval<TAB>error`.
        if repo.mirror {
            let _ = writeln!(o, "pull\t-\t{}\t-\t{}\t", repo.original_url, repo.mirror_interval);
        }
        for m in mirrors {
            let _ = writeln!(
                o,
                "push\t{}\t{}\t{}\t{}\t{}",
                m.remote_name,
                m.remote_address,
                m.branch_filter,
                m.interval,
                first_line(&m.last_error)
            );
        }
        return o;
    }

    let _ = writeln!(o, "{slug}");
    let _ = writeln!(o);
    if repo.mirror {
        let _ = writeln!(o, "pull mirror  (this repository is read-only)");
        let _ = writeln!(o, "  from      {}", support::render::dash(&repo.original_url));
        let _ = writeln!(o, "  interval  {}", support::render::dash(&repo.mirror_interval));
        let _ = writeln!(o, "  last      {}", support::render::when(repo.mirror_updated));
    } else {
        let _ = writeln!(o, "pull mirror  none");
        let _ = writeln!(
            o,
            "  Forgejo can only make a repository a pull mirror when it is created:\n  \
             `{}`.",
            reach.command("repo create NAME --mirror-from URL")
        );
    }
    let _ = writeln!(o);
    if mirrors.is_empty() {
        let _ = writeln!(o, "push mirrors none  (`{}`)", reach.in_repo("mirror add ADDRESS", slug));
        return o;
    }
    let _ = writeln!(o, "push mirrors  {} (force push)", mirrors.len());
    for m in mirrors {
        let _ = writeln!(o);
        let _ = writeln!(o, "  {}", support::render::dash(&m.remote_name));
        let _ = writeln!(o, "    to        {}", support::render::dash(&m.remote_address));
        let _ = writeln!(o, "    branches  {}", branches(&m.branch_filter));
        let _ = writeln!(o, "    interval  {}", support::render::dash(&m.interval));
        let _ = writeln!(
            o,
            "    on commit {}",
            support::render::yes_no(m.sync_on_commit, YesNo::YesNo)
        );
        let _ = writeln!(o, "    last sync {}", support::render::when(m.last_update));
        if !m.last_error.trim().is_empty() {
            let _ = writeln!(o, "    error     {}", first_line(&m.last_error));
        }
        if !m.public_key.trim().is_empty() {
            // The key the *remote* has to authorise. Nothing else in the tool prints it, and a
            // mirror configured with --ssh does not work until it is installed there.
            let _ = writeln!(o, "    ssh key   {}", m.public_key.trim());
        }
    }
    o
}

// ------------------------------------------------------------------------------------ shared

/// The repository and whether it has any push mirror, concurrently.
///
/// `join!` rather than `try_join!`, and this one is not a preference: the mirror listing is
/// *allowed* to fail — a non-`Ok` first item is read below as "no push mirrors", which is how
/// someone who may write to the repository without administering it, and so may not list its push
/// mirrors, still gets a working `mirror sync --pull`.
/// `try_join!` would turn that tolerated failure into a hard abort. `repo` is unwrapped first,
/// through [`explain`], so the error precedence is the serial version's.
///
/// Split out from [`sync`] so a `FakeTransport` test can assert both requests without a
/// [`Runtime`].
async fn sync_state(api: &Api, slug: &RepoSlug) -> Result<(Repository, bool)> {
    let query = forgejo_client::query::RepoListPushMirrorsQuery::default();
    // Bound rather than called inline: `api.repo()` returns a borrow of `api`, and a temporary of
    // it does not outlive the `join!` that awaits both futures.
    let repos = api.repo();
    let (repo, mirrors) = futures::join!(
        repos.get(&slug.owner, &slug.name),
        repos.list_push_mirrors(&slug.owner, &slug.name, &query).take(1).collect::<Vec<_>>(),
    );
    let repo: Repository = repo.map_err(explain)?;
    Ok((repo, mirrors.first().is_some_and(std::result::Result::is_ok)))
}

/// The repository and its push mirrors, concurrently.
///
/// `join!` rather than `try_join!` for the same reason as everywhere else in this build: the
/// error a user is shown must not depend on which request the network answered first. `repo` is
/// unwrapped before `mirrors`, which is the order the serial version reported them in.
///
/// Split out from [`status`] so a `FakeTransport` test can assert both requests without a
/// [`Runtime`].
async fn status_state(api: &Api, slug: &RepoSlug) -> Result<(Repository, Vec<PushMirror>)> {
    // Bound rather than called inline: `api.repo()` returns a borrow of `api`, and a temporary of
    // it does not outlive the `join!` that awaits both futures.
    let repos = api.repo();
    let (repo, mirrors) =
        futures::join!(repos.get(&slug.owner, &slug.name), fetch(api, Window::ALL, slug));
    let repo: Repository = repo.map_err(explain)?;
    Ok((repo, mirrors?))
}

async fn fetch(api: &Api, window: Window, slug: &RepoSlug) -> Result<Vec<PushMirror>> {
    let query = forgejo_client::query::RepoListPushMirrorsQuery::default();
    let mirrors = api.repo().list_push_mirrors(&slug.owner, &slug.name, &query);
    window.drain(mirrors).await.map_err(explain)
}

fn first_line(s: &str) -> String {
    s.lines().next().unwrap_or("").trim().to_owned()
}

/// Every mirror endpoint answers 400 `Mirror feature is disabled` when the *instance* has
/// mirroring switched off, which is nothing the values sent can mend. (`DISABLE_NEW_PUSH` stops
/// only the web form: the API does not read it.)
fn explain(e: Error) -> Error {
    match &*e.kind {
        ErrorKind::Validation { server_message: Some(said), .. }
            if said.contains("Mirror feature is disabled") =>
        {
            e.with_hint(
                "mirroring is switched off for the whole instance, with [mirror] ENABLED = false \
                 in the server's app.ini. Only its administrator can turn it on.",
            )
        }
        _ => e,
    }
}

/// [`explain`], and a refusal without a reason: Forgejo compares the interval with the instance's
/// shortest one and answers 400 with an error it does not have (`%!s(<nil>)`).
fn explain_added(e: Error, interval: MirrorInterval) -> Error {
    let ErrorKind::Validation { server_message, .. } = &*e.kind else { return explain(e) };
    let said = server_message.as_deref().unwrap_or_default().trim();
    // An empty `message` arrives as the raw body, the excerpt kept when nothing else was said.
    let blank = serde_json::from_str::<serde_json::Value>(said)
        .is_ok_and(|body| body["message"].as_str().is_some_and(|m| m.trim().is_empty()));
    if !(blank || matches!(said, "" | "%!s(<nil>)")) || interval.is_never() {
        return explain(e);
    }
    e.with_hint(format!(
        "Forgejo gives no reason. The instance may ask for a longer interval than {interval}, the \
         one sent ([mirror] MIN_INTERVAL in the server's app.ini): pass a longer one with \
         --interval"
    ))
}

fn explain_named(e: Error, slug: &RepoSlug, remote: &str) -> Error {
    match e.not_found() {
        Some(NotFound::Object) => e.with_hint(format!(
            "no push mirror named {remote:?}. Use the generated name from the REMOTE column of `{}`.",
            support::command("mirror list").with_repo(slug)
        )),
        _ => explain(e),
    }
}

/// Ask for a secret the flags did not carry, echoing nothing; with nobody to ask, a usage error
/// saying which flag supplies it.
fn ask_secret(rt: &Runtime, question: &str, flag: &str) -> Result<String> {
    if !support::can_prompt(rt) {
        return Err(support::usage(format!("{question}; pass {flag}")));
    }
    support::interact::secret(support::interact::Needed::Flag(flag), question)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing as t;
    use crate::cmd::support::testing::example as testing;
    use forgejo_core::http::transport::{Canned, FakeTransport};
    use std::sync::Arc;

    const MIRRORS: &str = r#"[
      {"remote_name":"remote_mirror_abc123",
       "remote_address":"https://github.com/me/proj.git",
       "branch_filter":"","interval":"8h0m0s","sync_on_commit":true,
       "last_error":"","last_update":null,"repo_name":"proj","public_key":""},
      {"remote_name":"remote_mirror_def456",
       "remote_address":"https://codeberg.org/me/proj.git",
       "branch_filter":"main, release/*","interval":"10m0s","sync_on_commit":false,
       "last_error":"authentication required\nsee the log","last_update":null,
       "repo_name":"proj","public_key":""}
    ]"#;

    fn mirrors() -> Vec<PushMirror> {
        serde_json::from_str(MIRRORS).expect("the fixture is valid PushMirror JSON")
    }

    /// How many times the repository and the push-mirror listing were asked for.
    fn requests(t: &FakeTransport) -> (usize, usize) {
        let get = testing::method("GET");
        (
            t.calls_to(&get, "/api/v1/repos/them/proj").len(),
            t.calls_to(&get, "/api/v1/repos/them/proj/push_mirrors").len(),
        )
    }

    /// A server that takes any push mirror for `o/r`.
    fn adding() -> Arc<FakeTransport> {
        let made = r#"{"remote_name":"remote_mirror_x","remote_address":"https://h.test/o/r"}"#;
        let path = "/api/v1/repos/o/r/push_mirrors";
        Arc::new(t::on(t::transport(), "POST", path, Canned::json(200, made)))
    }

    /// Bug this prevents: a warning about what is stored with the mirror, or left out of it,
    /// printed on a terminal only, or not at all: a script's log is where it is needed.
    #[test]
    fn what_a_new_mirror_stores_or_leaves_out_is_warned_of_without_a_terminal() {
        for (argv, warnings) in [
            (&["https://me:pw@h.test/o/r"][..], &["has an `@`"][..]),
            (&["https://h.test/o/r?token=pw"], &["parameter named for a credential"]),
            (
                &["https://me@h.test/o/r?token=pw"],
                &["has an `@`", "parameter named for a credential"],
            ),
            (&["git@h.test:o/r", "--ssh"], &["SSH mirroring excludes LFS objects"]),
            (&["https://h.test/o/r"], &[]),
        ] {
            let argv = [&["mirror", "add"], argv].concat();
            let said = t::run_both(&argv, &adding(), t::checkout);
            said.result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(said.err.matches("warning: ").count(), warnings.len(), "{}", said.err);
            for warning in warnings {
                assert!(said.err.contains(warning), "{argv:?}: {}", said.err);
            }
            assert!(!said.err.contains("pw"), "the address is not repeated: {}", said.err);
        }
    }

    /// Bug this prevents: an interval shorter than the instance allows refused as
    /// `%!s(<nil>)`, which is all Forgejo says, with nothing to go on.
    #[test]
    fn a_refusal_without_a_reason_points_at_the_interval() {
        let hint = |status, said: &str, given: &[&str]| {
            let body = serde_json::json!({"message": said, "url": "https://h.test/api/swagger"});
            let body = body.to_string();
            let path = "/api/v1/repos/o/r/push_mirrors";
            let fake = t::on(t::transport(), "POST", path, Canned::json(status, body));
            let argv = [&["mirror", "add", "https://h.test/o/r"], given].concat();
            let e = t::run_argv(&argv, Arc::new(fake), t::checkout).expect_err("refused");
            e.ctx.hint.unwrap_or_default()
        };
        for said in ["%!s(<nil>)", ""] {
            assert!(hint(400, said, &[]).contains("a longer interval than 8h,"), "{said:?}");
            let short = hint(400, said, &["--interval", "90s"]);
            assert!(short.contains("than 1m30s,") && short.contains("--interval"), "{short}");
        }
        assert_eq!(hint(400, "%!s(<nil>)", &["--interval", "0"]), "", "never too short");
        assert_eq!(hint(400, "SSH authentication not available.", &[]), "");
    }

    /// Bug this prevents: no interval sent when none is given, which Forgejo answers with 400
    /// (`time: invalid duration ""`).
    #[test]
    fn a_new_mirror_always_sends_an_interval() {
        for (given, sent) in
            [(&[][..], "8h0m0s"), (&["--interval", "30m"], "0h30m0s"), (&["--interval", "0"], "0s")]
        {
            let fake = adding();
            let argv = [&["mirror", "add", "https://h.test/o/r"], given].concat();
            t::run_both(&argv, &fake, t::checkout).result.unwrap();
            let body = t::body(&fake, "POST", "/api/v1/repos/o/r/push_mirrors");
            assert_eq!(body["interval"], sent, "{argv:?}");
        }
    }

    /// `fjo mirror delete .. --yes` sent `DELETE repos/o/r/push_mirrors/..`, which a URL parser
    /// reads as `DELETE repos/o/r`: the repository itself. Every spelling of a dot segment is a
    /// usage error, and nothing reaches the wire: `%2e%2e` is sent as `%252e%252e`, which a
    /// proxy that decodes twice reads as `..` all the same.
    #[test]
    fn deleting_a_mirror_named_dot_dot_sends_nothing() {
        for name in ["..", ".", "%2e%2e", ".%2E", "%252e%252e", "..;", "%2e%2e;x"] {
            let fake = Arc::new(FakeTransport::new().fallback(Canned::json(204, "")));
            let argv = ["mirror", "delete", name, "--yes", "-R", "them/proj"];
            let e = crate::cmd::support::testing::run_argv(
                &argv,
                fake.clone(),
                crate::cmd::support::testing::checkout,
            )
            .expect_err("a dot segment");
            assert_eq!(e.exit_code(), 2, "{name}: {e}");
            assert!(e.to_string().contains(&format!("{name:?}")), "{name}: {e}");
            assert!(fake.calls().is_empty(), "{name}: {:?}", fake.calls());
        }
    }

    /// Bug this prevents: `sync` deciding which endpoints apply from two *serial* reads, and then
    /// — having overlapped them — a failing push-mirror listing aborting the whole command.
    /// A non-`Ok` first item is "no push mirrors", which is how an instance with push mirroring
    /// switched off still gets a working `mirror sync --pull`; `try_join!` would have turned that
    /// tolerated failure into a hard error.
    #[tokio::test]
    async fn sync_reads_the_repository_and_the_mirror_list_and_tolerates_the_list_failing() {
        let both = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj",
                    Canned::json(200, r#"{"full_name":"them/proj","name":"proj","mirror":true}"#),
                )
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/push_mirrors",
                    testing::one_page(MIRRORS),
                ),
        );
        let slug = RepoSlug::new("them", "proj");
        let (repo, has_push) = sync_state(&testing::api(both.clone()), &slug).await.expect("sync");
        assert!(repo.mirror);
        assert!(has_push);
        // Counted per path rather than with `call_count`: the paginator's one-off capability
        // probe (`/settings/api`, `/nodeinfo`) is cached on the client and is not this command's
        // cost, so counting every recorded call would measure the wrong thing.
        assert_eq!(requests(&both), (1, 1), "{:?}", both.calls());

        // The listing 404s — this instance has push mirroring switched off — and the pull mirror
        // is still syncable.
        let pull_only = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj",
                    Canned::json(200, r#"{"full_name":"them/proj","name":"proj","mirror":true}"#),
                )
                .fallback(Canned::json(404, r#"{"message":"Not Found"}"#)),
        );
        let (repo, has_push) =
            sync_state(&testing::api(pull_only.clone()), &slug).await.expect("sync");
        assert!(repo.mirror);
        assert!(!has_push, "a failing listing is 'no push mirrors', not an error");
        assert_eq!(requests(&pull_only), (1, 1), "{:?}", pull_only.calls());
    }

    /// Bug this prevents: `status`'s two independent reads staying serial, and the error the user
    /// sees depending on which one the network answered first. The repository is unwrapped before
    /// the mirrors, which is the order the serial version reported them in.
    #[tokio::test]
    async fn status_reads_the_repository_and_its_mirrors_and_keeps_the_repositorys_error_first() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj",
                    Canned::json(200, r#"{"full_name":"them/proj","name":"proj"}"#),
                )
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj/push_mirrors",
                    testing::one_page(MIRRORS),
                ),
        );
        let slug = RepoSlug::new("them", "proj");
        let (repo, mirrors) =
            status_state(&testing::api(fake.clone()), &slug).await.expect("status");
        assert_eq!(repo.full_name, "them/proj");
        assert_eq!(mirrors.len(), 2);
        assert_eq!(requests(&fake), (1, 1), "{:?}", fake.calls());

        // Both fail; the repository's error is the one reported, whichever arrived first.
        let broken = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("GET"),
                    "/api/v1/repos/them/proj",
                    Canned::json(500, r#"{"message":"boom"}"#),
                )
                .fallback(Canned::json(403, r#"{"message":"token does not have scope"}"#)),
        );
        let e = status_state(&testing::api(broken), &slug).await.unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::ServerError { .. }), "{e:?}");
    }

    /// Bug this prevents: `add` putting the branch filter, the interval, or `use_ssh` in the wrong
    /// field — a mirror configured with `sync_on_commit` where the user asked for a branch filter
    /// force-pushes every ref on every commit, which is a data-loss shape.
    #[tokio::test]
    async fn add_posts_every_option_under_the_apis_own_field_name() {
        let fake = Arc::new(FakeTransport::new().on(
            testing::method("POST"),
            "/api/v1/repos/them/proj/push_mirrors",
            Canned::json(
                201,
                r#"{"remote_name":"remote_mirror_abc123",
              "remote_address":"https://github.com/me/proj.git",
              "branch_filter":"main, release/*","interval":"0h30m0s","sync_on_commit":true}"#,
            ),
        ));
        let api = testing::api(fake.clone());
        let body = forgejo_model::CreatePushMirrorOption {
            branch_filter: Some("main, release/*".to_owned()),
            interval: Some("30m".parse::<MirrorInterval>().unwrap().as_go()),
            remote_address: Some("https://github.com/me/proj.git".to_owned()),
            remote_password: Some("hunter2".to_owned()),
            remote_username: Some("me".to_owned()),
            sync_on_commit: Some(true),
            use_ssh: Some(false),
        };
        api.repo().add_push_mirror("them", "proj", &body).await.unwrap();

        let call =
            &fake.calls_to(&testing::method("POST"), "/api/v1/repos/them/proj/push_mirrors")[0];
        let sent: serde_json::Value =
            serde_json::from_slice(call.body.as_ref().expect("a JSON body")).unwrap();
        assert_eq!(sent["branch_filter"], "main, release/*");
        assert_eq!(sent["interval"], "0h30m0s");
        assert_eq!(sent["sync_on_commit"], true);
        assert_eq!(sent["use_ssh"], false);
        assert_eq!(sent["remote_username"], "me");
    }

    /// Bug this prevents: `sync` calling the wrong endpoint. `mirror-sync` pulls *in* and
    /// `push_mirrors-sync` pushes *out*; the names are one hyphen apart and the directions are
    /// opposite, so getting it wrong on a pull mirror overwrites the upstream.
    #[tokio::test]
    async fn the_two_sync_endpoints_are_not_interchangeable() {
        let fake = Arc::new(
            FakeTransport::new()
                .on(
                    testing::method("POST"),
                    "/api/v1/repos/them/proj/mirror-sync",
                    Canned::new(200),
                )
                .on(
                    testing::method("POST"),
                    "/api/v1/repos/them/proj/push_mirrors-sync",
                    Canned::new(200),
                )
                .fallback(Canned::json(404, r#"{"message":"no"}"#)),
        );
        let api = testing::api(fake.clone());
        api.repo().mirror_sync("them", "proj").await.unwrap();
        api.repo().push_mirror_sync("them", "proj").await.unwrap();
        assert_eq!(
            fake.calls_to(&testing::method("POST"), "/api/v1/repos/them/proj/mirror-sync").len(),
            1
        );
        assert_eq!(
            fake.calls_to(&testing::method("POST"), "/api/v1/repos/them/proj/push_mirrors-sync")
                .len(),
            1
        );
    }

    fn render_list(term: &Term, mirrors: &[PushMirror]) -> String {
        testing::listed(term, mirrors, Shown::counted("push mirrors"), |t| fill_list(t, mirrors))
    }

    #[test]
    fn the_list_table_renders_the_same_data_two_ways() {
        insta::assert_snapshot!("mirror_list_human", render_list(&testing::term(), &mirrors()));
        insta::assert_snapshot!("mirror_list_piped", render_list(&Term::piped(), &mirrors()));
    }

    #[test]
    fn the_json_output_uses_the_apis_own_field_names() {
        insta::assert_snapshot!(
            "mirror_list_json",
            testing::as_json(
                MIRROR_FIELDS,
                "remote_name,remote_address,branch_filter,interval,sync_on_commit",
                &mirrors()
            )
        );
    }

    /// The `status` view for a repository that is *not* a pull mirror, which is the common case
    /// and the one where the help has to explain that one cannot be added later.
    #[test]
    fn the_status_view_explains_that_a_pull_mirror_cannot_be_added_later() {
        let repo = Repository::default();
        let out = render_status(
            &testing::term(),
            support::Reach::of(&GlobalOpts::default()),
            &RepoSlug::new("them", "proj"),
            &repo,
            &mirrors(),
        );
        assert!(out.contains("--mirror-from"), "{out}");
        insta::assert_snapshot!("mirror_status_human", out);
    }

    /// Bug this prevents — the most consequential misreading in this group: an empty
    /// `branch_filter` rendering as a blank cell, which reads as "no branches are mirrored" when
    /// it means the exact opposite: every branch and every tag, deletions included.
    #[test]
    fn an_empty_branch_filter_says_all_branches_not_nothing() {
        assert_eq!(branches(""), "(all, --mirror)");
        assert_eq!(branches("   "), "(all, --mirror)");
        assert_eq!(branches("main, release/*"), "main, release/*");
    }

    fn rendered(e: &Error) -> String {
        forgejo_core::error::render::render(e, forgejo_core::error::render::Color::Never)
    }

    fn with_status(e: Error) -> Error {
        e.with_ctx(forgejo_core::error::RequestCtx { status: Some(404), ..Default::default() })
    }

    /// Both explanations keep the not-found: exit 5 and the request, so a script that tests for
    /// "not found" is not handed a usage error instead.
    #[test]
    fn a_missing_remote_name_explains_where_the_name_comes_from() {
        let e = explain_named(
            with_status(Error::new(ErrorKind::ResourceNotFound {
                kind: forgejo_core::error::Resource::PushMirror,
                id: "origin".to_owned(),
                slug: None,
                org: None,
                server_message: None,
            })),
            &RepoSlug::new("them", "proj"),
            "origin",
        );
        assert_eq!(e.exit_code(), 5);
        assert_eq!(e.ctx.status, Some(404));
        assert!(rendered(&e).contains("REMOTE column"), "{}", rendered(&e));
    }

    /// Bug this prevents: an instance with mirroring switched off reported as if the values sent
    /// were wrong, or with a setting Forgejo does not have named as the reason.
    #[test]
    fn mirroring_switched_off_names_the_instance_setting() {
        use crate::cmd::support::testing;
        let off = r#"{"message":"Mirror feature is disabled","url":"x"}"#;
        let path = "/api/v1/repos/o/r/push_mirrors";
        for method in ["GET", "POST"] {
            let fake = testing::on(testing::transport(), method, path, Canned::json(400, off));
            let argv: &[&str] = match method {
                "GET" => &["mirror", "list", "-R", "o/r"],
                _ => &["mirror", "add", "https://h.example/o/r.git", "-R", "o/r"],
            };
            let e = testing::run_argv(argv, Arc::new(fake), testing::checkout).unwrap_err();
            let msg = e.ctx.hint.unwrap_or_default();
            assert!(msg.contains("[mirror] ENABLED = false"), "{msg}");
            assert!(!msg.contains("ALLOW_PUSH_MIRRORS"), "{msg}");
        }
    }
}

/// The whole output contract of every leaf, as the binary runs it.
#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use crate::cmd::support::testing as t;

    const MIRRORS: &str = r#"[
      {"remote_name":"remote_mirror_abc123",
       "remote_address":"https://github.com/me/proj.git",
       "interval":"8h0m0s","sync_on_commit":true,
       "last_error":"","last_update":null,"repo_name":"proj"},
      {"remote_name":"remote_mirror_def456",
       "remote_address":"https://codeberg.org/me/proj.git",
       "interval":"10m0s","sync_on_commit":false,
       "last_error":"authentication required\nsee the log","last_update":null,
       "repo_name":"proj"}
    ]"#;
    const REPO: &str = r#"{"id":1,"name":"proj","full_name":"them/proj","mirror":false,
       "owner":{"login":"them"}}"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        use forgejo_core::http::transport::Canned;
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/them/proj", Canned::json(200, REPO));
        let fake = t::on(fake, "GET", "/api/v1/repos/them/proj/push_mirrors", t::one_page(MIRRORS));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/them/empty",
            Canned::json(200, REPO.replace("them/proj", "them/empty")),
        );
        let fake = t::on(fake, "GET", "/api/v1/repos/them/empty/push_mirrors", t::one_page("[]"));
        let fake = t::on(
            fake,
            "POST",
            "/api/v1/repos/them/proj/push_mirrors",
            Canned::json(
                200,
                r#"{"remote_name":"remote_mirror_new","remote_address":"https://elsewhere.test/r.git",
                   "interval":"8h0m0s","sync_on_commit":false,"last_error":"","last_update":null}"#,
            ),
        );
        let r = ["-R", "them/proj"];
        let line = |args: &[&'static str]| -> Vec<&'static str> {
            args.iter().copied().chain(r.iter().copied()).collect()
        };
        let runs = [
            line(&["mirror", "list"]),
            line(&["mirror", "list", "--json", "remote_name,interval"]),
            line(&["mirror", "list", "--jq", ".[].remote_address"]),
            line(&["mirror", "list", "--json"]),
            vec!["mirror", "list", "-R", "them/empty"],
            vec!["mirror", "list", "-R", "them/empty", "--json", "remote_name"],
            line(&["mirror", "status"]),
            line(&["mirror", "status", "--json", "remote_name"]),
            line(&["mirror", "status", "--jq", "length"]),
            line(&["mirror", "status", "--json"]),
            line(&["mirror", "add", "https://elsewhere.test/r.git"]),
            line(&["mirror", "add", "https://elsewhere.test/r.git", "--json", "remote_name"]),
            line(&["mirror", "add", "https://elsewhere.test/r.git", "--jq", ".interval"]),
        ];
        let runs: Vec<&[&str]> = runs.iter().map(Vec::as_slice).collect();
        insta::assert_snapshot!(t::output_report(
            &runs,
            &Arc::new(fake),
            forgejo_core::context::git::FakeGit::not_a_repo
        ));
    }
}
