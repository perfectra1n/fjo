//! `fjo commit compare`.

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_client::query::RepoCompareDiffQuery;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{Error, Result};
use forgejo_core::http::{encode, redact};
use forgejo_core::types::RepoSlug;

use crate::args::{RevArg, account_name, ref_name};
use crate::cmd::support::resolve::{self, SameName};
use crate::cmd::support::{self, Emit, usage};
use crate::global::GlobalOpts;
use crate::output::Table;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the commits HEAD has that BASE has not, counted from their merge base.

Give the two refs as BASE...HEAD, as Forgejo's compare page does, or as two arguments. Two dots
are refused: Forgejo compares from the merge base however many it is given. HEAD may be a ref of
the fork OWNER has, as OWNER:REF. A side called HEAD, in a checkout of the repository, is the
commit checked out there.

  fjo commit compare main...feature
  fjo commit compare v1.1.0 v1.2.0
  fjo commit compare main...feature --json total_commits
  fjo commit compare main...feature -w
  fjo commit compare main...alice:fix-typo")]
pub struct Args {
    /// BASE...HEAD, or BASE and HEAD as two arguments
    #[arg(value_name = "BASE...HEAD", num_args = 1..=2, required = true)]
    pub refs: Vec<String>,

    /// Open the comparison in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

/// The two sides of a comparison, parsed before the runtime starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompareSpec {
    /// What HEAD is compared against: a ref of this repository.
    base: RevArg,
    /// What has the commits being listed.
    head: Head,
}

/// The HEAD side of a comparison: a ref of this repository, or `OWNER:REF` for one of the fork
/// OWNER has of it (or of the repository it is a fork of, when that is OWNER's).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Head {
    owner: Option<String>,
    rev: RevArg,
}

impl Head {
    fn parse(s: &str) -> Result<Self> {
        let Some((owner, rev)) = s.split_once(':') else {
            return Ok(Self { owner: None, rev: s.parse()? });
        };
        // The compare page reads OWNER/REPO:REF; the API finds no user of that name.
        if owner.is_empty() || owner.contains('/') || owner.starts_with('-') {
            return Err(usage(format!(
                "{:?} does not name a fork's ref; that is OWNER:REF, and Forgejo finds OWNER's fork",
                redact::typed(s)
            )));
        }
        let rev: RevArg = rev.parse()?;
        if rev.is_head() {
            return Err(usage(format!(
                "HEAD is what is checked out here, not a ref of {owner}'s fork; name its branch"
            )));
        }
        Ok(Self { owner: Some(account_name(owner)?), rev })
    }

    /// The side as the compare page's path takes it: each part encoded, `/` and `:` kept.
    fn path(&self) -> Result<String> {
        let rev = encode::path_like(self.rev.as_str())?;
        Ok(match &self.owner {
            Some(owner) => format!("{}:{rev}", encode::seg(owner)?),
            None => rev.into_owned(),
        })
    }
}

impl std::fmt::Display for Head {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(owner) = &self.owner {
            write!(f, "{owner}:")?;
        }
        write!(f, "{}", self.rev)
    }
}

impl CompareSpec {
    /// `["BASE...HEAD"]` or `["BASE", "HEAD"]`.
    ///
    /// `BASE..HEAD` is refused, naming the three-dot form: Forgejo takes it and answers with the
    /// three-dot comparison, and that answer to a two-dot question is how a review misses commits.
    /// So is anything with more than one way to split it.
    pub fn parse(refs: &[String]) -> Result<Self> {
        for typed in refs {
            ref_name(typed)?;
        }
        let (base, head) = match refs {
            [one] => match one.split_once("...") {
                Some(sides) => sides,
                None if one.contains("..") => {
                    return Err(usage(format!(
                        "{one:?} is a two-dot range; pass BASE...HEAD, because Forgejo compares \
                         from the merge base"
                    )));
                }
                None => {
                    return Err(usage(format!(
                        "{:?} is one ref; pass BASE...HEAD, or BASE and HEAD",
                        redact::typed(one)
                    )));
                }
            },
            [base, head] => (base.as_str(), head.as_str()),
            _ => return Err(usage("pass BASE...HEAD, or BASE and HEAD")),
        };
        if let Some(range) = [base, head].into_iter().find(|side| side.contains("..")) {
            return Err(usage(format!(
                "{range:?} is a range, not a ref; pass BASE...HEAD with one ref on each side"
            )));
        }
        Ok(Self { base: base.parse()?, head: Head::parse(head)? })
    }

    /// The `{basehead}` the compare route takes: `BASE...HEAD`.
    pub fn basehead(&self) -> String {
        format!("{}...{}", self.base, self.head)
    }
}

pub async fn run(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &Args,
    spec: &CompareSpec,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    // What the server is asked about: `HEAD` there is its default branch.
    let mut sent = spec.clone();
    for side in [&mut sent.base, &mut sent.head.rev] {
        if side.is_head() {
            *side = resolve::commit_of(rt.git(), &api, ctx, side, SameName::Say).await?.into();
        }
    }
    if a.web {
        // The page wants a branch's `/` as it is, like `pr create`'s compare link.
        let sides = format!("{}...{}", encode::path_like(sent.base.as_str())?, sent.head.path()?);
        let url = support::WebUrl::root(rt).repo(slug)?.segment("compare")?.path(&sides);
        say_which_was_compared(&api, slug, &sent).await;
        return support::Interact::of(rt).open(&url);
    }
    // Per commit, so asked for only when they will be printed. `files` is every commit's together,
    // and the signature is in `commits`.
    let query = RepoCompareDiffQuery {
        files: Some(emit.selects("files") || emit.selects("commits")),
        verification: Some(emit.selects("commits")),
    };
    let compared =
        match api.repo().compare_diff(&slug.owner, &slug.name, &sent.basehead(), &query).await {
            Ok(compared) => compared,
            Err(e) if e.answered_not_found() => {
                return Err(missing_side(rt, &api, ctx, spec, e).await);
            }
            Err(e) => return Err(e),
        };
    say_which_was_compared(&api, slug, &sent).await;
    if !emit.machine() {
        let CompareSpec { base, head } = spec;
        let said = match compared.total_commits {
            0 => format!("{head} has no commits that {base} has not"),
            1 => format!("1 commit in {head} that {base} has not"),
            n => format!("{n} commits in {head} that {base} has not"),
        };
        support::note(emit.console(), &said);
    }
    emit.one_text(&compared, |term| {
        let mut table = Table::new(term);
        if !compared.commits.is_empty() {
            super::table(&mut table, &compared.commits);
        }
        table.render_to_string()
    })
}

/// Say of each side that a branch and a tag are called, that the branch was compared, as the API
/// and the compare page both do. Best effort: the comparison is there.
async fn say_which_was_compared(api: &Api, slug: &RepoSlug, sent: &CompareSpec) {
    // Of a fork's ref only the fork can say.
    let head = sent.head.owner.is_none().then_some(&sent.head.rev);
    for side in [Some(&sent.base), head].into_iter().flatten() {
        if let Ok(Some((branch, _))) = resolve::of_one_name(api, slug, side, None).await {
            resolve::say_which(slug, side, "branch", &branch);
        }
    }
}

/// The error for a comparison Forgejo answered 404 to, `answer`: the side that does not exist,
/// named as typed, or the server's own words when that is not it.
async fn missing_side(
    rt: &Runtime,
    api: &Api,
    ctx: &RepoContext,
    spec: &CompareSpec,
    answer: Error,
) -> Error {
    // A fork's ref cannot be looked up here, and the server says what is wrong with it.
    let head = spec.head.owner.is_none().then_some(&spec.head.rev);
    for side in [Some(&spec.base), head].into_iter().flatten() {
        match resolve::commit_of(rt.git(), api, ctx, side, SameName::Say).await {
            Err(missing) if missing.answered_not_found() => return missing,
            Ok(_) | Err(_) => {}
        }
    }
    answer
}
