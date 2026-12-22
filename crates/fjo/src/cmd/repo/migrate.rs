//! `fjo repo migrate` — import a repository the server clones itself, from another forge or any
//! git address, optionally with its issues, labels, milestones, pull requests and releases.
//!
//! # Source credentials never come from the command line
//!
//! The source's password or token reaches Forgejo in the request body, and from the command line it
//! would also reach shell history and the process list. So there are no `--auth-password` or
//! `--auth-token` value flags: a password comes from `--auth-password-file`, a hidden prompt or a
//! pipe; a token from `--auth-token-file` or `--with-token` (a prompt or a pipe). A file flag
//! takes `-` for stdin. Under `--dry-run` nothing is read, and the report shows the mask.
//!
//! # Refused before any request
//!
//! A mirror copies git data only, a plain `git` source has no issues or releases, and not every
//! forge's importer brings everything ([`Items::copied_from`]), so asking for what would not come
//! is a usage error: Forgejo leaves it out without a word. An address with credentials in it is refused by [`CloneUrl`] itself.
//!
//! # The answer comes when the import has ended
//!
//! Forgejo imports while the request waits, for as long as that takes, and goes on when the
//! request is lost. It makes the new repository first and leaves it there when the import fails.
//! So a failure says how to find out what became of it ([`explain`]).

use clap::Args as ClapArgs;
use forgejo_client::query::{IssueListIssuesQuery, RepoListReleasesQuery};
use forgejo_core::error::NotFound;
use forgejo_core::http::encode::seg;
use forgejo_core::http::{ItemStream, Request};
use forgejo_core::types::RepoSlug;
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{MigrateRepoOptions, MigrateRepoOptionsService, Repository};

use futures::{StreamExt as _, TryStreamExt as _};

use crate::args::{CloneUrl, DefaultOwner, MirrorInterval, RepoArg, known_enum};
use crate::cmd::support::interact::{self, Ask, InDryRun, Needed, SecretAsk, SecretSource};
use crate::cmd::support::resolve::same_name_ci;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, FileArg, Shape, usage};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Import a repository into Forgejo. The server clones the address itself, so it
must be reachable from the server, not only from here.

With --service naming the source forge, its issues, labels, milestones, pull
requests, releases and wiki can come along; asking for one that Forgejo cannot
import from that forge is refused. Credentials for the source are read
from a file, stdin, or a hidden prompt, never from the command line.

The command waits until the import has ended, which can take a while. An
organization's repositories are imported by its owners.

Choose --public or --private, or answer the visibility prompt.

  fjo repo migrate https://example.com/o/r.git --private
  fjo repo migrate https://github.com/o/r me/r --service github --issues --labels \\
      --auth-token-file ~/.gh-token --public
  fjo repo migrate https://git.example.org/o/r.git --mirror --mirror-interval 8h --private
  fjo repo migrate https://git.example.org/o/r.git --auth-user me --private
  pass show gh | fjo repo migrate https://github.com/o/r --service github --with-token --private")]
pub struct Args {
    /// The address Forgejo clones from: http(s) or git, without credentials or an `@` in it (write
    /// a literal @ as %40)
    #[arg(value_name = "CLONE-URL")]
    pub url: CloneUrl,

    /// `owner/name`, or a bare name in your own account. Defaults to the URL's last segment
    #[arg(value_name = "OWNER/NAME")]
    pub name: Option<RepoArg>,

    /// The forge the source lives on, so its issues and releases can be copied
    #[arg(
        long,
        value_name = "SERVICE",
        default_value = "git",
        value_parser = known_enum::<MigrateRepoOptionsService>()
    )]
    pub service: MigrateRepoOptionsService,

    /// Anyone can read it
    #[arg(long, conflicts_with = "private")]
    pub public: bool,

    /// Only you and your collaborators can read it
    #[arg(long)]
    pub private: bool,

    /// One-line description
    #[arg(long, value_name = "TEXT")]
    pub description: Option<String>,

    /// Keep it a pull mirror of the source
    #[arg(long)]
    pub mirror: bool,

    /// How often the mirror pulls, e.g. 8h or 30m; 0 means only when asked
    #[arg(long, value_name = "DURATION", requires = "mirror")]
    pub mirror_interval: Option<MirrorInterval>,

    #[command(flatten)]
    pub items: Items,

    /// Copy the LFS objects too, where the server keeps any
    #[arg(long)]
    pub lfs: bool,

    /// Where the source's LFS objects live, when not beside the repository
    #[arg(long, value_name = "URL", requires = "lfs", value_parser = lfs_endpoint)]
    pub lfs_endpoint: Option<CloneUrl>,

    #[command(flatten)]
    pub auth: AuthArgs,
}

/// What besides the git data to copy. Everything but the wiki needs a `--service` with an API.
#[derive(Debug, Clone, Copy, Default, ClapArgs)]
pub struct Items {
    /// Copy the wiki, which a plain git source's address brings anyway. From a forge, Forgejo then
    /// switches releases off in the new repository unless they are copied too
    #[arg(long)]
    pub wiki: bool,
    /// Copy the issues
    #[arg(long)]
    pub issues: bool,
    /// Copy the labels
    #[arg(long)]
    pub labels: bool,
    /// Copy the milestones
    #[arg(long)]
    pub milestones: bool,
    /// Copy the pull requests
    #[arg(long = "pull-requests")]
    pub pull_requests: bool,
    /// Copy the releases. Forgejo then switches the wiki off unless it is copied too
    #[arg(long)]
    pub releases: bool,
}

impl Items {
    /// Forge metadata, everything but the wiki: what a plain git source or a mirror cannot carry.
    fn metadata(self) -> bool {
        self.flags().iter().any(|(_, given)| *given)
    }

    /// The same, each by its flag.
    fn flags(self) -> [(&'static str, bool); 5] {
        [
            ("--issues", self.issues),
            ("--labels", self.labels),
            ("--milestones", self.milestones),
            ("--pull-requests", self.pull_requests),
            ("--releases", self.releases),
        ]
    }

    /// What Forgejo's importer for `service` copies, from its downloader in Forgejo's
    /// `services/migrations`. One that has no way to list an item answers "not supported", which
    /// Forgejo logs and passes over: the import succeeds without it. The wiki is git data beside
    /// the repository's own, and no importer's business.
    fn copied_from(service: &MigrateRepoOptionsService) -> Self {
        use MigrateRepoOptionsService as S;
        let all = Self {
            wiki: true,
            issues: true,
            labels: true,
            milestones: true,
            pull_requests: true,
            releases: true,
        };
        match service {
            S::Github | S::Gitea | S::Forgejo | S::Gitlab | S::Gitbucket => all,
            S::Onedev | S::Pagure => Self { releases: false, ..all },
            S::Gogs => Self { pull_requests: false, releases: false, ..all },
            S::Bitbucketdc => Self { wiki: true, pull_requests: true, ..Self::default() },
            S::Git | S::Codebase => Self { wiki: true, ..Self::default() },
            // Not judged: the flag's parser takes known services only, and a test asks for each
            // of those to be named above.
            _ => all,
        }
    }
}

/// Credentials for the *source*. Never accepted as an argument value.
#[derive(Debug, Clone, Default, ClapArgs)]
pub struct AuthArgs {
    /// User name on the source; the password is asked for, piped, or read from
    /// --auth-password-file
    #[arg(long, value_name = "USER")]
    pub auth_user: Option<String>,

    /// Read the source password from this file, or `-` for stdin (its first line)
    // `requires` alone lets the token flags in: clap does not ask for a flag that conflicts with
    // one that is there.
    #[arg(
        long,
        value_name = "FILE",
        requires = "auth_user",
        conflicts_with_all = ["auth_token_file", "with_token"]
    )]
    pub auth_password_file: Option<FileArg>,

    /// Read a source API token from this file, or `-` for stdin
    // Whether a token goes with `--auth-user` depends on the service: `check_auth`.
    #[arg(long, value_name = "FILE")]
    pub auth_token_file: Option<FileArg>,

    /// Ask for a source API token (a hidden prompt), or read it from stdin
    #[arg(long, conflicts_with = "auth_token_file")]
    pub with_token: bool,
}

impl AuthArgs {
    /// Whether a token was given, either way.
    fn token(&self) -> bool {
        self.auth_token_file.is_some() || self.with_token
    }
}

/// The source credential, resolved. Its `Debug` never shows the secret.
pub(crate) enum SourceAuth {
    None,
    Password {
        user: String,
        password: String,
    },
    /// A token, and the user its git clone signs in as where that is not the token's own.
    Token {
        token: String,
        user: Option<String>,
    },
}

impl std::fmt::Debug for SourceAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mask = forgejo_core::http::redact::MASK;
        match self {
            Self::None => f.write_str("None"),
            Self::Password { user, .. } => {
                f.debug_struct("Password").field("user", user).field("password", &mask).finish()
            }
            Self::Token { user, .. } => {
                f.debug_struct("Token").field("token", &mask).field("user", user).finish()
            }
        }
    }
}

/// Where the import lands: an owner when one was named (otherwise Forgejo uses your account, so
/// no request is spent asking who you are), and the name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Target {
    pub owner: Option<String>,
    pub name: String,
}

impl From<&RepoSlug> for Target {
    fn from(slug: &RepoSlug) -> Self {
        Self { owner: Some(slug.owner.clone()), name: slug.name.clone() }
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.owner {
            Some(owner) => write!(f, "{owner}/{}", self.name),
            None => f.write_str(&self.name),
        }
    }
}

/// The checks that need no runtime. Every refusal names the flag to change.
pub(crate) fn check(args: &Args) -> Result<()> {
    if args.mirror && args.items.metadata() {
        return Err(usage(
            "a mirror copies git data only; drop the metadata switches (--issues, --labels, \
             --milestones, --pull-requests, --releases) or --mirror",
        ));
    }
    // In the API's list of services, and known to no importer: Forgejo clones the git data and
    // drops the rest, as if `git` had been named.
    if args.service == MigrateRepoOptionsService::Codebase {
        return Err(usage(
            "Forgejo has no importer for codebase, and would copy the git data alone; import it \
             with --service git",
        ));
    }
    let plain = args.service == MigrateRepoOptionsService::Git;
    if plain && args.items.metadata() {
        return Err(usage(
            "plain git has no issues or releases to copy; pass --service github|forgejo|gitlab|…",
        ));
    }
    let copied = Items::copied_from(&args.service).flags();
    let dropped: Vec<&str> = args
        .items
        .flags()
        .into_iter()
        .zip(copied)
        .filter_map(|((flag, asked), (_, copied))| (asked && !copied).then_some(flag))
        .collect();
    if !dropped.is_empty() {
        let copies: Vec<&str> =
            copied.into_iter().filter_map(|(flag, copied)| copied.then_some(flag)).collect();
        return Err(usage(format!(
            "Forgejo's importer for {} has no {}, and would succeed without a word of it; it \
             takes {}",
            args.service.as_str(),
            dropped.join(" or "),
            copies.join(", "),
        )));
    }
    check_auth(args)?;
    if args.name.is_none() {
        name_in(&args.url)?;
    }
    Ok(())
}

/// The credential against what Forgejo does with it for this service: one its importer drops, or
/// does not use for the items asked for, is refused rather than sent to be ignored.
fn check_auth(args: &Args) -> Result<()> {
    use MigrateRepoOptionsService as S;
    let auth = &args.auth;
    let user = auth.auth_user.is_some();
    match (&args.service, auth.token()) {
        // Forgejo reads a token only for a forge's API; a plain git clone authenticates with a
        // user and password.
        (S::Git, true) => Err(usage(
            "a plain git source takes a user and password, not a token; pass --auth-user USER \
             --auth-password-file FILE, or name the forge with --service github|forgejo|gitlab|…",
        )),
        (S::Onedev, true) => Err(usage(
            "Forgejo asks OneDev with a user and password, and would leave a token out; pass \
             --auth-user USER --auth-password-file FILE instead",
        )),
        // The importer turns itself into one for private issues when it has a token.
        (S::Pagure, true) if args.items.pull_requests => Err(usage(
            "with a token, Forgejo imports only the private issues of a Pagure project, and none \
             of its pull requests; drop --pull-requests or the token",
        )),
        (S::Pagure, false) if user && args.items.metadata() => Err(usage(
            "Forgejo does not sign in to Pagure's API with a user and password: drop --auth-user \
             for a public project's items, or give a token with --auth-token-file for its private \
             issues",
        )),
        (S::Bitbucketdc, false) if user && args.items.metadata() => Err(usage(
            "Forgejo signs in to Bitbucket's API with a token only, so --pull-requests needs \
             --auth-token-file FILE or --with-token; --auth-user beside it names the user for the \
             git clone",
        )),
        // The clone signs in as this user, with the token for a password.
        (S::Bitbucketdc, true) => Ok(()),
        (_, true) if user => Err(usage(
            "Forgejo signs in to the source with a token or with a user and password, not with \
             both; drop --auth-user or the token",
        )),
        _ => Ok(()),
    }
}

/// What a token does for this service that its flag does not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenMeans {
    /// Issues are left out, which shows nowhere in the result.
    PrivateIssuesOnly,
    /// The user given beside it is for the clone alone.
    UserForTheClone,
}

impl TokenMeans {
    /// For what [`check_auth`] has let through.
    fn of(args: &Args) -> Option<Self> {
        match args.service {
            _ if !args.auth.token() => None,
            MigrateRepoOptionsService::Pagure if args.items.issues => Some(Self::PrivateIssuesOnly),
            MigrateRepoOptionsService::Bitbucketdc if args.auth.auth_user.is_some() => {
                Some(Self::UserForTheClone)
            }
            _ => None,
        }
    }

    fn say(self, rt: &Runtime) {
        match self {
            Self::PrivateIssuesOnly => support::warn(
                "warning: with a token, Forgejo imports only the private issues of a Pagure \
                 project; import the public ones without it.",
            ),
            Self::UserForTheClone => support::note(
                rt.term(),
                "note: --auth-user signs in to the git clone only; Bitbucket's API gets the \
                 token alone.",
            ),
        }
    }
}

/// The name the source's address gives the new repository.
fn name_in(url: &CloneUrl) -> Result<&str> {
    match (url.repo_name(), url.last_segment()) {
        (Some(name), _) => Ok(name),
        (None, Some(segment)) => Err(usage(format!(
            "{segment} is not a name Forgejo takes for a repository (letters, digits, `-`, `_` \
             and `.`, at most 100 bytes, not ending .git, .wiki, .rss or .atom); name the new \
             repository as the argument after the address, OWNER/NAME or a bare NAME"
        ))),
        (None, None) => Err(usage(format!(
            "{url} has no last path segment to name the repository by; name the new repository \
             as the argument after the address, OWNER/NAME or a bare NAME"
        ))),
    }
}

/// Where `args` says to import to, on the instance the command talks to.
async fn target(rt: &Runtime, api: &forgejo_client::Api, args: &Args) -> Result<Target> {
    if args.name.as_ref().is_none_or(|name| name.host().is_none()) {
        rt.repository_host()?;
    }
    match &args.name {
        Some(arg) if arg.owner().is_some() => {
            Ok(Target::from(&arg.complete(rt.host_of(arg)?, api, DefaultOwner::Me).await?))
        }
        Some(arg) => Ok(Target { owner: None, name: arg.name().to_owned() }),
        None => Ok(Target { owner: None, name: name_in(&args.url)?.to_owned() }),
    }
}

/// Read the source credential: a file (or `-`), else a hidden prompt, else a pipe. Under a dry
/// run of the import, nothing is read and the mask stands in for it.
pub(crate) fn source_auth(rt: &Runtime, auth: &AuthArgs) -> Result<SourceAuth> {
    let may_prompt = support::can_prompt(rt);
    if let Some(user) = auth.auth_user.as_ref().filter(|_| !auth.token()) {
        let given = auth.auth_password_file.as_ref().map(|file| SecretSource::File {
            flag: "--auth-password-file",
            file,
            shape: Shape::FirstLine,
        });
        let prompt = format!("Password for {user} on the source");
        let password = interact::read_secret(
            given,
            &SecretAsk {
                may_prompt,
                needed: Needed::Flag("--auth-password-file"),
                prompt: &prompt,
                missing: "no password for --auth-user: pipe it in, or pass \
                          --auth-password-file <file|->",
                piped: Shape::FirstLine,
                ask: Ask::Once,
                in_dry_run: InDryRun::Mask,
            },
        )?;
        return Ok(SourceAuth::Password { user: user.clone(), password });
    }
    let given = auth.auth_token_file.as_ref().map(|file| SecretSource::File {
        flag: "--auth-token-file",
        file,
        shape: Shape::TrimNewline,
    });
    if !auth.token() {
        return Ok(SourceAuth::None);
    }
    let token = interact::read_secret(
        given,
        &SecretAsk {
            may_prompt,
            needed: Needed::Flag("--auth-token-file"),
            prompt: "Source API token",
            missing: "no token for --with-token: pipe it in, or pass --auth-token-file <file|->",
            piped: Shape::TrimNewline,
            ask: Ask::Once,
            in_dry_run: InDryRun::Mask,
        },
    )?;
    Ok(SourceAuth::Token { token, user: auth.auth_user.clone() })
}

/// Everything the body carries besides where it lands and its visibility.
pub(crate) struct MigrateOpts<'a> {
    pub service: &'a MigrateRepoOptionsService,
    pub description: Option<&'a str>,
    pub mirror: bool,
    pub interval: Option<MirrorInterval>,
    pub items: Items,
    pub lfs: bool,
    pub lfs_endpoint: Option<&'a CloneUrl>,
    pub auth: &'a SourceAuth,
}

/// `POST /repos/migrate`'s body, shared with `repo create --mirror-from`. A switch that is off
/// is left out rather than sent as `false`, so the body says only what was asked for.
///
/// `--wiki` is left out for a plain git source: Forgejo copies its wiki whatever the body says,
/// and reads the switch only to turn the new repository's releases off.
pub(crate) fn body(
    target: &Target,
    url: &CloneUrl,
    private: bool,
    opts: &MigrateOpts<'_>,
) -> MigrateRepoOptions {
    let on = |b: bool| b.then_some(true);
    let plain = *opts.service == MigrateRepoOptionsService::Git;
    let (auth_username, auth_password, auth_token) = match opts.auth {
        SourceAuth::None => (None, None, None),
        SourceAuth::Password { user, password } => {
            (Some(user.clone()), Some(password.clone()), None)
        }
        SourceAuth::Token { token, user } => (user.clone(), None, Some(token.clone())),
    };
    MigrateRepoOptions {
        clone_addr: url.as_str().to_owned(),
        repo_name: target.name.clone(),
        repo_owner: target.owner.clone(),
        service: Some(opts.service.clone()),
        description: opts.description.map(str::to_owned),
        private: Some(private),
        mirror: on(opts.mirror),
        mirror_interval: opts.interval.map(MirrorInterval::as_go),
        wiki: on(opts.items.wiki && !plain),
        issues: on(opts.items.issues),
        labels: on(opts.items.labels),
        milestones: on(opts.items.milestones),
        pull_requests: on(opts.items.pull_requests),
        releases: on(opts.items.releases),
        lfs: on(opts.lfs),
        lfs_endpoint: opts.lfs_endpoint.map(|u| u.as_str().to_owned()),
        auth_username,
        auth_password,
        auth_token,
        ..MigrateRepoOptions::default()
    }
}

/// `POST /repos/migrate`, its failure explained.
pub(crate) async fn post(
    api: &forgejo_client::Api,
    body: &MigrateRepoOptions,
) -> Result<Repository> {
    let target = Target { owner: body.repo_owner.clone(), name: body.repo_name.clone() };
    // Asked first, because afterwards nothing tells what this import left from what was there.
    let before = Before::of(api, &target).await;
    match api.repo().migrate(body).await {
        Ok(repo) => Ok(repo),
        Err(e) => Err(explain(api, e, &target, &body.clone_addr, before).await),
    }
}

/// `--lfs-endpoint`: an http(s) address (LFS has no `git://` transport) with no credentials in it,
/// which the source's `--auth-*` flags do not cover.
fn lfs_endpoint(s: &str) -> std::result::Result<CloneUrl, crate::args::Refusal> {
    let is_http = s.trim().split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    });
    if !is_http {
        return Err(crate::args::Refusal::new(format!(
            "LFS is served over http or https, so --lfs-endpoint is written https://host/path, \
             not {}",
            forgejo_core::http::redact::url(s.trim())
        )));
    }
    CloneUrl::parse_or(s, || {
        "--lfs-endpoint's address carries credentials, which Forgejo would store with it; drop them \
         (an LFS server that needs its own credentials cannot be given them here)"
            .to_owned()
    })
}

/// What a failed import comes to, which the server's answer does not say.
///
/// Forgejo makes the new repository before it clones, and leaves it there when the clone or a
/// later step fails: its handler deletes it only while it still holds it, and the failed import
/// has already replaced it with nothing. So an answer that may be such a failure is followed by a
/// look for what was left. Any failure that may have come after the request arrived (the
/// connection lost, a proxy that would wait no longer) says nothing of an import that goes on
/// without it. Decided by the error's kind, never its wording.
///
/// What is found there is the import's own (`before` is [`Before::Absent`]), or one an earlier
/// request started, which may have finished or be running: the repository's origin proves the
/// address and no more. Deleting it is named only for one that holds nothing yet, which `empty`
/// alone does not say: a source without commits can have issues and a wiki.
async fn explain(
    api: &forgejo_client::Api,
    e: Error,
    target: &Target,
    from: &str,
    before: Before,
) -> Error {
    if forgejo_core::dry_run::withheld(&e) {
        return e;
    }
    let own = matches!(e.kind(), ErrorKind::ServerError { status: 500, .. });
    let taken = matches!(e.kind(), ErrorKind::Conflict { .. });
    if !own && !taken && !matches!(e.kind(), ErrorKind::Validation { .. }) {
        if !e.may_have_arrived() {
            return e;
        }
        let view = support::command("repo view").operand(&target.to_string());
        return e.with_arrival(format!(
            "Forgejo imports while the request waits, so the import may be running still, or be \
             done: look with `{view}` before importing again, which fails while {target} is there"
        ));
    }
    // A refusal that comes before anything is made says nothing of a repository already there.
    let there = match before {
        Before::Absent => imported_from(api, target, from).await,
        Before::Unknown if taken => imported_from(api, target, from).await,
        Before::Unknown => None,
    };
    let mut said = Vec::new();
    if own || (there.is_some() && !taken) {
        said.push(
            "Forgejo clones the address itself, so it must be reachable from the server".into(),
        );
    }
    let plain_text = ["http://", "git://"].iter().any(|scheme| {
        from.get(..scheme.len()).is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    });
    // Refused before the repository is made.
    if own && there.is_none() && plain_text {
        said.push(
            "An instance may refuse http:// and git:// addresses ([migrations] \
             ALLOW_UNENCRYPTED): use https:// where the source has it"
                .into(),
        );
    }
    if let Some((slug, repo)) = there {
        let view = support::command("repo view").operand(&slug.to_string());
        said.push(if !repo.empty {
            match taken {
                true => format!(
                    "An import from this address is there as {slug}, and may be complete or still \
                     running: look at it with `{view}`"
                ),
                false => format!(
                    "The import left {slug} there, and what it copied may be incomplete: look at \
                     it with `{view}`"
                ),
            }
        } else if repo.holds_nothing(api, &slug).await {
            let delete = support::command("repo delete").operand(&slug.to_string());
            format!(
                "An import from this address is there as {slug}, with nothing in it: no commits, \
                 issues, pull requests, releases or wiki. It failed, is still running, or found \
                 nothing to copy. Look again later with `{view}`. Once it is known to have \
                 failed, `{delete}` frees the name; deleting does not stop an import that is \
                 still running"
            )
        } else {
            format!(
                "An import from this address is there as {slug}, without commits: it failed, is \
                 still running, or its source has none. It may hold issues, pull requests, \
                 releases or a wiki all the same: look at it with `{view}`"
            )
        });
    }
    if said.is_empty() { e } else { e.with_hint(said.join(". ")) }
}

/// What was at an import's target before it was asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Before {
    /// The server said that nothing is there, or nothing you can see.
    Absent,
    /// Something was there, or it could not be asked.
    Unknown,
}

impl Before {
    async fn of(api: &forgejo_client::Api, target: &Target) -> Self {
        let Some(slug) = slug_of(api, target).await else { return Self::Unknown };
        match read::<serde_json::Value>(api, &slug).await {
            Ok(None) => Self::Absent,
            Err(e)
                if matches!(
                    e.not_found(),
                    Some(NotFound::Object | NotFound::Unprobed | NotFound::Repository)
                ) =>
            {
                Self::Absent
            }
            _ => Self::Unknown,
        }
    }
}

/// `target` with its owner, who is you when none was named. `None` when that cannot be asked.
async fn slug_of(api: &forgejo_client::Api, target: &Target) -> Option<RepoSlug> {
    let owner = match &target.owner {
        Some(owner) => owner.clone(),
        None => crate::args::user::me(api).await.ok()?,
    };
    Some(RepoSlug::new(owner, target.name.clone()))
}

/// The repository at `target` when an import from `from` made it: one of another origin is not
/// this address's. Nothing is said when it cannot be read.
async fn imported_from(
    api: &forgejo_client::Api,
    target: &Target,
    from: &str,
) -> Option<(RepoSlug, Imported)> {
    let slug = slug_of(api, target).await?;
    let repo: Imported = read(api, &slug).await.ok()??;
    (repo.original_url == from).then_some((slug, repo))
}

/// The repository called `slug`, or `None` when the name is free: Forgejo answers the old name of
/// a renamed repository with that repository, and lets the name be taken.
async fn read<T: serde::de::DeserializeOwned>(
    api: &forgejo_client::Api,
    slug: &RepoSlug,
) -> Result<Option<T>> {
    let path = format!("/repos/{}/{}", seg(&slug.owner)?, seg(&slug.name)?);
    let answer = api.client().value(Request::get(path).scope("read:repository")).await?;
    let called = answer.get("full_name").and_then(|name| name.as_str());
    if called.is_some_and(|called| !same_name_ci(called, &slug.to_string())) {
        return Ok(None);
    }
    Ok(serde_json::from_value(answer).ok())
}

/// What the answer for a repository says of an import into it.
#[derive(serde::Deserialize)]
struct Imported {
    #[serde(default)]
    original_url: String,
    /// No commits, which is all it means.
    #[serde(default)]
    empty: bool,
    #[serde(default)]
    mirror: bool,
    #[serde(default)]
    has_issues: bool,
    #[serde(default)]
    has_pull_requests: bool,
    #[serde(default)]
    has_releases: bool,
    /// Absent where the server is too old to say.
    has_wiki_contents: Option<bool>,
}

impl Imported {
    /// Whether nothing at all is in it, as far as the server tells. `false` when something is, and
    /// when it cannot be told: a unit that is off answers for nothing it still holds. A mirror's
    /// pull requests are off from the start, and without commits it can have none.
    async fn holds_nothing(&self, api: &forgejo_client::Api, slug: &RepoSlug) -> bool {
        let told = self.has_issues && self.has_releases && (self.has_pull_requests || self.mirror);
        if !self.empty || !told || self.has_wiki_contents != Some(false) {
            return false;
        }
        let issues = IssueListIssuesQuery {
            state: Some("all".to_owned()),
            limit: Some(1),
            ..IssueListIssuesQuery::default()
        };
        // With no type named, both issues and pull requests.
        let issues = api.issue().list_issues(&slug.owner, &slug.name, &issues);
        let releases = RepoListReleasesQuery { limit: Some(1), ..RepoListReleasesQuery::default() };
        let releases = api.repo().list_releases(&slug.owner, &slug.name, &releases);
        none_in(issues).await && none_in(releases).await
    }
}

/// Whether the server answered that `items` is empty.
async fn none_in<T>(items: ItemStream<T>) -> bool {
    items.take(1).try_collect::<Vec<_>>().await.is_ok_and(|found| found.is_empty())
}

/// Import `args.url`.
pub async fn run(rt: &Runtime, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    // Before anything is asked: a name on another instance is refused here.
    let target = target(rt, &api, args).await?;
    if let Some(means) = TokenMeans::of(args) {
        means.say(rt);
    }
    let private = super::create::visibility(rt, args.public, args.private)?;
    let auth = source_auth(rt, &args.auth)?;
    let opts = MigrateOpts {
        service: &args.service,
        description: args.description.as_deref(),
        mirror: args.mirror,
        interval: args.mirror_interval,
        items: args.items,
        lfs: args.lfs,
        lfs_endpoint: args.lfs_endpoint.as_ref(),
        auth: &auth,
    };
    let repo = post(&api, &body(&target, &args.url, private, &opts)).await?;
    support::note(rt.term(), &imported(&args.url, &repo.full_name, args));
    if let Some(off) = switched_off(args) {
        let on = support::command("repo edit").operand(&repo.full_name);
        // Said to a script as well: nothing in the result shows it.
        support::warn(&format!(
            "Forgejo switched {off} off in it, which were not copied; `{}` turns them on.",
            on.flag(if off == "releases" { "--enable-releases" } else { "--enable-wiki" })
        ));
    }
    let mut steps = Steps::default();
    steps.done(format!("{} was imported ({})", repo.full_name, repo.html_url));
    let ended = steps.finish(super::applied::forced_private(private, &repo).into_iter().collect());
    support::print_and_end(ended, || super::create::report(emit, &repo))
}

/// The part of the new repository Forgejo switches off because only the other one was copied: of
/// releases and the wiki, it turns on what it copied and off what it did not, once either was.
fn switched_off(args: &Args) -> Option<&'static str> {
    let plain = args.service == MigrateRepoOptionsService::Git;
    match (args.items.wiki && !plain, args.items.releases) {
        (true, false) => Some("releases"),
        (false, true) => Some("wiki pages"),
        (true, true) | (false, false) => None,
    }
}

/// The human note: what was imported where, and how a mirror keeps up.
fn imported(url: &CloneUrl, full_name: &str, args: &Args) -> String {
    let mirror = match (args.mirror, &args.mirror_interval) {
        (false, _) => String::new(),
        (true, None) => " (pull mirror)".to_owned(),
        (true, Some(i)) if i.is_never() => " (pull mirror, synced manually)".to_owned(),
        (true, Some(i)) => format!(" (pull mirror, every {i})"),
    };
    format!("Imported {url} into {full_name}{mirror}")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use super::*;
    use crate::cmd::support::testing as t;

    const ME: &str = r#"{"id":1,"login":"me"}"#;
    const NEW: &str = r#"{"id":2,"name":"b","full_name":"o/b","owner":{"login":"o"},"private":true,"mirror":false,"html_url":"https://forge.test/o/b","clone_url":"https://forge.test/o/b.git"}"#;

    #[derive(clap::Parser)]
    struct Harness {
        #[command(flatten)]
        args: Args,
    }

    fn parse(words: &[&str]) -> std::result::Result<Args, clap::Error> {
        let mut argv = vec!["fjo"];
        argv.extend(words);
        <Harness as clap::Parser>::try_parse_from(argv).map(|h| h.args)
    }

    /// A server that imports anything, as private as asked.
    fn fake() -> Arc<forgejo_core::http::FakeTransport> {
        Arc::new(t::on_fn(t::transport(), "POST", "/api/v1/repos/migrate", |call| {
            let body = call.body.as_deref().unwrap();
            let asked: serde_json::Value = serde_json::from_slice(body).unwrap();
            let mut made: serde_json::Value = serde_json::from_str(NEW).unwrap();
            made["private"] = asked["private"].clone();
            Canned::json(201, made.to_string())
        }))
    }

    /// The body `fjo repo migrate <argv>` sends, and what it printed.
    fn sent(argv: &[&str]) -> (serde_json::Value, String) {
        let fake = fake();
        let mut words = vec!["repo", "migrate"];
        words.extend(argv);
        let (result, out) = t::run_captured(&words, Arc::clone(&fake), t::checkout);
        result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        (t::body(&fake, "POST", "/api/v1/repos/migrate"), out)
    }

    /// The command line refused, with how many requests it made first.
    fn refused(argv: &[&str]) -> (forgejo_core::Error, usize) {
        let fake = fake();
        let mut words = vec!["repo", "migrate"];
        words.extend(argv);
        let (result, _) = t::run_captured(&words, Arc::clone(&fake), t::checkout);
        (result.expect_err("refused"), t::requests(&fake).len())
    }

    #[test]
    fn a_git_import_sends_the_url_name_and_visibility() {
        let (body, out) = sent(&["https://example.com/a/b.git", "o/b", "--private"]);
        assert_eq!(
            body,
            serde_json::json!({
                "clone_addr": "https://example.com/a/b.git",
                "repo_name": "b",
                "repo_owner": "o",
                "service": "git",
                "private": true,
            })
        );
        assert_eq!(out, "https://forge.test/o/b\n");
    }

    #[test]
    fn service_and_items_reach_the_body() {
        let (body, _) = sent(&[
            "https://github.com/a/b",
            "--service",
            "github",
            "--issues",
            "--labels",
            "--milestones",
            "--pull-requests",
            "--releases",
            "--wiki",
            "--lfs",
            "--lfs-endpoint",
            "https://lfs.example.com/a/b",
            "--description",
            "copied",
            "--public",
        ]);
        assert_eq!(body["service"], "github");
        for item in ["issues", "labels", "milestones", "pull_requests", "releases", "wiki", "lfs"] {
            assert_eq!(body[item], true, "{item}: {body}");
        }
        assert_eq!(body["lfs_endpoint"], "https://lfs.example.com/a/b");
        assert_eq!(body["description"], "copied");
        assert_eq!(body["private"], false);
        assert!(body.get("repo_owner").is_none(), "a bare name lands in your account: {body}");
        assert_eq!(body["repo_name"], "b");
    }

    #[test]
    fn a_mirror_carries_its_interval_in_gos_form() {
        let (body, _) = sent(&[
            "https://example.com/a/b.git",
            "--mirror",
            "--mirror-interval",
            "8h",
            "--private",
        ]);
        assert_eq!(body["mirror"], true);
        assert_eq!(body["mirror_interval"], "8h0m0s");
    }

    /// Bug this prevents: a mirror or plain-git import accepting metadata switches it cannot
    /// honour, and producing a repository without the issues the user asked for.
    #[test]
    fn mirror_with_metadata_is_refused_before_any_request() {
        let (e, calls) =
            refused(&["https://example.com/a/b.git", "--mirror", "--issues", "--private"]);
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("a mirror copies git data only"), "{e}");
        assert_eq!(calls, 0);
    }

    #[test]
    fn git_service_with_metadata_is_refused() {
        let (e, calls) = refused(&["https://example.com/a/b.git", "--releases", "--private"]);
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("plain git has no issues"), "{e}");
        assert_eq!(calls, 0);
        // The wiki is git data, which a plain git source brings by itself: Forgejo would read the
        // switch only to turn releases off.
        let (body, _) = sent(&["https://example.com/a/b.git", "--wiki", "--private"]);
        assert!(body.get("wiki").is_none(), "{body}");
    }

    /// Bug this prevents: an item the forge's importer cannot bring accepted, and the import
    /// reported as done without it. What each brings is written out here from its downloader.
    #[test]
    fn an_item_the_services_importer_cannot_bring_is_refused() {
        const ALL: [&str; 5] =
            ["--issues", "--labels", "--milestones", "--pull-requests", "--releases"];
        let table = [
            ("github", &ALL[..]),
            ("gitea", &ALL),
            ("forgejo", &ALL),
            ("gitlab", &ALL),
            ("gitbucket", &ALL),
            ("onedev", &ALL[..4]),
            ("pagure", &ALL[..4]),
            ("gogs", &ALL[..3]),
            ("bitbucketdc", &ALL[3..4]),
        ];
        // `git` and `codebase` are refused on their own grounds.
        assert_eq!(table.len() + 2, MigrateRepoOptionsService::KNOWN.len(), "a new service");
        for (service, brings) in table {
            for item in ALL {
                let argv = ["https://h/a/b", "--private", "--service", service, item];
                if brings.contains(&item) {
                    let field = item.trim_start_matches("--").replace('-', "_");
                    assert_eq!(sent(&argv).0[field], true, "{argv:?}");
                } else {
                    let (e, calls) = refused(&argv);
                    assert_eq!((e.exit_code(), calls), (2, 0), "{argv:?}: {e}");
                    let said = e.to_string();
                    assert!(said.contains(&format!("{service} has no {item},")), "{said}");
                    assert!(said.ends_with(&brings.join(", ")), "{said}");
                }
            }
        }
        // All that is missing at once, and the wiki, which is not the importer's to bring.
        let gogs = ["https://h/a/b", "--private", "--service", "gogs"];
        let (e, _) = refused(&[&gogs[..], &["--releases", "--pull-requests"]].concat());
        assert!(e.to_string().contains("--pull-requests or --releases"), "{e}");
        assert_eq!(sent(&[&gogs[..], &["--wiki"]].concat()).0["wiki"], true);
    }

    /// Forgejo's list of services has one it cannot import from, and takes it for plain git.
    #[test]
    fn a_service_without_an_importer_is_refused() {
        let (e, calls) = refused(&["https://h/a/b", "--service", "codebase", "--private"]);
        assert_eq!((e.exit_code(), calls), (2, 0), "{e}");
        assert!(e.to_string().contains("--service git"), "{e}");
    }

    /// What Forgejo switches off is what was not copied, once the other one was.
    #[test]
    fn what_forgejo_switches_off_is_known() {
        for (flags, off) in [
            (&["--service", "github", "--wiki"][..], Some("releases")),
            (&["--service", "github", "--releases"], Some("wiki pages")),
            (&["--service", "github", "--releases", "--wiki"], None),
            (&["--service", "github", "--issues"], None),
            (&["--wiki"], None),
        ] {
            let args = parse(&[&["https://h/a/b"], flags].concat()).unwrap();
            assert_eq!(switched_off(&args), off, "{flags:?}");
        }
    }

    /// Bug this prevents: releases or a wiki missing from the new repository without a word, off a
    /// terminal too.
    #[test]
    fn what_forgejo_switched_off_is_warned_of_with_the_command_that_turns_it_on() {
        for (items, warning) in [
            (&["--wiki"][..], Some(("switched releases off", "--enable-releases"))),
            (&["--releases"], Some(("switched wiki pages off", "--enable-wiki"))),
            (&["--releases", "--wiki"], None),
        ] {
            let import = ["repo", "migrate", "https://h/a/b", "o/b", "--private"];
            let argv = [&import[..], &["--service", "github"], items].concat();
            let said = t::run_both(&argv, &fake(), t::checkout);
            said.result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert_eq!(said.out, "https://forge.test/o/b\n");
            let Some((off, on)) = warning else {
                assert_eq!(said.err, "", "{argv:?}");
                continue;
            };
            let fix = format!("`fjo repo edit o/b --host forge.test {on}`");
            assert!(said.err.contains(off) && said.err.contains(&fix), "{argv:?}: {}", said.err);
        }
    }

    /// Bug this prevents: exit 0 for a repository that was to be public, on an instance that
    /// makes every new one private.
    #[test]
    fn a_repository_the_instance_made_private_is_an_error() {
        let fake = t::on(t::transport(), "GET", "/api/v1/user", Canned::json(200, ME));
        let fake = t::on(fake, "POST", "/api/v1/repos/migrate", Canned::json(201, NEW));
        let fake = t::on(fake, "POST", "/api/v1/user/repos", Canned::json(201, NEW));
        let fake = Arc::new(fake);
        for argv in [
            &["migrate", "https://h/a/b"][..],
            &["create", "b", "--mirror-from", "https://h/a/b"],
            &["create", "b"],
        ] {
            let run = |visibility| {
                let argv = [&["repo"], argv, &[visibility]].concat();
                t::run_captured(&argv, Arc::clone(&fake), t::checkout).0
            };
            let e = run("--public").expect_err("it is private");
            assert_eq!(e.exit_code(), 1, "{argv:?}: {e}");
            let ErrorKind::PartlyDone { what, failed, .. } = e.kind() else { panic!("{e:?}") };
            assert!(what.contains("https://forge.test/o/b"), "{what}");
            assert_eq!(failed[0].0, "make it public");
            assert!(failed[0].1.reason.contains("FORCE_PRIVATE"), "{failed:?}");
            run("--private").unwrap_or_else(|e| panic!("{argv:?}: {e}"));
        }
    }

    #[test]
    fn lfs_endpoint_needs_lfs() {
        assert!(parse(&["https://h/a/b", "--lfs-endpoint", "https://h/lfs"]).is_err());
        assert!(parse(&["https://h/a/b", "--lfs", "--lfs-endpoint", "https://h/lfs"]).is_ok());
    }

    /// The LFS endpoint is its own address: http(s) only, and refused credentials are not
    /// pointed at the source's `--auth-*` flags, which do not reach it.
    #[test]
    fn the_lfs_endpoint_is_an_http_address_without_credentials() {
        let lfs = |endpoint: &str| {
            parse(&["https://h/a/b", "--lfs", "--lfs-endpoint", endpoint])
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        assert!(lfs("https://lfs.h/a/b").is_ok());
        assert!(lfs("git://h/a/b").unwrap_err().contains("http or https"));
        let said = lfs("lfs.h/a/b").unwrap_err();
        assert!(said.contains("http or https") && !said.contains("fjo raw"), "{said}");
        let said = lfs("https://u:p@lfs.h/a/b").unwrap_err();
        assert!(said.contains("--lfs-endpoint") && !said.contains("--auth-user"), "{said}");
        // Its refusal prints the address masked, whichever credential name the query uses.
        for endpoint in ["git://h/a/b?password=s3cret", "lfs.h/a/b?api_key=s3cret"] {
            // As the user reads it: clap's own frame, which quotes the raw value, is replaced by
            // the refusal (`Refusal::of_clap`) before anything is printed.
            let e = parse(&["https://h/a/b", "--lfs", "--lfs-endpoint", endpoint]).unwrap_err();
            let said = crate::args::Refusal::of_clap(&e).expect("a refusal").to_string();
            assert!(!said.contains("s3cret"), "{endpoint}: {said}");
        }
    }

    #[test]
    fn mirror_interval_needs_mirror() {
        assert!(parse(&["https://h/a/b", "--mirror-interval", "8h"]).is_err());
    }

    /// Bug this prevents: a credential typed into the address, stored by Forgejo with it.
    #[test]
    fn an_address_with_credentials_is_refused() {
        assert!(parse(&["https://me:pw@h/a/b"]).is_err());
    }

    #[test]
    fn a_token_file_is_read_and_sent_as_auth_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "s3cret\n").unwrap();
        let file = path.display().to_string();
        let (body, _) = sent(&[
            "https://h/a/b",
            "--private",
            "--service",
            "forgejo",
            "--auth-token-file",
            &file,
        ]);
        assert_eq!(body["auth_token"], "s3cret", "one trailing newline is not the token");
        assert!(body.get("auth_username").is_none());
    }

    /// A repository of origin `origin`, with or without anything in it.
    fn from(origin: &str, empty: bool) -> Option<serde_json::Value> {
        let repo = serde_json::json!({
            "id": 4, "full_name": "o/b", "original_url": origin, "empty": empty,
            "has_issues": true, "has_pull_requests": true, "has_releases": true,
            "has_wiki_contents": false,
        });
        Some(repo)
    }

    /// `repo` with `change` over it.
    fn but(
        repo: Option<serde_json::Value>,
        change: &serde_json::Value,
    ) -> Option<serde_json::Value> {
        let mut repo = repo?;
        repo.as_object_mut()?.extend(change.as_object()?.clone());
        Some(repo)
    }

    /// The error of an import of `address` the server answered with `reply`, as it is printed,
    /// with `before` and then `after` at its name.
    fn failed_with(
        address: &str,
        reply: Canned,
        before: Option<serde_json::Value>,
        after: Option<serde_json::Value>,
    ) -> String {
        failed_holding(address, reply, before, after, [t::one_page("[]"), t::one_page("[]")])
    }

    /// [`failed_with`], the repository holding these issues and releases.
    fn failed_holding(
        address: &str,
        reply: Canned,
        before: Option<serde_json::Value>,
        after: Option<serde_json::Value>,
        [issues, releases]: [Canned; 2],
    ) -> String {
        let posted = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&posted);
        let fake = t::on_fn(t::transport(), "POST", "/api/v1/repos/migrate", move |_| {
            posted.store(true, std::sync::atomic::Ordering::SeqCst);
            reply.clone()
        });
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/b", move |_| {
            let there =
                if seen.load(std::sync::atomic::Ordering::SeqCst) { &after } else { &before };
            match there {
                Some(repo) => Canned::json(200, repo.to_string()),
                None => Canned::json(404, r#"{"message":"not found"}"#),
            }
        });
        let fake = t::on(fake, "GET", "/api/v1/repos/o/b/issues", issues);
        let fake = t::on(fake, "GET", "/api/v1/repos/o/b/releases", releases);
        let argv = ["repo", "migrate", address, "o/b", "--private"];
        let (result, _) = t::run_captured(&argv, Arc::new(fake), t::checkout);
        let e = result.expect_err("refused");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        said.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    fn failed(address: &str, reply: Canned) -> String {
        failed_with(address, reply, None, None)
    }

    /// The explanation follows the error's kind: a server failure, a lost answer, or a refusal
    /// that happens to mention a clone.
    #[test]
    fn a_failed_import_says_what_may_have_become_of_it() {
        let said = |status, message: &str| {
            let body = serde_json::json!({ "message": message }).to_string();
            failed("https://h/a/b", Canned::json(status, body))
        };
        let own = said(500, "migration failed");
        assert!(own.contains("reachable from the server"), "{own}");
        assert!(!own.contains("running still"), "{own}");
        assert!(!own.contains("ALLOW_UNENCRYPTED"), "{own}");
        for lost in [failed("https://h/a/b", Canned::lost()), said(504, "timed out")] {
            assert!(lost.contains("running still"), "{lost}");
            assert!(lost.contains("fjo repo view o/b"), "{lost}");
        }
        for (status, message) in [
            (422, "cannot clone into an existing repository"),
            (409, "already exists"),
            (403, "migrations are disabled"),
        ] {
            let refused = said(status, message);
            assert!(refused.contains(message), "{refused}");
            assert!(!refused.contains("reachable from the server"), "{refused}");
            assert!(!refused.contains("running still"), "{refused}");
        }
    }

    const VIEW: &str = "`fjo repo view o/b --host forge.test`";
    const DELETE: &str = "`fjo repo delete o/b --host forge.test`";

    fn answer(status: u16) -> Canned {
        Canned::json(status, r#"{"message":"Migration failed: Clone: exit status 128"}"#)
    }

    /// Bug this prevents: the repository Forgejo leaves behind when a clone fails not mentioned,
    /// so that the corrected import is refused with 409.
    #[test]
    fn what_a_failed_import_left_is_named() {
        let here = "http://h/a/b";
        for status in [422, 500] {
            let left = failed_with(here, answer(status), None, from(here, true));
            assert!(left.contains(VIEW) && left.contains(DELETE), "{status}: {left}");
            assert!(left.contains("still running"), "deleting it is not safe yet: {left}");
            assert!(left.contains("reachable from the server"), "{status}: {left}");
            assert!(!left.contains("ALLOW_UNENCRYPTED"), "it was cloned from: {left}");
            // The git data arrived and a later step failed.
            let half = failed_with(here, answer(status), None, from(here, false));
            assert!(half.contains(VIEW) && half.contains("incomplete"), "{status}: {half}");
            assert!(!half.contains("repo delete"), "{status}: {half}");
            for origin in ["", "https://elsewhere.test/a/b"] {
                let other = failed_with(here, answer(status), None, from(origin, true));
                assert!(!other.contains("repo delete"), "{status} {origin}: {other}");
            }
        }
    }

    /// Bug this prevents: a finished import offered for deletion because it came from the same
    /// address. The answer to the first request can be lost while the import goes on, and the
    /// next one is then refused with 409.
    #[test]
    fn a_repository_that_was_there_already_is_not_offered_for_deletion() {
        let here = "https://h/a/b";
        let whole = || from(here, false);
        let taken = failed_with(here, answer(409), whole(), whole());
        assert!(taken.contains(VIEW), "{taken}");
        assert!(taken.contains("may be complete or still running"), "{taken}");
        assert!(!taken.contains("repo delete"), "{taken}");
        assert!(!taken.contains("reachable from the server"), "it was not asked: {taken}");

        let empty = failed_with(here, answer(409), from(here, true), from(here, true));
        assert!(empty.contains(VIEW) && empty.contains(DELETE), "{empty}");
        assert!(empty.contains("is still running"), "{empty}");
        assert!(!empty.contains("reachable from the server"), "{empty}");

        // A limit or a name is refused before anything is made, whatever is there.
        for (status, empty) in [(422, false), (422, true), (500, true)] {
            let there = || from(here, empty);
            let said = failed_with(here, answer(status), there(), there());
            assert!(!said.contains("repo delete") && !said.contains("repo view"), "{said}");
        }
    }

    /// Bug this prevents: a repository offered for deletion with the issues, releases or wiki that
    /// were imported into it, because `empty` says only that it has no commits.
    #[test]
    fn a_repository_without_commits_that_may_hold_more_is_not_offered_for_deletion() {
        let here = "https://h/a/b";
        let none = || t::one_page("[]");
        let one = || t::one_page(r#"[{"id":1,"number":1,"title":"t","tag_name":"v1"}]"#);
        let refused = || Canned::json(403, r#"{"message":"token does not have the scope"}"#);
        let as_is = serde_json::json!({});
        for (change, holds, deletes) in [
            (&as_is, [none(), none()], true),
            (&as_is, [one(), none()], false),
            (&as_is, [none(), one()], false),
            (&as_is, [refused(), none()], false),
            (&serde_json::json!({"has_wiki_contents": true}), [none(), none()], false),
            (&serde_json::json!({"has_wiki_contents": null}), [none(), none()], false),
            (&serde_json::json!({"has_issues": false}), [none(), none()], false),
            (&serde_json::json!({"has_releases": false}), [none(), none()], false),
            (&serde_json::json!({"has_pull_requests": false}), [none(), none()], false),
            // A mirror starts with pull requests off.
            (
                &serde_json::json!({"has_pull_requests": false, "mirror": true}),
                [none(), none()],
                true,
            ),
        ] {
            let there = || but(from(here, true), change);
            let said = failed_holding(here, answer(409), there(), there(), holds);
            assert!(said.contains(VIEW), "{change}: {said}");
            assert_eq!(said.contains("repo delete"), deletes, "{change}: {said}");
            assert_eq!(said.contains("without commits"), !deletes, "{change}: {said}");
        }
    }

    /// Bug this prevents: a repository that was renamed taken for one at its old name, where
    /// Forgejo still answers with it: what a failed import left was not mentioned, or the renamed
    /// one was offered for deletion under a name that is free.
    #[test]
    fn a_renamed_repository_is_not_the_one_at_its_old_name() {
        let here = "https://h/a/b";
        let renamed = || but(from(here, true), &serde_json::json!({"full_name": "o/elsewhere"}));
        let left = failed_with(here, answer(422), renamed(), from(here, true));
        assert!(left.contains(VIEW) && left.contains(DELETE), "the name was free: {left}");
        for status in [409, 422] {
            let said = failed_with(here, answer(status), renamed(), renamed());
            assert!(!said.contains("repo view") && !said.contains("repo delete"), "{said}");
        }
        // Another case is the same name.
        let cased = || but(from(here, false), &serde_json::json!({"full_name": "O/B"}));
        assert!(failed_with(here, answer(409), cased(), cased()).contains(VIEW));
    }

    /// `repo create --mirror-from` is the same import, with the same answer when it fails.
    #[test]
    fn a_mirror_that_was_there_already_is_not_offered_for_deletion() {
        let repo = from("https://h/a/b", false).unwrap().to_string();
        let fake = t::on(t::transport(), "POST", "/api/v1/repos/migrate", answer(409));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/b", Canned::json(200, repo));
        let argv = ["repo", "create", "o/b", "--private", "--mirror-from", "https://h/a/b"];
        let e = t::run_captured(&argv, Arc::new(fake), t::checkout).0.expect_err("refused");
        let said = e.ctx.hint.unwrap_or_default();
        assert!(said.contains(VIEW) && !said.contains("repo delete"), "{said}");
    }

    /// Bug this prevents: the password of `--auth-user` printed with Forgejo's refusal of an
    /// unencrypted source, which quotes the address it put the two into.
    #[test]
    fn a_refusal_that_quotes_the_credentials_is_masked() {
        let quoted = "Unknown error type (ErrInvalidCloneAddr): migration/cloning from \
                      'http://me:s3cret@h/a/b' is not allowed: unencrypted transfer protocols are \
                      disabled because the authenticity of the remote cannot be validated";
        let body = serde_json::json!({ "message": quoted }).to_string();
        let said = failed("http://h/a/b", Canned::json(500, body));
        assert!(!said.contains("s3cret"), "{said}");
        assert!(said.contains("ALLOW_UNENCRYPTED") && said.contains("https://"), "{said}");
    }

    /// Forgejo drops a token on a plain git clone, so it is refused before anything is read,
    /// pointing at the user and password a git source does take.
    #[test]
    fn a_token_for_a_plain_git_source_is_refused() {
        for auth in [&["--auth-token-file", "/nonexistent"][..], &["--with-token"]] {
            let mut argv = vec!["https://h/a/b", "--private"];
            argv.extend_from_slice(auth);
            let (e, requests) = refused(&argv);
            assert_eq!((e.exit_code(), requests), (2, 0), "{auth:?}: {e}");
            assert!(e.to_string().contains("--auth-user USER --auth-password-file FILE"), "{e}");
        }
    }

    #[test]
    fn a_password_file_is_read_up_to_its_first_line_and_sent_with_the_user() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pw");
        std::fs::write(&path, "hunter2\n").unwrap();
        let file = path.display().to_string();
        let (body, _) = sent(&[
            "https://h/a/b",
            "--private",
            "--auth-user",
            "me",
            "--auth-password-file",
            &file,
        ]);
        assert_eq!(body["auth_username"], "me");
        assert_eq!(body["auth_password"], "hunter2");
        assert!(body.get("auth_token").is_none());
    }

    /// Bug this prevents: a credential the source's importer drops, or never shows the API the
    /// items come from, taken and sent: the import fails as if it were wrong, or comes out short.
    #[test]
    fn a_credential_the_importer_would_not_use_is_refused() {
        let user = ["--auth-user", "me", "--auth-password-file", "/nonexistent"];
        let token = ["--auth-token-file", "/nonexistent"];
        for (service, auth, item, says) in [
            ("onedev", &token[..], &[][..], "--auth-user USER --auth-password-file FILE"),
            ("pagure", &token, &["--pull-requests"], "drop --pull-requests or the token"),
            ("pagure", &user, &["--issues"], "--auth-token-file"),
            ("bitbucketdc", &user, &["--pull-requests"], "--auth-token-file FILE or --with-token"),
        ] {
            let argv = [&["https://h/a/b", "--private", "--service", service], auth, item].concat();
            let (e, calls) = refused(&argv);
            assert_eq!((e.exit_code(), calls), (2, 0), "{argv:?}: {e}");
            assert!(e.to_string().contains(says), "{argv:?}: {e}");
        }
    }

    /// What a token does for Pagure and Bitbucket that `--auth-token-file` does not say: which
    /// issues come, and where a user beside it goes.
    #[test]
    fn a_token_for_pagure_or_bitbucket_says_what_it_does() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, "s3cret\n").unwrap();
        let file = path.display().to_string();
        let run = |argv: &[&str]| {
            let fake = fake();
            let words = ["repo", "migrate", "https://h/a/b", "--private", "--auth-token-file"];
            let said = t::run_both(&[&words[..], &[&file], argv].concat(), &fake, t::checkout);
            said.result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            (t::body(&fake, "POST", "/api/v1/repos/migrate"), said.err)
        };
        let (_, err) = run(&["--service", "pagure", "--issues"]);
        assert!(err.contains("only the private issues of a Pagure project"), "{err}");
        assert_eq!(run(&["--service", "pagure", "--labels"]).1, "");

        let user = ["--service", "bitbucketdc", "--auth-user", "me", "--pull-requests"];
        let (body, err) = run(&user);
        assert_eq!((&body["auth_username"], &body["auth_token"]), (&"me".into(), &"s3cret".into()));
        assert!(body.get("auth_password").is_none(), "none is asked for: {body}");
        assert_eq!(err, "", "advice for a terminal only");
        let means = |argv: &[&str]| {
            let args = parse(&[&["https://h/a/b", "--with-token"], argv].concat()).unwrap();
            TokenMeans::of(&args)
        };
        assert_eq!(means(&user), Some(TokenMeans::UserForTheClone));
        assert_eq!(means(&["--service", "bitbucketdc"]), None);
    }

    /// Stdin carries one secret, so the two file flags can never both be `-`: a password belongs
    /// to `--auth-user`, which a token conflicts with.
    #[test]
    fn with_token_and_auth_user_conflict() {
        for service in ["github", "gitea", "forgejo", "gitlab", "gitbucket", "gogs", "pagure"] {
            let argv = ["https://h/a/b", "--service", service, "--with-token", "--auth-user", "me"];
            let (e, calls) = refused(&argv);
            assert_eq!((e.exit_code(), calls), (2, 0), "{service}: {e}");
            assert!(e.to_string().contains("drop --auth-user or the token"), "{service}: {e}");
        }
        assert!(
            parse(&[
                "https://h/a/b",
                "--auth-user",
                "me",
                "--auth-password-file",
                "-",
                "--auth-token-file",
                "-"
            ])
            .is_err()
        );
        assert!(parse(&["https://h/a/b", "--with-token", "--auth-token-file", "t"]).is_err());
        assert!(parse(&["https://h/a/b", "--auth-password-file", "p"]).is_err(), "needs a user");
        for token in [&["--with-token"][..], &["--auth-token-file", "t"]] {
            let words = [&["https://h/a/b", "--auth-password-file", "p"], token].concat();
            assert!(parse(&words).is_err(), "{words:?}: the password would be ignored");
        }
    }

    #[test]
    fn the_name_defaults_to_the_urls_last_segment() {
        let name = |argv: &[&str]| {
            let (body, _) = sent(&[argv, &["--private"]].concat());
            (body["repo_owner"].clone(), body["repo_name"].clone())
        };
        assert_eq!(name(&["https://h/o/proj.git"]), (serde_json::Value::Null, "proj".into()));
        assert_eq!(name(&["https://h/o/proj.git", "p2"]), (serde_json::Value::Null, "p2".into()));
        assert_eq!(name(&["https://h/o/proj.git", "acme/p2"]), ("acme".into(), "p2".into()));
        let here = "https://forge.test/acme/p2";
        assert_eq!(name(&["https://h/o/proj.git", here]), ("acme".into(), "p2".into()));
        let (e, calls) = refused(&["https://h", "--private"]);
        assert_eq!(calls, 0);
        assert!(e.to_string().contains("name the new repository"), "{e}");
        // A last segment Forgejo refuses as a name is refused here, asking for one.
        for (address, segment) in [
            ("https://h/team/lib%40v2.git", "lib%40v2"),
            ("https://h/o/proj.wiki.git", "proj.wiki"),
        ] {
            let (e, calls) = refused(&[address, "--private"]);
            assert_eq!((e.exit_code(), calls), (2, 0), "{e}");
            let said = e.to_string();
            assert!(said.contains(&format!("{segment} is not a name Forgejo takes")), "{said}");
            assert!(said.contains("NAME"), "{said}");
        }
    }

    /// Bug this prevents: an import into the instance the command talks to when another one was
    /// named, or a typo Forgejo would turn into a strange repository name. Refused before the
    /// password is asked for.
    #[test]
    fn a_target_that_is_not_one_here_is_refused_before_anything_is_asked() {
        for bad in ["acme/", "/p", " ", "acme//p"] {
            assert!(parse(&["https://h/o/p", bad]).is_err(), "{bad:?}");
        }
        for there in ["https://other.test/acme/p", "other.test/acme/p"] {
            let (e, calls) = refused(&["https://h/o/p", there, "--auth-user", "me"]);
            assert_eq!((e.exit_code(), calls), (2, 0), "{e}");
            assert!(e.to_string().contains("--host other.test"), "{e}");
        }
    }

    /// Bug this prevents: a source credential in a dry run's report, or in what `--debug` prints
    /// of the request.
    #[test]
    fn a_dry_run_reads_no_credential_and_shows_a_mask() {
        for auth in [
            &["--auth-user", "me", "--auth-password-file", "/nonexistent"][..],
            &["--service", "github", "--auth-token-file", "/nonexistent"],
        ] {
            let argv =
                [&["repo", "migrate", "https://h/a/b", "o/b", "--private", "--dry-run"], auth];
            let (result, _) = t::run_captured(&argv.concat(), fake(), t::checkout);
            let e = result.expect_err("withheld");
            assert!(forgejo_core::dry_run::withheld(&e), "{e}");
        }
        let sent = serde_json::json!({
            "auth_username": "me", "auth_password": "s3cret", "auth_token": "t0ken",
        });
        for (key, value) in sent.as_object().unwrap() {
            let shown = forgejo_core::http::redact::is_sensitive_body_key(key, value.as_str());
            assert_eq!(shown, key != "auth_username", "{key}");
        }
    }

    #[test]
    fn the_source_credential_never_shows_in_debug() {
        let auth = SourceAuth::Password { user: "me".to_owned(), password: "hunter2".to_owned() };
        assert!(!format!("{auth:?}").contains("hunter2"));
        let auth = SourceAuth::Token { token: "t0k".to_owned(), user: Some("me".to_owned()) };
        assert!(!format!("{auth:?}").contains("t0k"));
    }

    #[test]
    fn the_note_says_how_a_mirror_keeps_up() {
        let note = |words: &[&str]| {
            let args = parse(words).unwrap();
            imported(&args.url, "o/b", &args)
        };
        assert_eq!(note(&["https://h/a/b"]), "Imported https://h/a/b into o/b");
        assert_eq!(
            note(&["https://h/a/b", "--mirror"]),
            "Imported https://h/a/b into o/b (pull mirror)"
        );
        assert_eq!(
            note(&["https://h/a/b", "--mirror", "--mirror-interval", "8h"]),
            "Imported https://h/a/b into o/b (pull mirror, every 8h)"
        );
        assert_eq!(
            note(&["https://h/a/b", "--mirror", "--mirror-interval", "0"]),
            "Imported https://h/a/b into o/b (pull mirror, synced manually)"
        );
    }

    /// `repo create --mirror-from` and `repo migrate --mirror` are the same import.
    #[test]
    fn create_mirror_from_and_migrate_build_the_same_body() {
        let fake = fake();
        let (result, _) = t::run_captured(
            &["repo", "create", "o/b", "--private", "--mirror-from", "https://example.com/a/b.git"],
            Arc::clone(&fake),
            t::checkout,
        );
        result.expect("create --mirror-from");
        let created = t::body(&fake, "POST", "/api/v1/repos/migrate");
        let (migrated, _) = sent(&["https://example.com/a/b.git", "o/b", "--private", "--mirror"]);
        assert_eq!(created, migrated);
    }

    #[test]
    fn the_human_report_and_the_json() {
        let runs: &[&[&str]] = &[
            &["repo", "migrate", "https://example.com/a/b.git", "o/b", "--private"],
            &[
                "repo",
                "migrate",
                "https://example.com/a/b.git",
                "o/b",
                "--private",
                "--json",
                "full_name,private",
            ],
            &["repo", "migrate", "https://example.com/a/b.git", "o/b", "--json"],
        ];
        insta::assert_snapshot!(t::output_report(runs, &fake(), t::checkout));
    }
}
