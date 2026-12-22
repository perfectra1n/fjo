//! `fjo commit note`: the git note on a commit (`refs/notes/commits`), the text the commit's page
//! shows under its message.
//!
//! Forgejo hands the text to `git notes add -f -m`, and three things follow:
//!
//! * a note that is there is replaced, without a word;
//! * a text with nothing in it removes the note, so `set` refuses one;
//! * a text that starts with `-` is taken for an option and refused with a server error. A line
//!   break in front hides the dash, and git takes it off again.
//!
//! Forgejo answers 404 for a commit it does not have and for a commit without a note. The commit is
//! looked up first, so here it means the second.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::query::RepoGetNoteQuery;
use forgejo_core::error::{Resource, Result};
use forgejo_model::{Note, NoteOptions};

use super::target::{self, Rev};
use crate::args::{RevArg, YesArg};
use crate::cmd::support::interact::{self, Holds, Interact};
use crate::cmd::support::render::{Blank, ago};
use crate::cmd::support::{self, BodyOpts, Emit, Ext, FieldTable};
use crate::global::GlobalOpts;
use crate::output::escape;
use crate::runtime::Runtime;

/// The most the server can take: it passes the text to git as one argument, and Linux allows no
/// longer one.
const LONGEST: usize = 128 * 1024 - 2;

#[derive(Debug, Subcommand)]
pub enum Cmd {
    #[command(about = "Show the note on a commit")]
    View(ViewArgs),
    #[command(about = "Set the note on a commit, in place of the one it has")]
    Set(SetArgs),
    /// Remove the note from a commit
    Remove(RemoveArgs),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show the git note on a commit: git's own refs/notes/commits, which the commit's page shows too.

Exits 5 when the commit has no note.

  fjo commit note view
  fjo commit note view v1.2.0 --json message,commit")]
pub struct ViewArgs {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Set the git note on a commit, in place of the one it has.

Without -m or -F, opens the editor on the note as it is. To see the notes in a
clone: git fetch origin refs/notes/commits:refs/notes/commits

  fjo commit note set -m 'Reverted by f36d1a7'
  fjo commit note set v1.2.0 -F benchmark.md
  fjo commit note set f36d1a7 -e")]
#[command(
    mut_arg("body", |a| {
        // `- item` is a text, and git's own -m takes it.
        a.help("Text of the note")
            .visible_short_alias('m')
            .visible_alias("message")
            .allow_hyphen_values(true)
    }),
    mut_arg("body_file", |a| a.help("Read the note from a file; `-` reads stdin")),
    mut_arg("editor", |a| a.help("Open the editor on the note as it is"))
)]
pub struct SetArgs {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    #[command(flatten)]
    pub text: BodyOpts,
}

#[derive(Debug, ClapArgs)]
pub struct RemoveArgs {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    #[command(flatten)]
    pub yes: YesArg,
}

impl Cmd {
    pub fn fields(&self) -> FieldTable {
        match self {
            Self::View(_) | Self::Set(_) => FieldTable::Model(forgejo_client::fields::FIELDS_NOTE),
            Self::Remove(_) => FieldTable::REPORTS,
        }
    }
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, cmd: &Cmd, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let (Cmd::View(ViewArgs { rev })
    | Cmd::Set(SetArgs { rev, .. })
    | Cmd::Remove(RemoveArgs { rev, .. })) = cmd;
    let rev = target::resolve(rt, globals, &api, rev.as_ref()).await?;
    let note = read(&api, &rev).await?;
    match (cmd, note) {
        (Cmd::Set(a), note) => set(rt, &api, &rev, a, note, emit).await,
        (Cmd::View(_) | Cmd::Remove(_), None) => {
            let set =
                support::command("commit note set").operand(&rev.named()).with_repo(&rev.slug);
            Err(support::not_found(Resource::Other("note on commit"), &rev.sha, &rev.slug)
                .with_advice(format!("`{set}` writes one.")))
        }
        (Cmd::View(_), Some(note)) => view(&note, emit),
        (Cmd::Remove(a), Some(_)) => remove(rt, &api, &rev, a).await,
    }
}

/// The note on `rev`, which the server has; `None` when it has no note.
async fn read(api: &Api, rev: &Rev) -> Result<Option<Note>> {
    let query = RepoGetNoteQuery { files: Some(false), verification: Some(false) };
    let note = api.repo().get_note(&rev.slug.owner, &rev.slug.name, rev.sha.as_str(), &query).await;
    match note {
        Ok(note) => Ok(Some(note)),
        Err(e) if e.answered_not_found() => Ok(None),
        Err(e) => Err(e),
    }
}

fn view(note: &Note, emit: &mut Emit) -> Result<()> {
    emit.one_text(note, |term| {
        format!("{}\n", escape::shown_text(term, note.message.trim_end_matches('\n')))
    })?;
    // The commit in the answer is the one that made the note, in refs/notes/commits.
    let written = note.commit.as_ref();
    if let Some(commit) = written.filter(|_| !emit.machine()) {
        let who = Some(super::author(commit)).filter(|who| !who.is_empty()).unwrap_or("?");
        emit.done(&format!(
            "\nnote written by {} {}",
            escape::visible(who),
            ago(commit.created.as_ref(), Blank::Dash)
        ));
    }
    Ok(())
}

async fn set(
    rt: &Runtime,
    api: &Api,
    rev: &Rev,
    args: &SetArgs,
    before: Option<Note>,
    emit: &mut Emit,
) -> Result<()> {
    let seed = before.as_ref().map_or("", |note| note.message.trim_end());
    let text = match args.text.read(rt, seed, Ext::Markdown)? {
        Some(text) => text,
        None if interact::can_prompt(rt) => {
            Interact::of(rt).edit(seed, Ext::Markdown, Holds::Body)?
        }
        None => {
            return Err(support::usage(format!(
                "a note needs a text: pass -m, or -F with a file (`-` for stdin); the editor \
                 cannot be opened unasked, as {}",
                interact::why_not_asked_rt(rt)
            )));
        }
    };
    if text.trim().is_empty() {
        let remove = support::command("commit note remove").operand(&rev.named());
        return Err(support::usage(format!(
            "the note is empty, which would remove the one that is there; to do that, run \
             `{}`",
            remove.with_repo(&rev.slug)
        )));
    }
    if text.len() > LONGEST {
        return Err(support::usage(format!(
            "the note is {} bytes long; Forgejo takes no more than {LONGEST}",
            text.len()
        )));
    }
    let message = if text.starts_with('-') { format!("\n{text}") } else { text };
    let note = api
        .repo()
        .set_note(
            &rev.slug.owner,
            &rev.slug.name,
            rev.sha.as_str(),
            &NoteOptions { message: Some(message) },
        )
        .await?;
    interact::delivered();
    emit.done(&match before {
        Some(_) => format!("replaced the note on {}", rev.sha),
        None => format!("wrote a note on {}", rev.sha),
    });
    if emit.machine() { emit.json(&note) } else { Ok(()) }
}

async fn remove(rt: &Runtime, api: &Api, rev: &Rev, args: &RemoveArgs) -> Result<()> {
    let what = format!("remove the note from {} in {}", rev.sha, rev.slug);
    support::confirm(args.yes, support::Action::Fragment(&what))?;
    api.repo().remove_note(&rev.slug.owner, &rev.slug.name, rev.sha.as_str()).await?;
    support::note(rt.term(), &format!("removed the note from {}", rev.sha));
    Ok(())
}
