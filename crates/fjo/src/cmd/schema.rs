//! `fjo schema` — the fields `--json` and `--csv` select, for the commands at once.
//!
//! Bare `--json` answers the same question for one command. This answers it for all of them, as
//! one JSON document a program can read without running anything else, and it is what a tool
//! generating bindings or completions for fjo's output should read.
//!
//! # Adding a command
//!
//! A command that takes `--json` gets a row in [`SCHEMA`] naming the same field table it resolves
//! `--json` against. `crates/fjo/tests/schema.rs` runs every command's bare `--json` and fails
//! when a command lists fields with no row here, or a row that disagrees with what the command
//! lists — so this table cannot drift from the commands it describes.

use clap::Args as ClapArgs;
use forgejo_client::fields as f;
use forgejo_core::Result;
use serde_json::{Value, json};

use super::support::{self, Fields, machine::Triad};
use crate::global::GlobalOpts;

/// The layout of the document, bumped when a key changes meaning.
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, ClapArgs)]
#[command(after_long_help = LONG_HELP)]
pub struct Args {
    /// Only the commands under this one, e.g. `pr` or `issue list`
    #[arg(value_name = "COMMAND", num_args = 0..)]
    pub command: Vec<String>,
}

const LONG_HELP: &str = "\
Print, as JSON, the fields --json and --csv select for each command that has them.

  fjo schema
  fjo schema issue list
  fjo schema pr --jq '.commands[].command'
  fjo schema --jq '.commands[] | select(.command == \"fjo pr view\") | .fields[].name'

Each command lists its fields with a JSON type and a description. The document
carries a schema_version that changes only when its own layout does.

The operations under `fjo raw` are not in it: give one a bare --json to list its fields,
as in `fjo raw issue list-issues --json`. `fjo api` and `fjo web` have no field list.";

/// Every command with a `--json` field table, and that table.
pub const SCHEMA: &[(&str, Fields)] = &[
    ("admin cron list", Fields::Table(f::FIELDS_CRON)),
    ("admin email search", Fields::Table(f::FIELDS_EMAIL)),
    ("admin org create", Fields::Table(f::FIELDS_ORGANIZATION)),
    ("admin org list", Fields::Table(f::FIELDS_ORGANIZATION)),
    ("admin quota group create", Fields::Table(f::FIELDS_QUOTA_GROUP)),
    ("admin quota group list", Fields::Table(f::FIELDS_QUOTA_GROUP)),
    ("admin quota group users", Fields::Table(f::FIELDS_USER)),
    ("admin quota rule create", Fields::Table(f::FIELDS_QUOTA_RULE_INFO)),
    ("admin quota rule edit", Fields::Table(f::FIELDS_QUOTA_RULE_INFO)),
    ("admin quota rule list", Fields::Table(f::FIELDS_QUOTA_RULE_INFO)),
    ("admin repo create", Fields::Table(f::FIELDS_REPOSITORY)),
    ("admin repo list", Fields::Table(f::FIELDS_REPOSITORY)),
    ("admin runner list", Fields::Table(f::FIELDS_ACTION_RUNNER)),
    ("admin user create", Fields::Table(f::FIELDS_USER)),
    ("admin user edit", Fields::Table(f::FIELDS_USER)),
    ("admin user list", Fields::Table(f::FIELDS_USER)),
    ("alias list", Fields::Custom(super::alias::FIELDS)),
    ("auth status", Fields::Custom(super::auth::status::FIELDS)),
    ("block list", Fields::Op("userListBlockedUsers")),
    ("ci", super::run::RUN_FIELDS),
    ("ci status", super::run::RUN_FIELDS),
    ("config list", Fields::Custom(super::config::FIELDS)),
    ("deploy-key add", Fields::Table(f::FIELDS_DEPLOY_KEY)),
    ("deploy-key list", Fields::Table(f::FIELDS_DEPLOY_KEY)),
    ("deploy-key view", Fields::Table(f::FIELDS_DEPLOY_KEY)),
    ("git-hook edit", Fields::Table(f::FIELDS_GIT_HOOK)),
    ("git-hook list", Fields::Table(f::FIELDS_GIT_HOOK)),
    ("git-hook view", Fields::Table(f::FIELDS_GIT_HOOK)),
    ("issue close", Fields::Table(f::FIELDS_ISSUE)),
    ("issue comment", Fields::Table(f::FIELDS_COMMENT)),
    ("issue create", Fields::Table(f::FIELDS_ISSUE)),
    ("issue delete", Fields::Table(f::FIELDS_ISSUE)),
    ("issue depends add", Fields::Table(f::FIELDS_ISSUE)),
    ("issue depends list", Fields::Table(f::FIELDS_ISSUE)),
    ("issue depends remove", Fields::Table(f::FIELDS_ISSUE)),
    ("issue edit", Fields::Table(f::FIELDS_ISSUE)),
    ("issue list", Fields::Table(f::FIELDS_ISSUE)),
    ("issue pin", Fields::Table(f::FIELDS_ISSUE)),
    ("issue reopen", Fields::Table(f::FIELDS_ISSUE)),
    ("issue unpin", Fields::Table(f::FIELDS_ISSUE)),
    ("issue view", Fields::Table(f::FIELDS_ISSUE)),
    ("label clone", Fields::Table(f::FIELDS_LABEL)),
    ("label create", Fields::Table(f::FIELDS_LABEL)),
    ("label delete", Fields::Table(f::FIELDS_LABEL)),
    ("label edit", Fields::Table(f::FIELDS_LABEL)),
    ("label list", Fields::Table(f::FIELDS_LABEL)),
    ("milestone close", Fields::Table(f::FIELDS_MILESTONE)),
    ("milestone create", Fields::Table(f::FIELDS_MILESTONE)),
    ("milestone delete", Fields::Table(f::FIELDS_MILESTONE)),
    ("milestone edit", Fields::Table(f::FIELDS_MILESTONE)),
    ("milestone issues", Fields::Table(f::FIELDS_ISSUE)),
    ("milestone list", Fields::Table(f::FIELDS_MILESTONE)),
    ("milestone reopen", Fields::Table(f::FIELDS_MILESTONE)),
    ("mirror add", Fields::Table(f::FIELDS_PUSH_MIRROR)),
    ("mirror list", Fields::Table(f::FIELDS_PUSH_MIRROR)),
    ("mirror status", Fields::Table(f::FIELDS_PUSH_MIRROR)),
    ("nodeinfo", Fields::Table(f::FIELDS_NODE_INFO)),
    ("nodeinfo limits", Fields::Table(f::FIELDS_GENERAL_API_SETTINGS)),
    ("notification list", Fields::Table(f::FIELDS_NOTIFICATION_THREAD)),
    ("org create", Fields::Table(f::FIELDS_ORGANIZATION)),
    ("org edit", Fields::Table(f::FIELDS_ORGANIZATION)),
    ("org list", Fields::Table(f::FIELDS_ORGANIZATION)),
    ("org member list", Fields::Table(f::FIELDS_USER)),
    ("org view", Fields::Table(f::FIELDS_ORGANIZATION)),
    ("package files", Fields::Table(f::FIELDS_PACKAGE_FILE)),
    ("package list", Fields::Table(f::FIELDS_PACKAGE)),
    ("package view", Fields::Table(f::FIELDS_PACKAGE)),
    ("pr checks", Fields::Table(f::FIELDS_COMBINED_STATUS)),
    ("pr comment", Fields::Table(f::FIELDS_COMMENT)),
    ("pr create", Fields::Table(f::FIELDS_PULL_REQUEST)),
    ("pr edit", Fields::Table(f::FIELDS_PULL_REQUEST)),
    ("pr files", Fields::Table(f::FIELDS_CHANGED_FILE)),
    ("pr list", Fields::Table(f::FIELDS_PULL_REQUEST)),
    ("pr reply", Fields::Table(f::FIELDS_PULL_REVIEW_COMMENT)),
    ("pr review", Fields::Table(f::FIELDS_PULL_REVIEW)),
    ("pr status", Fields::Table(f::FIELDS_PULL_REQUEST)),
    ("pr threads", Fields::Table(f::FIELDS_PULL_REVIEW_COMMENT)),
    ("pr view", Fields::Table(f::FIELDS_PULL_REQUEST)),
    ("project list", Fields::Custom(super::project::LIST_FIELDS)),
    ("project view", Fields::Custom(super::project::BOARD_FIELDS)),
    ("quota groups create", Fields::Table(f::FIELDS_QUOTA_GROUP)),
    ("quota groups list", Fields::Table(f::FIELDS_QUOTA_GROUP)),
    ("quota groups users", Fields::Table(f::FIELDS_USER)),
    ("quota groups view", Fields::Table(f::FIELDS_QUOTA_GROUP)),
    ("quota rules create", Fields::Table(f::FIELDS_QUOTA_RULE_INFO)),
    ("quota rules edit", Fields::Table(f::FIELDS_QUOTA_RULE_INFO)),
    ("quota rules list", Fields::Table(f::FIELDS_QUOTA_RULE_INFO)),
    ("quota rules view", Fields::Table(f::FIELDS_QUOTA_RULE_INFO)),
    ("quota status", Fields::Table(f::FIELDS_QUOTA_INFO)),
    ("reaction add", Fields::Table(f::FIELDS_REACTION)),
    ("reaction list", Fields::Table(f::FIELDS_REACTION)),
    ("release create", Fields::Table(f::FIELDS_RELEASE)),
    ("release delete", Fields::Table(f::FIELDS_RELEASE)),
    ("release delete-asset", Fields::Table(f::FIELDS_ATTACHMENT)),
    ("release download", Fields::Table(f::FIELDS_RELEASE)),
    ("release edit", Fields::Table(f::FIELDS_RELEASE)),
    ("release list", Fields::Table(f::FIELDS_RELEASE)),
    ("release upload", Fields::Table(f::FIELDS_ATTACHMENT)),
    ("release view", Fields::Table(f::FIELDS_RELEASE)),
    ("repo create", Fields::Table(f::FIELDS_REPOSITORY)),
    ("repo edit", Fields::Table(f::FIELDS_REPOSITORY)),
    ("repo fork", Fields::Table(f::FIELDS_REPOSITORY)),
    ("repo list", Fields::Table(f::FIELDS_REPOSITORY)),
    ("repo view", Fields::Table(f::FIELDS_REPOSITORY)),
    ("run artifacts", Fields::Table(f::FIELDS_ACTION_ARTIFACT)),
    ("run jobs", super::run::JOB_FIELDS),
    ("run list", super::run::RUN_FIELDS),
    ("run runners", Fields::Table(f::FIELDS_ACTION_RUNNER)),
    ("run view", super::run::RUN_FIELDS),
    ("search issues", Fields::Table(f::FIELDS_ISSUE)),
    ("search prs", Fields::Table(f::FIELDS_ISSUE)),
    ("search repos", Fields::Table(f::FIELDS_REPOSITORY)),
    ("search topics", Fields::Custom(super::search::TOPIC_FIELDS)),
    ("search users", Fields::Table(f::FIELDS_USER)),
    ("secret list", Fields::Table(f::FIELDS_SECRET)),
    ("status", Fields::Custom(super::status::FIELDS)),
    ("stopwatch cancel", Fields::Op("userGetStopWatches")),
    ("stopwatch start", Fields::Op("userGetStopWatches")),
    ("stopwatch status", Fields::Op("userGetStopWatches")),
    ("stopwatch stop", Fields::Op("userGetStopWatches")),
    ("team create", Fields::Table(f::FIELDS_TEAM)),
    ("team edit", Fields::Table(f::FIELDS_TEAM)),
    ("team list", Fields::Table(f::FIELDS_TEAM)),
    ("team member list", Fields::Table(f::FIELDS_USER)),
    ("team repo list", Fields::Table(f::FIELDS_REPOSITORY)),
    ("team view", Fields::Table(f::FIELDS_TEAM)),
    ("times add", Fields::Table(f::FIELDS_TRACKED_TIME)),
    ("times list", Fields::Table(f::FIELDS_TRACKED_TIME)),
    ("topic list", Fields::Op("repoListTopics")),
    ("transfer accept", Fields::Table(f::FIELDS_REPOSITORY)),
    ("transfer reject", Fields::Table(f::FIELDS_REPOSITORY)),
    ("transfer start", Fields::Table(f::FIELDS_REPOSITORY)),
    ("transfer status", Fields::Table(f::FIELDS_REPOSITORY)),
    ("upgrade", Fields::Custom(super::upgrade::FIELDS)),
    ("user gpg-key add", Fields::Table(f::FIELDS_GPG_KEY)),
    ("user gpg-key list", Fields::Table(f::FIELDS_GPG_KEY)),
    ("user list", Fields::Table(f::FIELDS_USER)),
    ("user ssh-key add", Fields::Table(f::FIELDS_PUBLIC_KEY)),
    ("user ssh-key list", Fields::Table(f::FIELDS_PUBLIC_KEY)),
    ("user stars", Fields::Table(f::FIELDS_REPOSITORY)),
    ("user token create", Fields::Table(f::FIELDS_ACCESS_TOKEN)),
    ("user token list", Fields::Table(f::FIELDS_ACCESS_TOKEN)),
    ("user view", Fields::Table(f::FIELDS_USER)),
    ("variable get", Fields::Table(f::FIELDS_ACTION_VARIABLE)),
    ("variable list", Fields::Table(f::FIELDS_ACTION_VARIABLE)),
    ("webhook create", Fields::Table(f::FIELDS_HOOK)),
    ("webhook edit", Fields::Table(f::FIELDS_HOOK)),
    ("webhook list", Fields::Table(f::FIELDS_HOOK)),
    ("webhook view", Fields::Table(f::FIELDS_HOOK)),
    ("wiki create", Fields::Table(f::FIELDS_WIKI_PAGE)),
    ("wiki edit", Fields::Table(f::FIELDS_WIKI_PAGE)),
    ("wiki list", Fields::Table(f::FIELDS_WIKI_PAGE_META_DATA)),
    ("wiki revisions", Fields::Table(f::FIELDS_WIKI_COMMIT)),
    ("workflow list", Fields::Custom(super::workflow::WORKFLOW_FIELDS)),
    ("workflow run", Fields::Table(f::FIELDS_DISPATCH_WORKFLOW_RUN)),
    ("workflow view", Fields::Custom(super::workflow::WORKFLOW_FIELDS)),
];

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // `--json` would select fields of this document, which has none worth selecting; `--jq` is
    // how to narrow it, and `--csv` cannot hold a nested document.
    if globals.json.is_some() || globals.template.is_some() {
        return Err(support::usage(
            "fjo schema prints its own JSON document; narrow it with --jq instead of --json, \
             --csv or --template",
        ));
    }
    let doc = document(&args.command)?;
    let triad = Triad::compile(globals, None)?;
    let mut out = support::writer(globals)?;
    triad.render(doc, &crate::output::Term::detect(), &mut out)
}

/// The document for every command under `words` (all of them when there are none). A leading `fjo`
/// is dropped, because that is how the document itself names a command.
pub fn document(words: &[String]) -> Result<Value> {
    let words = match words {
        [fjo, rest @ ..] if fjo == "fjo" => rest,
        all => all,
    };
    if matches!(words.first().map(String::as_str), Some("raw" | "x")) {
        return Err(support::usage(
            "`fjo schema` does not cover the raw operations; a bare --json on one lists its \
             fields, as in `fjo raw issue list-issues --json`",
        ));
    }
    let prefix = words.join(" ");
    let commands: Vec<Value> = SCHEMA
        .iter()
        .filter(|(leaf, _)| prefix.is_empty() || *leaf == prefix || leaf.starts_with(&format!("{prefix} ")))
        .map(|(leaf, fields)| json!({ "command": format!("fjo {leaf}"), "fields": describe(*fields) }))
        .collect();
    if commands.is_empty() && !prefix.is_empty() {
        return Err(support::usage(format!(
            "`fjo {prefix}` has no --json fields (or is not a command); `fjo schema` lists every \
             command that has them"
        )));
    }
    Ok(json!({ "schema_version": SCHEMA_VERSION, "commands": commands }))
}

fn describe(fields: Fields) -> Vec<Value> {
    fields
        .specs()
        .iter()
        .map(
            |spec| json!({ "name": spec.name, "type": spec.kind.label(), "description": spec.doc }),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_row_names_a_command_and_has_fields() {
        let mut leaves = Vec::new();
        for (leaf, fields) in SCHEMA {
            assert!(!fields.specs().is_empty(), "{leaf} has an empty table");
            assert!(!leaves.contains(leaf), "{leaf} is listed twice");
            leaves.push(*leaf);
        }
        let mut sorted = leaves.clone();
        sorted.sort_unstable();
        assert_eq!(leaves, sorted, "keep SCHEMA sorted so a new row has one obvious place");
    }

    #[test]
    fn a_prefix_narrows_the_document_and_an_unknown_one_is_a_usage_error() {
        let doc = document(&["issue".to_owned(), "list".to_owned()]).unwrap();
        assert_eq!(doc["schema_version"], SCHEMA_VERSION);
        assert_eq!(doc["commands"].as_array().map(Vec::len), Some(1));
        assert_eq!(doc["commands"][0]["command"], "fjo issue list");
        let number = doc["commands"][0]["fields"]
            .as_array()
            .and_then(|f| f.iter().find(|f| f["name"] == "number"))
            .cloned()
            .unwrap();
        assert_eq!(number["type"], "int");

        let pr = document(&["pr".to_owned()]).unwrap();
        assert!(pr["commands"].as_array().is_some_and(|c| c.len() > 5));
        assert_eq!(document(&["nosuch".to_owned()]).unwrap_err().exit_code(), 2);

        // The document says `fjo pr list`, so that is a name people paste back.
        let words = |s: &str| s.split(' ').map(str::to_owned).collect::<Vec<_>>();
        assert_eq!(document(&words("fjo pr")).unwrap(), pr);
        assert_eq!(document(&words("fjo")).unwrap(), document(&[]).unwrap());
        let e = document(&words("raw issue list-issues")).unwrap_err();
        assert!(e.to_string().contains("--json"), "{e}");
    }
}
