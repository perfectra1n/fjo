//! `fjo commit diff`.

use clap::Args as ClapArgs;
use forgejo_core::error::Result;
use forgejo_core::http::{Request, encode};

use super::target;
use crate::args::RevArg;
use crate::cmd::diff_view::{self, DiffFilterArgs, Look};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a commit's diff against its first parent, or its patch.

On a terminal, and in colour, escape sequences are displayed as caret notation.
--allow-escape-sequences disables this protection; use it only for trusted content.
A pipe or an --output file gets the exact bytes, so a --patch applies with git am.
Color is controlled by the global --color option.

--path, --exclude, --name-only, --name-status and --stat are as for fjo pr diff.

  fjo commit diff
  fjo commit diff f36d1a7
  fjo commit diff f36d1a7 --path docs/ --name-status
  fjo commit diff v1.2.0 --patch > v1.2.0.patch
  fjo commit diff main --color always | less -R")]
pub struct Args {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    /// Produce a `git am`-applicable patch rather than a diff
    #[arg(long)]
    pub patch: bool,

    #[command(flatten)]
    pub filter: DiffFilterArgs,

    /// Print escape sequences in the diff verbatim. See this command's help for why you would not
    #[arg(long)]
    pub allow_escape_sequences: bool,

    /// Open the commit in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    if a.allow_escape_sequences {
        crate::session::allow_escapes();
    }
    let api = support::api(rt);
    // The diff's route takes a commit id alone.
    let rev = target::resolve(rt, globals, &api, a.rev.as_ref()).await?;
    if a.web {
        return support::Interact::of(rt).open(&rev.web_page(rt)?);
    }
    let path = format!(
        "/repos/{}/{}/git/commits/{}.{}",
        encode::seg(&rev.slug.owner)?,
        encode::seg(&rev.slug.name)?,
        rev.sha,
        diff_view::kind(a.patch),
    );
    let look = Look::new(emit.term(), a.allow_escape_sequences);
    diff_view::show(rt, emit, Request::get(path), &a.filter, look).await
}
