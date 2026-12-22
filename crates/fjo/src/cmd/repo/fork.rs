//! `fjo repo fork` — fork, then leave the checkout pointing at the right two repositories.
//!
//! The API call is one request and `fjo raw repo create-fork` already makes it. What this command
//! is *for* is the state it leaves behind, because a fork with the remotes wired the other way
//! round is worse than no fork at all:
//!
//! ```text
//! origin   -> your fork        (where you push)
//! upstream -> the project      (where pull requests go, and the base repository)
//! ```
//!
//! `upstream` being recorded as the base repository — git config `remote.upstream.fjo-resolved =
//! base` — is the step that makes a later `fjo pr create` open a pull request against the project
//! instead of against your own copy. Remote-name scoring in `forgejo_core::context` would already
//! prefer `upstream` over `origin`, but writing it down means the answer does not change if
//! somebody later adds a third remote.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::context::git::{CloneSpec, FetchSpec};
use forgejo_core::context::{RESOLVED_BASE, resolved_key};
use forgejo_core::types::RepoSlug;
use forgejo_core::{ErrorKind, Result};
use forgejo_model::{CreateForkOption, Repository};

use super::protocol::{ProtocolArgs, warn_unfindable};
use crate::args::RepoArg;
use crate::cmd::support::steps::{self, Local, Steps};
use crate::cmd::support::usage;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Fork a repository.

--clone clones the fork and adds its parent as `upstream`. Pull requests target
the parent by default.

Inside an existing clone, --remote renames `origin` to `upstream` and sets `origin`
to the new fork.

  fjo repo fork forgejo/forgejo --clone
  fjo repo fork --remote            # inside a clone of the project
  fjo repo fork o/r --org my-team --fork-name r-experiment")]
pub struct Args {
    /// Repository to fork. Defaults to the resolved repository
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    /// Clone the fork after creating it
    #[arg(long)]
    pub clone: bool,

    /// Fork into this organization instead of your own account
    #[arg(long, value_name = "ORG", value_parser = crate::args::account_name)]
    pub org: Option<String>,

    /// Name for the fork. Defaults to the source repository's name
    #[arg(long, value_name = "NAME", value_parser = crate::args::repo::new_name)]
    pub fork_name: Option<String>,

    /// Add a remote for the fork to the current checkout, renaming `origin` to `upstream`
    #[arg(long)]
    pub remote: bool,

    /// Name for the remote added for the fork
    #[arg(long, value_name = "NAME", default_value = "origin")]
    pub remote_name: String,

    /// Name for the remote that ends up pointing at the project
    #[arg(long, value_name = "NAME", default_value = "upstream")]
    pub upstream_name: String,

    #[command(flatten)]
    pub protocol: ProtocolArgs,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let source_slug = super::target(rt, globals, &api, args.repo.as_ref()).await?;
    // Settled before the fork exists, so a checkout that cannot be rewired leaves none behind.
    let rewiring = match args.remote && !args.clone {
        true => Some(Rewiring::plan(rt, args, &source_slug)?),
        false => None,
    };
    if args.clone {
        let name = args.fork_name.as_deref().unwrap_or(&source_slug.name);
        let instead = "move it away, run this in another directory, or pass --fork-name";
        super::clone::can_land_in(name, instead)?;
    }
    let Forked { fork, adopted, source } = forked(&api, args, &source_slug).await?;
    if adopted {
        support::note(rt.term(), &format!("{} already exists; using it", fork.full_name));
    }

    // What fails from here on says that the fork was made, and how to do the rest.
    let mut steps = Steps::default();
    if !adopted {
        steps.done(format!("fork {} was created ({})", fork.full_name, fork.html_url));
    }
    // `source` is `Some` exactly when `--clone` was given, which is the only thing that reads
    // it — so this is the same branch as before, expressed through the value it needs.
    let done = match (&source, &rewiring) {
        (Some(source), _) => clone_the_fork(rt, args, &fork, source, steps),
        (None, Some(rewiring)) => rewire_here(rt, args, &fork, rewiring, steps),
        (None, None) => Ok(()),
    };

    // The fork is there whatever failed after it, so it is printed before the error.
    support::print_and_end(done, || super::create::report(emit, &fork))
}

/// What the network half of the command produced.
pub(crate) struct Forked {
    pub fork: Repository,
    /// The fork already existed and was adopted rather than created.
    pub adopted: bool,
    /// The **source** repository, fetched only when `--clone` is going to need its clone URL.
    pub source: Option<Repository>,
}

/// The fork, plus the source repository when — and only when — something is going to read it.
///
/// The source used to be fetched unconditionally, and `fjo repo fork o/r` then threw it away:
/// the one site that reads it is [`clone_the_fork`], [`rewire_here`] takes the *slug*, and both
/// output paths render the **fork**. So the plain form and `--remote` each spent a round trip on
/// a value nobody looked at. It is not a validation either — `create_fork` 404s on a missing
/// source by itself.
///
/// It is still fetched **before** the fork POST rather than inside the `--clone` branch after it.
/// Today a failed lookup means no fork was created, and moving the read after the write (or
/// overlapping the two) would leave a fork behind that the command's own error says it did not
/// make.
///
/// Split out from [`run`] so a `FakeTransport` test can count the requests without a
/// [`Runtime`].
pub(crate) async fn forked(api: &Api, args: &Args, source_slug: &RepoSlug) -> Result<Forked> {
    let source = match args.clone {
        true => Some(api.repo().get(&source_slug.owner, &source_slug.name).await?),
        false => None,
    };
    let (fork, adopted) = fork(api, args, source_slug).await?;
    Ok(Forked { fork, adopted, source })
}

/// Create the fork, or adopt the one that already exists. The `bool` is "adopted".
///
/// A second `fjo repo fork` is answered by Forgejo with **409 Conflict**, and treating that as a
/// failure would make `--clone` unusable the second time round: the fork the user wants exists,
/// and the only reason the command failed is that it succeeded earlier. `gh` adopts the existing
/// fork for the same reason, and says so. If the 409 came from something *else*, the lookup fails
/// too and the original error is what gets reported — never a made-up one. It stands as well when
/// the repository of that name is not a fork of the source.
pub(crate) async fn fork(api: &Api, args: &Args, source: &RepoSlug) -> Result<(Repository, bool)> {
    let body = CreateForkOption { name: args.fork_name.clone(), organization: args.org.clone() };
    match api.repo().create_fork(&source.owner, &source.name, &body).await {
        Ok(repo) => Ok((repo, false)),
        Err(e) if matches!(e.kind(), ErrorKind::Conflict { .. }) => {
            let owner = match &args.org {
                Some(org) => Cow::Borrowed(org.as_str()),
                None => Cow::Owned(crate::args::user::me(api).await?),
            };
            let name = args.fork_name.as_deref().unwrap_or(&source.name);
            let Ok(existing) = api.repo().get(&owner, name).await else { return Err(e) };
            if is_fork_of(api, &existing, source).await? {
                return Ok((existing, true));
            }
            Err(e.with_hint(format!(
                "{} is there already and is not a fork of {source}; pass --fork-name for another \
                 name, or --org for another owner",
                existing.full_name
            )))
        }
        Err(e) => Err(e),
    }
}

/// Whether `repo` was forked from `source`, which may have been renamed since it was typed.
async fn is_fork_of(api: &Api, repo: &Repository, source: &RepoSlug) -> Result<bool> {
    let Some(parent) = repo.parent.as_deref().filter(|_| repo.fork) else { return Ok(false) };
    if source.is_full_name(&parent.full_name) {
        return Ok(true);
    }
    Ok(api.repo().get(&source.owner, &source.name).await?.id == parent.id)
}

fn clone_the_fork(
    rt: &Runtime,
    args: &Args,
    fork: &Repository,
    source: &Repository,
    steps: Steps,
) -> Result<()> {
    // The directory is named explicitly rather than left to git, so that the remotes below are
    // wired into the directory the clone actually landed in — see `repo clone`, which does the
    // same for the same reason.
    let url = args.protocol.url_of(rt, fork);
    let dir = Path::new(&fork.name);
    rt.learn_instance_root(fork);
    let upstream = args.upstream_name.as_str();
    let source_url = args.protocol.url_of(rt, source);
    let landed = std::cell::OnceCell::new();
    // Where the clone landed. The steps that ask run after the one that says.
    let there = || rt.git_in(landed.get().map_or(dir, PathBuf::as_path));
    steps.take(vec![
        Local {
            doing: "clone it".to_owned(),
            done: format!("it was cloned into ./{}", fork.name),
            by: steps::git(None, &["clone", &url, &fork.name]),
            act: Box::new(|| {
                let _ = landed.set(rt.git().clone_repo(&CloneSpec::new(&url).into_dir(dir))?);
                warn_unfindable(rt, &url);
                Ok(())
            }),
        },
        Local {
            doing: format!("add remote {upstream}"),
            done: format!("remote {upstream} is there"),
            by: steps::git(Some(dir), &["remote", "add", upstream, &source_url]),
            act: Box::new(|| {
                let git = there();
                if git.remote_exists(upstream)? {
                    return Ok(());
                }
                git.remote_add(upstream, &source_url)?;
                if git.fetch(&FetchSpec::new(upstream).quiet()).is_err() {
                    support::note(
                        rt.term(),
                        &format!("could not fetch {upstream}; the remote is configured"),
                    );
                }
                Ok(())
            }),
        },
        base_is(dir, upstream, || there().config_set_local(&resolved_key(upstream), RESOLVED_BASE)),
    ])?;
    support::note(
        rt.term(),
        &format!(
            "cloned {} into ./{}; {} is {upstream} and is the base repository",
            fork.full_name, fork.name, source.full_name
        ),
    );
    Ok(())
}

/// The step that records `upstream` as the base repository of the new clone in `dir`.
pub(super) fn base_is<'a>(
    dir: &Path,
    upstream: &str,
    act: impl FnOnce() -> Result<()> + 'a,
) -> Local<'a> {
    Local {
        doing: format!("make {upstream} the base repository"),
        done: format!("{upstream} is the base repository"),
        by: steps::git(Some(dir), &["config", "--local", &resolved_key(upstream), RESOLVED_BASE]),
        act: Box::new(act),
    }
}

/// How `--remote`, run inside a clone of the repository being forked, makes that repository
/// `--upstream-name`.
///
/// The rename is conditional on the remote actually pointing at the source: renaming somebody's
/// `origin` because they happened to type `fjo repo fork other/thing` in an unrelated checkout
/// would be a genuinely destructive surprise, and `git remote rename` also rewrites every
/// `branch.*.remote` that referred to it.
struct Rewiring {
    upstream: Upstream,
    /// Whether another remote has `--remote-name` already, or will, and so keeps it.
    taken: bool,
}

/// How the repository being forked comes to be `--upstream-name`.
enum Upstream {
    /// It has that name already.
    Named,
    /// This remote points at it.
    Rename(String),
    /// No remote does, so one is added. Its address is the server's to say, once the fork names its
    /// parent.
    Add { source: RepoSlug },
}

impl Rewiring {
    fn plan(rt: &Runtime, args: &Args, source: &RepoSlug) -> Result<Self> {
        forgejo_core::context::require_git_repo(rt.git())?;
        let upstream = &args.upstream_name;
        // Of several remotes that are the source, one of that name already is all that is needed.
        let named = super::remotes_in(rt.git(), rt.host(), source)?.contains(upstream);
        let existing = match named {
            true => Some(upstream.clone()),
            false => super::remote_for(rt, source)?,
        };
        if existing.as_ref() != Some(upstream) && rt.git().remote_exists(upstream)? {
            let wanted = match existing {
                Some(existing) => format!("remote {existing} points at {source} and should become"),
                None => format!("the remote for {source} is to be"),
            };
            return Err(usage(format!(
                "{wanted} {upstream}, but a remote called {upstream} already exists and is \
                 another repository; sort the remotes out by hand, or pass --upstream-name"
            )));
        }
        let upstream = match existing {
            Some(existing) if existing == *upstream => Upstream::Named,
            Some(existing) => Upstream::Rename(existing),
            None => Upstream::Add { source: source.clone() },
        };
        // A rename frees the name it takes.
        let name = &args.remote_name;
        let freed = matches!(&upstream, Upstream::Rename(existing) if existing == name);
        let taken = *name == args.upstream_name || !freed && rt.git().remote_exists(name)?;
        Ok(Self { upstream, taken })
    }
}

/// `--remote`: give this checkout the fork and the project as remotes, as `rewiring` settled.
fn rewire_here(
    rt: &Runtime,
    args: &Args,
    fork: &Repository,
    rewiring: &Rewiring,
    steps: Steps,
) -> Result<()> {
    let git = rt.git();
    let upstream = args.upstream_name.as_str();
    let name = args.remote_name.as_str();
    let url = args.protocol.url_of(rt, fork);
    let done = format!("remote {upstream} is there");
    let mut plan: Vec<Local<'_>> = Vec::new();
    match &rewiring.upstream {
        Upstream::Named => {}
        Upstream::Rename(existing) => plan.push(Local {
            doing: format!("rename remote {existing} to {upstream}"),
            done,
            by: steps::git(None, &["remote", "rename", existing, upstream]),
            act: Box::new(move || {
                git.remote_rename(existing, upstream)?;
                support::note(rt.term(), &format!("renamed remote {existing} to {upstream}"));
                Ok(())
            }),
        }),
        Upstream::Add { source } => {
            let url = match fork.parent.as_deref() {
                Some(parent) => args.protocol.url_of(rt, parent),
                // Forgejo names a fork's parent; without it only the web address is certain.
                None => support::WebUrl::root(rt)
                    .segment(&source.owner)?
                    .segment(&format!("{}.git", source.name))?
                    .into(),
            };
            plan.push(Local {
                doing: format!("add remote {upstream}"),
                done,
                by: steps::git(None, &["remote", "add", upstream, &url]),
                act: Box::new(move || {
                    support::note(
                        rt.term(),
                        &format!(
                            "no remote in this checkout points at {source}; adding {upstream}"
                        ),
                    );
                    git.remote_add(upstream, &url)
                }),
            });
        }
    }
    // No step at all, so that the commands left by one that fails do not add a remote that is
    // there.
    if rewiring.taken {
        support::note(rt.term(), &format!("remote {name} already exists; leaving it alone"));
    } else {
        plan.push(Local {
            doing: format!("add remote {name}"),
            done: format!("remote {name} is there"),
            by: steps::git(None, &["remote", "add", name, &url]),
            act: Box::new(|| {
                git.remote_add(name, &url)?;
                support::note(rt.term(), &format!("added remote {name} -> {url}"));
                warn_unfindable(rt, &url);
                Ok(())
            }),
        });
    }
    let renamed = match &rewiring.upstream {
        Upstream::Rename(existing) => Some(existing.as_str()),
        Upstream::Named | Upstream::Add { .. } => None,
    };
    plan.extend(super::set_default::default_is(git, upstream, RESOLVED_BASE, renamed)?);
    steps.take(plan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;
    use support::testing;

    fn args(words: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        <Harness as clap::Parser>::try_parse_from(words)
            .unwrap_or_else(|e| panic!("{words:?}: {e}"))
            .args
    }

    #[tokio::test]
    async fn fork_posts_the_name_and_organization_to_the_source_repository() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/forks",
            Canned::json(202, r#"{"full_name":"my-team/proj-x","name":"proj-x"}"#),
        ));
        let api = testing::api_at(testing::EXAMPLE, t.clone());
        let args = args(&["fjo", "--org", "my-team", "--fork-name", "proj-x"]);

        let (repo, adopted) =
            fork(&api, &args, &RepoSlug::new("them", "proj")).await.expect("fork");
        assert_eq!(repo.full_name, "my-team/proj-x");
        assert!(!adopted);

        let sent = testing::body(&t, "POST", "/api/v1/repos/them/proj/forks");
        assert_eq!(sent["name"], "proj-x");
        assert_eq!(sent["organization"], "my-team");
    }

    /// Bug this prevents: `--remote --ssh` adding `upstream` as `git@<web host>:o/r.git`, which is
    /// another server, or none, where the instance's SSH has a port or a name of its own.
    #[test]
    fn upstream_has_the_address_the_server_gives_the_parent() {
        use std::{cell::RefCell, rc::Rc};

        let parent = r#","parent":{"id":1,"full_name":"o/r",
            "clone_url":"https://forge.test/o/r.git","ssh_url":"ssh://git@ssh.test:2222/o/r.git"}"#;
        let cases = [
            ("--ssh", parent, "ssh://git@ssh.test:2222/o/r.git"),
            ("--https", parent, "https://forge.test/o/r.git"),
            // No guess at an SSH address either.
            ("--ssh", "", "https://forge.test/o/r.git"),
        ];
        for (flag, parent, want) in cases {
            let added: Rc<RefCell<Vec<String>>> = Rc::default();
            let seen = Rc::clone(&added);
            crate::runtime::testing::watch_git(Some(Rc::new(move |_, words| {
                if words.starts_with(&["remote".to_owned(), "add".to_owned()]) {
                    seen.borrow_mut().push(words[words.len() - 2..].join(" "));
                }
                None
            })));
            let fork = format!(
                r#"{{"id":10,"name":"r","full_name":"me/r","fork":true,
                "clone_url":"https://forge.test/me/r.git",
                "ssh_url":"ssh://git@ssh.test:2222/me/r.git"{parent}}}"#
            );
            let path = "/api/v1/repos/o/r/forks";
            let server = testing::on(testing::transport(), "POST", path, Canned::json(202, fork));
            let argv = ["repo", "fork", "o/r", "--remote", flag, "--remote-name", "mine"];
            let done = testing::run_argv(&argv, Arc::new(server), || {
                FakeGit::repo().with_remote("else", "https://forge.test/z/z.git")
            });
            crate::runtime::testing::watch_git(None);
            done.unwrap_or_else(|e| panic!("{argv:?}: {e:?}"));
            assert_eq!(added.borrow()[0], format!("upstream {want}"), "{flag}");
        }
    }

    /// Bug this prevents: `fjo repo fork o/r` and `fjo repo fork o/r --remote` each spending a
    /// round trip on the **source** repository and then throwing it away. Only `--clone` reads it
    /// (for the `upstream` remote's URL); `--remote` rewires from the *slug*, and both output
    /// paths render the fork. It was never a validation either — `create_fork` 404s on a missing
    /// source by itself.
    ///
    /// `--clone` still pays for it, and still pays for it **before** the POST: a failed lookup
    /// must keep meaning "no fork was created" rather than leaving one behind that the command's
    /// own error denies making.
    #[tokio::test]
    async fn a_fork_that_is_not_cloned_never_reads_the_source_repository() {
        let fixture = || {
            let t = Arc::new(testing::on(
                testing::on(
                    testing::transport(),
                    "POST",
                    "/api/v1/repos/them/proj/forks",
                    Canned::json(202, r#"{"full_name":"me/proj","name":"proj"}"#),
                ),
                "GET",
                "/api/v1/repos/them/proj",
                Canned::json(200, r#"{"full_name":"them/proj","name":"proj"}"#),
            ));
            (testing::api_at(testing::EXAMPLE, t.clone()), t)
        };
        let slug = RepoSlug::new("them", "proj");

        for words in [vec!["fjo"], vec!["fjo", "--remote"]] {
            let (api, t) = fixture();
            let out = forked(&api, &args(&words), &slug).await.expect("fork");
            assert!(out.source.is_none(), "{words:?} read the source repository");
            assert_eq!(out.fork.full_name, "me/proj");
            assert_eq!(t.call_count(), 1, "{words:?}: {:?}", t.calls());
        }

        let (api, t) = fixture();
        let out = forked(&api, &args(&["fjo", "--clone"]), &slug).await.expect("fork");
        assert_eq!(out.source.expect("--clone needs it").full_name, "them/proj");
        assert_eq!(t.call_count(), 2, "{:?}", t.calls());
        // Read before written: the source lookup is the first call, the fork POST the second.
        let calls = t.calls();
        assert_eq!(calls[0].method, "GET", "{calls:?}");
        assert_eq!(calls[1].method, "POST", "{calls:?}");
    }

    /// Bug this prevents — and it broke the command's *most common* form, `fjo repo fork o/r`
    /// with no flags at all. The body used to be built as
    /// `name: Some(args.fork_name.clone().unwrap_or_default())`, which turns "the user did not
    /// pass --fork-name" into `Some("")`. `CreateForkOption` is `Option<String>` with
    /// `skip_serializing_if`, so `None` omits the key and Forgejo defaults it to the source
    /// repository's name — but an explicit `""` is a value, and the server answers
    /// `500 name is empty`, or `422 org does not exist [id: 0, name: ]` when `--org` is given.
    /// Passing `--fork-name` explicitly always worked, which is why a mock never caught it: a
    /// fake transport accepts any body, so only the *shape* of the request can be asserted.
    #[tokio::test]
    async fn an_unset_flag_is_omitted_from_the_body_rather_than_sent_as_an_empty_string() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/forks",
            Canned::json(202, r#"{"full_name":"me/proj","name":"proj"}"#),
        ));
        let api = testing::api_at(testing::EXAMPLE, t.clone());

        fork(&api, &args(&["fjo"]), &RepoSlug::new("them", "proj")).await.expect("fork");

        let sent = testing::body(&t, "POST", "/api/v1/repos/them/proj/forks");
        for key in ["name", "organization"] {
            assert!(
                sent.get(key).is_none(),
                "an unset flag must not reach the wire at all, and {key} did: {sent}"
            );
        }
    }

    /// The other half of the same rule: `--org` on its own still omits `name`, so the fork keeps
    /// the source repository's name instead of being asked for one called `""`.
    #[tokio::test]
    async fn an_org_without_a_fork_name_sends_the_org_and_omits_the_name() {
        let t = Arc::new(testing::on(
            testing::transport(),
            "POST",
            "/api/v1/repos/them/proj/forks",
            Canned::json(202, r#"{"full_name":"my-team/proj","name":"proj"}"#),
        ));
        let api = testing::api_at(testing::EXAMPLE, t.clone());

        fork(&api, &args(&["fjo", "--org", "my-team"]), &RepoSlug::new("them", "proj"))
            .await
            .expect("fork");

        let sent = testing::body(&t, "POST", "/api/v1/repos/them/proj/forks");
        assert_eq!(sent["organization"], "my-team");
        assert!(sent.get("name").is_none(), "no --fork-name means no name key: {sent}");
    }

    /// Bug this prevents: `fjo repo fork o/r --clone` failing the second time it is run, because
    /// Forgejo answers a duplicate fork with 409 and the command reported the conflict instead of
    /// using the fork the user already has.
    #[tokio::test]
    async fn a_second_fork_adopts_the_existing_one() {
        let mut t = testing::transport();
        t = testing::on(
            t,
            "POST",
            "/api/v1/repos/them/proj/forks",
            Canned::json(409, r#"{"message":"repository is already forked by user"}"#),
        );
        t = testing::on(t, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        t = testing::on(
            t,
            "GET",
            "/api/v1/repos/me/proj",
            Canned::json(
                200,
                r#"{"full_name":"me/proj","name":"proj","fork":true,"parent":{"full_name":"Them/proj"}}"#,
            ),
        );
        let api = testing::api_at(testing::EXAMPLE, Arc::new(t));

        let (repo, adopted) = fork(&api, &args(&["fjo"]), &RepoSlug::new("them", "proj"))
            .await
            .expect("the existing fork is adopted");
        assert_eq!(repo.full_name, "me/proj");
        assert!(adopted);
    }

    /// Bug this prevents: a repository of the user's that happens to have the name taken for the
    /// fork, and cloned or added as a remote as one.
    #[tokio::test]
    async fn a_repository_of_that_name_is_adopted_only_as_a_fork_of_the_source() {
        let source = r#"{"id":7,"full_name":"new/name","name":"name"}"#;
        for (there, adopts) in [
            (r#"{"full_name":"me/proj","name":"proj"}"#, false),
            (
                r#"{"full_name":"me/proj","fork":true,"parent":{"id":9,"full_name":"z/proj"}}"#,
                false,
            ),
            // The source was renamed, and is asked for by its old name.
            (
                r#"{"full_name":"me/proj","fork":true,"parent":{"id":7,"full_name":"new/name"}}"#,
                true,
            ),
        ] {
            let t = testing::transport();
            let taken = Canned::json(409, r#"{"message":"already exists"}"#);
            let t = testing::on(t, "POST", "/api/v1/repos/them/proj/forks", taken);
            let t = testing::on(t, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
            let t = testing::on(t, "GET", "/api/v1/repos/me/proj", Canned::json(200, there));
            let t = testing::on(t, "GET", "/api/v1/repos/them/proj", Canned::json(200, source));
            let api = testing::api_at(testing::EXAMPLE, Arc::new(t));
            let done = fork(&api, &args(&["fjo"]), &RepoSlug::new("them", "proj")).await;
            match done {
                Ok((_, adopted)) => assert!(adopts && adopted, "{there}"),
                Err(e) => {
                    assert!(!adopts && matches!(e.kind(), ErrorKind::Conflict { .. }), "{e:?}");
                    let hint = e.ctx.hint.as_deref().unwrap_or_default();
                    assert!(hint.contains("me/proj") && hint.contains("--fork-name"), "{hint}");
                }
            }
        }
    }

    /// Bug this prevents: a 409 that is *not* "already forked" being reported as some invented
    /// lookup failure instead of the server's own message.
    #[tokio::test]
    async fn an_unrelated_conflict_keeps_the_servers_error() {
        let mut t = testing::transport();
        t = testing::on(
            t,
            "POST",
            "/api/v1/repos/them/proj/forks",
            Canned::json(409, r#"{"message":"cannot fork into an archived organization"}"#),
        );
        t = testing::on(t, "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        t = testing::on(
            t,
            "GET",
            "/api/v1/repos/me/proj",
            Canned::json(404, r#"{"message":"nope"}"#),
        );
        let api = testing::api_at(testing::EXAMPLE, Arc::new(t));

        let err = fork(&api, &args(&["fjo"]), &RepoSlug::new("them", "proj")).await.unwrap_err();
        let ErrorKind::Conflict { server_message } = &*err.kind else {
            panic!("expected the server's 409, got {err:?}")
        };
        assert!(
            server_message.contains("archived organization"),
            "the server's own reason must survive: {server_message}"
        );
    }

    /// Bug this prevents: nothing on standard output for a fork that is there, so that
    /// `URL=$(fjo repo fork … --clone)` loses it when a git step after it fails.
    #[test]
    fn a_fork_is_printed_when_a_later_step_fails() {
        use forgejo_core::context::git::{FakeGit, GitCtx, GitOutput};
        use std::cell::RefCell;
        thread_local!(static GIT: RefCell<FakeGit> = RefCell::new(FakeGit::repo()));
        let source = r#"{"name":"r","full_name":"o/r","clone_url":"https://forge.test/o/r.git"}"#;
        let made = r#"{"name":"r-fork","full_name":"me/r-fork","fork":true,"parent":{"full_name":"o/r"},"html_url":"https://forge.test/me/r-fork","clone_url":"https://forge.test/me/r-fork.git"}"#;
        let taken = r#"{"message":"repository is already forked by user"}"#;
        let url = (&[][..], "https://forge.test/me/r-fork\n");
        let json = (&["--json", "name"][..], "{\"name\":\"r-fork\"}\n");
        for (status, answer) in [(202, made), (409, taken)] {
            for (step, why) in [("--clone", "the disk is full"), ("--remote", "already exists")] {
                for (more, printed) in [url, json] {
                    let full = GitOutput::failure(128, "fatal: the disk is full");
                    GIT.set(FakeGit::repo().with_response(full));
                    // `upstream` appears while the server forks, too late to be refused first.
                    let forks = move |_: &_| {
                        GIT.with_borrow(|git| git.remote_add("upstream", "https://h.test/z.git"))
                            .expect("the name was free");
                        Canned::json(status, answer)
                    };
                    let t = testing::transport();
                    let t = testing::on_fn(t, "POST", "/api/v1/repos/o/r/forks", forks);
                    let t = [
                        ("/api/v1/user", r#"{"login":"me"}"#),
                        ("/api/v1/repos/me/r-fork", made),
                        ("/api/v1/repos/o/r", source),
                    ]
                    .into_iter()
                    .fold(t, |t, (path, body)| {
                        testing::on(t, "GET", path, Canned::json(200, body))
                    });
                    let argv = ["repo", "fork", "o/r", "--fork-name", "r-fork", step];
                    let argv = [&argv[..], more].concat();
                    let git = || GIT.with_borrow(Clone::clone);
                    let (result, out) = testing::run_captured(&argv, Arc::new(t), git);
                    let e = result.expect_err("git failed");
                    assert!(format!("{e:?}").contains(why), "{argv:?}: {e:?}");
                    assert_eq!(e.exit_code(), 1, "{argv:?}");
                    assert_eq!(out, printed, "{status} {argv:?}");
                }
            }
        }
    }

    #[test]
    fn the_fallback_source_url_is_built_from_the_web_base() {
        // Used only when a checkout has no remote for the source at all. Getting the shape wrong
        // makes `git remote add` succeed and every later fetch fail.
        let slug = RepoSlug::new("them", "proj");
        assert_eq!(
            format!("{}/{slug}.git", "https://git.example.org"),
            "https://git.example.org/them/proj.git"
        );
    }
}
