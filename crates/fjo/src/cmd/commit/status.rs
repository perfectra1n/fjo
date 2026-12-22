//! `fjo commit status`.

use clap::Args as ClapArgs;
use forgejo_core::error::{CheckSubject, Result};

use super::target;
use crate::args::RevArg;
use crate::cmd::status_checks::{self, Checked, Required};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show the CI checks on a commit: every status posted to it, by Forgejo Actions or by external CI.

REF is a branch, a tag or a commit SHA. Without one, uses the tip of the branch you are on as
the server has it, or of the default branch outside a checkout.

Exit codes, as `fjo pr checks`: 0 when every check passed or none reported, 1 when one failed,
8 while one is pending. It does not wait; use `fjo ci watch` for Actions runs.

  fjo commit status
  fjo commit status main
  fjo commit status f36d1a7 --json state,statuses
  fjo commit status v1.2.0; case $? in 0) echo green;; 8) echo waiting;; *) echo red;; esac")]
pub struct Args {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    // Resolved first: Forgejo answers for the statuses of a ref it does not have with none, which
    // would turn a typo into a green exit.
    let rev = target::resolve(rt, globals, &api, a.rev.as_ref()).await?;
    let at = Checked {
        host: rt.host(),
        slug: &rev.slug,
        sha: &rev.sha,
        subject: CheckSubject::Commit { rev: rev.named(), sha: rev.sha.clone() },
        required: Required::Nothing,
    };
    status_checks::show(rt, emit, &api, at).await
}
