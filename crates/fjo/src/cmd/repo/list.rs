//! `fjo repo list` — repositories for you, a user, or an organization.
//!
//! The context inference is the whole of it: no argument means *your* repositories, including the
//! private ones, which is `GET /user/repos` rather than `GET /users/{me}/repos` — the latter shows
//! only what a stranger could see, and a `repo list` that silently omitted your private work would
//! be worse than no command.
//!
//! Filtering is client-side. `GET /repos/search` has server-side `archived`, `is_private` and
//! `mode=fork|source` parameters, but answers a different question: what matches among everything
//! you can see, not what is yours. The filters run before `--limit` is counted, so `-L 20
//! --archived` is twenty archived repositories, at the cost of fetching rows we then discard.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::error::NotFound;
use forgejo_model::Repository;
use futures::TryStreamExt;

use crate::args::UserArg;
use crate::cmd::support::render::Blank;
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List repositories.

Without an owner, lists your repositories, including private ones. With a user
or organization, lists their repositories that you can access.
Columns: name, description, visibility, and last update. Piped output is TSV.

  fjo repo list
  fjo repo list forgejo --source -L 100
  fjo repo list | cut -f1")]
pub struct Args {
    /// User or organization. Defaults to you
    #[arg(value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// Only forks
    #[arg(long, conflicts_with = "source")]
    pub fork: bool,

    /// Only repositories that are not forks
    #[arg(long)]
    pub source: bool,

    /// Only archived repositories
    #[arg(long, conflicts_with = "no_archived")]
    pub archived: bool,

    /// Skip archived repositories
    #[arg(long)]
    pub no_archived: bool,

    /// Only private repositories
    #[arg(long, conflicts_with = "public")]
    pub private: bool,

    /// Only public repositories
    #[arg(long)]
    pub public: bool,

    /// Only repositories carrying this topic
    #[arg(long, value_name = "TOPIC", value_parser = crate::args::topic_name)]
    pub topic: Option<String>,

    /// Open the owner's repository list in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let owner = UserArg::resolve_opt(args.owner.as_ref(), &api).await?;

    if args.web {
        let who = match &owner {
            Some(o) => o.clone(),
            None => crate::args::user::me(&api).await?,
        };
        // Asked only when it matters. An owner that cannot be read is taken for a user.
        let org = args.topic.is_some() && owner.is_some() && api.org().get(&who).await.is_ok();
        support::left_behind("page of an organization's repositories", &[("--topic", org)]);
        let url = support::WebUrl::root(rt).segment(&who)?.query(&page_query(args, org));
        return support::Interact::of(rt).open(&url);
    }

    let window = support::Window::new(globals);
    let repos = fetch(&api, owner.as_deref(), args, window).await?;

    if emit.machine() {
        return emit.json(&repos);
    }
    if repos.is_empty() {
        let note = window.empty_note(None, "no repositories".to_owned());
        if window.skips() {
            return emit.empty(&note);
        }
        support::note(rt.term(), &note);
    }
    let drawn = *emit.term();
    emit.text(&table(&repos, &drawn))
}

/// The filters as the owner's repository page takes them. A user's page searches topics only with
/// `topic`; an organization's (`org`) does not know it, and searches names and topics for `q`.
fn page_query(args: &Args, org: bool) -> Vec<(&'static str, &str)> {
    let mut query = vec![("tab", "repositories")];
    for (name, yes, no) in [
        ("fork", args.fork, args.source),
        ("archived", args.archived, args.no_archived),
        ("private", args.private, args.public),
    ] {
        if yes || no {
            query.push((name, if yes { "true" } else { "false" }));
        }
    }
    if let Some(topic) = &args.topic {
        if !org {
            query.push(("topic", "true"));
        }
        query.push(("q", topic.as_str()));
    }
    query
}

/// Walk the right collection, filtering as we go, until the window is full.
async fn fetch(
    api: &Api,
    owner: Option<&str>,
    args: &Args,
    window: support::Window,
) -> Result<Vec<Repository>> {
    let wanted = |repos: forgejo_core::http::ItemStream<Repository>| {
        window.drain(repos.try_filter(|repo| std::future::ready(keep(repo, args))))
    };
    let Some(owner) = owner else {
        let query = forgejo_client::query::UserCurrentListReposQuery::default();
        return wanted(api.user().current_list_repos(&query)).await;
    };
    // `/users/{name}/repos` answers for organizations too on most instances, because an
    // organization *is* a user row. Where it does not, the fallback is the org endpoint —
    // tried only after a 404, so the ordinary case still costs one request.
    let query = forgejo_client::query::UserListReposQuery::default();
    match wanted(api.user().list_repos(owner, &query)).await {
        Err(e)
            if matches!(
                e.not_found(),
                Some(NotFound::Object | NotFound::Unprobed | NotFound::Repository)
            ) =>
        {
            let query = forgejo_client::query::OrgListReposQuery::default();
            wanted(api.org().list_repos(owner, &query)).await
        }
        done => done,
    }
}

/// The filter predicate, pure so the flag combinations can be tested without a server.
pub(crate) fn keep(repo: &Repository, args: &Args) -> bool {
    if args.fork && !repo.fork {
        return false;
    }
    if args.source && repo.fork {
        return false;
    }
    if args.archived && !repo.archived {
        return false;
    }
    if args.no_archived && repo.archived {
        return false;
    }
    if args.private && !repo.private {
        return false;
    }
    if args.public && repo.private {
        return false;
    }
    if let Some(topic) = &args.topic
        && !repo.topics.iter().any(|t| crate::cmd::support::resolve::same_name_ci(t, topic))
    {
        return false;
    }
    true
}

/// Table on a terminal, TSV when piped — the split is `Table`'s, not ours.
pub(crate) fn table(repos: &[Repository], term: &Term) -> String {
    let mut t = Table::new(term);
    t.headers(["NAME", "DESCRIPTION", "VISIBILITY", "UPDATED"]);
    for repo in repos {
        t.row([
            repo.full_name.clone(),
            repo.description.clone(),
            support::render::state_cell(term, visibility(repo)),
            support::render::ago(repo.updated_at.as_ref(), Blank::Empty),
        ]);
    }
    t.render_to_string()
}

fn visibility(repo: &Repository) -> &'static str {
    if repo.archived {
        // Archived is the more important fact: it is why a push will be refused, and it outranks
        // "public" in every list a human scans.
        "archived"
    } else if repo.private {
        "private"
    } else {
        "public"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn repo(name: &str, fork: bool, private: bool, archived: bool) -> Repository {
        Repository {
            full_name: format!("me/{name}"),
            description: "a thing".to_owned(),
            fork,
            private,
            archived,
            topics: vec!["cli".to_owned()],
            ..Repository::default()
        }
    }

    /// `--page` counts the repositories that pass the filters: page 2 of `--fork -L 2` is the
    /// third and fourth fork, wherever they sit in the listing.
    #[tokio::test]
    async fn a_page_is_a_slice_of_the_matching_repositories() {
        use crate::cmd::support::testing;
        // r1..r10; the even ones are forks.
        let body: Vec<String> = (1..=10)
            .map(|n| format!(r#"{{"full_name":"me/r{n}","fork":{}}}"#, n % 2 == 0))
            .collect();
        let fake = testing::on(
            testing::transport(),
            "GET",
            "/api/v1/user/repos",
            testing::one_page(&format!("[{}]", body.join(","))),
        );
        let api = testing::api(std::sync::Arc::new(fake));
        let names = async |words: &[&str], page: &str| {
            let args = args(words);
            let g = GlobalOpts { limit: Some(2), page: page.parse().ok(), ..GlobalOpts::default() };
            let window = support::Window::new(&g);
            let repos = fetch(&api, None, &args, window).await.unwrap();
            repos.into_iter().map(|r| r.full_name).collect::<Vec<_>>()
        };
        assert_eq!(names(&["x", "--fork"], "2").await, ["me/r6", "me/r8"]);
        assert_eq!(names(&["x"], "2").await, ["me/r3", "me/r4"]);
        assert!(names(&["x", "--fork"], "4").await.is_empty());
    }

    #[test]
    fn filters_are_independent_and_all_apply() {
        let plain = repo("a", false, false, false);
        let forked = repo("b", true, false, false);
        let hidden = repo("c", false, true, false);
        let old = repo("d", false, false, true);

        assert!(keep(&plain, &args(&["fjo"])));
        assert!(!keep(&plain, &args(&["fjo", "--fork"])));
        assert!(keep(&forked, &args(&["fjo", "--fork"])));
        assert!(!keep(&forked, &args(&["fjo", "--source"])));
        assert!(keep(&hidden, &args(&["fjo", "--private"])));
        assert!(!keep(&hidden, &args(&["fjo", "--public"])));
        assert!(!keep(&old, &args(&["fjo", "--no-archived"])));
        assert!(keep(&old, &args(&["fjo", "--archived"])));
        assert!(keep(&plain, &args(&["fjo", "--topic", "CLI"])), "topics match case-insensitively");
        assert!(!keep(&plain, &args(&["fjo", "--topic", "python"])));
    }

    /// Bug this prevents: an archived repository shown as merely `public`, so the reason a push
    /// will be refused is nowhere in the output.
    #[test]
    fn archived_outranks_visibility_in_the_column() {
        assert_eq!(visibility(&repo("a", false, true, true)), "archived");
        assert_eq!(visibility(&repo("a", false, true, false)), "private");
        assert_eq!(visibility(&repo("a", false, false, false)), "public");
    }

    #[test]
    fn table_snapshots_for_a_terminal_and_a_pipe() {
        let repos = vec![repo("alpha", false, false, false), repo("beta", true, true, false)];
        let mut report = String::from("== tty\n");
        report.push_str(&table(&repos, &Term::tty(80)));
        report.push_str("== piped\n");
        report.push_str(&table(&repos, &Term::piped()));
        insta::assert_snapshot!(report);
    }
}
